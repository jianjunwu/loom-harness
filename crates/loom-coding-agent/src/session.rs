use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, AgentInput, BlobStore, CancellationToken, CompactionHandler,
    CompactionMiddleware, ContentBlock, HookRegistry, LoomError, Message, ModelProvider,
    OutputBudgetConfig, PermissionBroker, PermissionMode, RetryMiddleware, SystemPrompt, Tool,
    ToolDefinition, ToolGroup, Toolkit, UserInputBroker,
};
use loom_policy::{PermissionRule, PolicyEngine};
use loom_providers::ModelCatalog;
use loom_resources::{ResourceSet, SkillTool, load_resources};
use loom_session::{
    EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary, Summarizer,
    compact_session, compact_session_forced, limit_context_media, needs_compaction_with_usage,
    record_prompt_snapshot, record_usage,
};

use crate::approval::{
    ApprovalRequest, ChannelPermissionBroker, ChannelUserInputBroker, UserInputRequest,
};
use crate::artifacts::FileBlobStore;
use crate::compaction::{CodingCompactionHandler, latest_relevant_usage};
use crate::config::{self, Config, ResolvedModel};
use crate::extensions::{
    Extensions, extension_hooks, extension_tools, load_extensions, select_provider,
};
use crate::media::MediaMiddleware;
use crate::permission::{CodingPermissionPolicy, PlanModeState};
use crate::prompt::system_prompt_for;
use crate::tools;

pub use crate::compaction::{ProviderSummarizer, render_transcript};
pub use crate::prompt::{build_system_prompt, build_system_prompt_sections};

pub const SESSIONS_SUBDIR: &str = ".loom/sessions";

pub fn sessions_dir(workspace: &Path) -> PathBuf {
    workspace.join(SESSIONS_SUBDIR)
}

/// User-level resource/config directory: explicit `LOOM_CONFIG_DIR`, then
/// `$HOME/.config/loom`, falling back to the workspace `.loom` directory.
pub fn config_dir(workspace: &Path) -> PathBuf {
    if let Ok(dir) = std::env::var("LOOM_CONFIG_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join(".config").join("loom");
        }
    }
    workspace.join(".loom")
}

fn builtin_groups(settings: &config::ToolsSettings) -> Vec<ToolGroup> {
    let active = |name: &str| match &settings.active_groups {
        Some(groups) => groups.iter().any(|group| group == name),
        None => true,
    };
    vec![
        ToolGroup::new(
            "files",
            "Read, write, and edit files in the workspace.",
            ["read", "write", "edit"],
            active("files"),
        ),
        ToolGroup::new(
            "search",
            "Find files and search file contents.",
            ["glob", "grep"],
            active("search"),
        ),
        ToolGroup::new(
            "shell",
            "Run shell commands in the workspace.",
            ["bash"],
            active("shell"),
        ),
        ToolGroup::new(
            "planning",
            "Enter or exit read-only planning mode.",
            ["enter_plan_mode", "exit_plan_mode"],
            active("planning"),
        ),
    ]
}

type UserInputSlot = Arc<Mutex<Option<Arc<dyn UserInputBroker>>>>;

fn resolve_session_settings(
    config: &Config,
    workspace: &Path,
) -> Result<(Vec<PermissionRule>, PathBuf, UserInputSlot), LoomError> {
    let permission_rules = config::permission_rules(config)?;
    config::validate_tool_groups(config)?;
    let user_config_path =
        Config::user_config_path().unwrap_or_else(|| config_dir(workspace).join("config.toml"));
    Ok((
        permission_rules,
        user_config_path,
        Arc::new(Mutex::new(None)),
    ))
}

fn assemble_tools(
    workspace: &Path,
    resources: &Arc<ResourceSet>,
    mut extension_tools: Vec<Arc<dyn Tool>>,
    plan: PlanModeState,
    config: &Config,
    user_input: UserInputSlot,
) -> Vec<Arc<dyn Tool>> {
    let mut tools = tools::builtin_tools_with_image_limit(
        workspace.to_path_buf(),
        plan,
        config.media.resolved_read_max_image_bytes(),
    );
    tools.push(Arc::new(tools::AskUserTool::new(user_input)));
    tools.append(&mut extension_tools);
    if !resources.skills.is_empty() {
        tools.push(Arc::new(SkillTool::new(resources.clone())));
    }
    if config.tools.default_timeout_ms.is_some() || !config.tools.timeouts.is_empty() {
        tools = tools
            .into_iter()
            .map(|tool| {
                let timeout = config.tools.resolve_timeout(tool.name());
                Arc::new(tools::TimeoutTool::new(tool, timeout)) as Arc<dyn Tool>
            })
            .collect();
    }
    tools
}

fn tool_names_from_definitions(definitions: &[ToolDefinition]) -> Vec<String> {
    definitions
        .iter()
        .map(|definition| definition.name.clone())
        .collect()
}

#[derive(Clone)]
pub struct SteerHandle {
    agent: Agent,
    pending: Arc<Mutex<Vec<AgentInput>>>,
}

impl SteerHandle {
    /// Queue steering input for the running turn.
    pub fn steer(&self, input: impl Into<AgentInput>) {
        let input = input.into();
        self.agent.steer(input.clone());
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input);
    }
}

pub struct CodingSession {
    workspace: PathBuf,
    config: Config,
    catalog: ModelCatalog,
    store: Arc<dyn SessionStore>,
    session_id: String,
    session_id_shared: Arc<Mutex<String>>,
    resolved: ResolvedModel,
    provider: Arc<dyn ModelProvider>,
    provider_override: Option<Arc<dyn ModelProvider>>,
    tools: Vec<Arc<dyn Tool>>,
    resources: Arc<ResourceSet>,
    toolkit: Toolkit,
    agent: Agent,
    pending_steering: Arc<Mutex<Vec<AgentInput>>>,
    permission_mode: PermissionMode,
    permission_rules: Vec<PermissionRule>,
    permission_broker: Option<Arc<dyn PermissionBroker>>,
    user_config_path: PathBuf,
    user_input_slot: UserInputSlot,
    plan: PlanModeState,
    #[cfg_attr(not(feature = "scripting"), allow(dead_code))]
    extensions: Extensions,
    #[cfg_attr(not(feature = "scripting"), allow(dead_code))]
    extension_generation_reported: u64,
}

impl CodingSession {
    pub fn new(workspace: impl Into<PathBuf>) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let config = Config::load(&workspace)?;
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model(&config, &catalog)?;
        Self::create_with(workspace, config, catalog, resolved, None, None)
    }

    pub fn new_with_provider(
        workspace: impl Into<PathBuf>,
        config: Config,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model_with_env(&config, &catalog, &|_| None)?;
        Self::create_with(
            workspace,
            config,
            catalog,
            resolved,
            Some(provider.clone()),
            Some(provider),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_with(
        workspace: PathBuf,
        config: Config,
        catalog: ModelCatalog,
        resolved: ResolvedModel,
        explicit_provider: Option<Arc<dyn ModelProvider>>,
        provider_override: Option<Arc<dyn ModelProvider>>,
    ) -> Result<Self, LoomError> {
        let permission_mode = config::resolved_permission_mode(&config)?;
        let (permission_rules, user_config_path, user_input_slot) =
            resolve_session_settings(&config, &workspace)?;
        let store: Arc<dyn SessionStore> =
            Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
        let session = store.create()?;
        let session_id = session.id;
        let session_id_shared = Arc::new(Mutex::new(session_id.clone()));
        let resources = Arc::new(load_resources(
            &workspace,
            &config_dir(&workspace),
            config.trust_project,
        ));
        let plan = PlanModeState::new(&workspace, &session_id);
        let extensions = load_extensions(
            &workspace,
            store.clone(),
            session_id_shared.clone(),
            &resources,
        );
        let provider = match explicit_provider {
            Some(provider) => provider,
            None => select_provider(&extensions, &resolved)?,
        };
        let tools = assemble_tools(
            &workspace,
            &resources,
            extension_tools(&extensions),
            plan.clone(),
            &config,
            user_input_slot.clone(),
        );
        let hooks = extension_hooks(&extensions, &plan, &workspace);
        let (agent, toolkit, system_prompt) = rebuild_agent(AgentBuild {
            workspace: &workspace,
            provider: &provider,
            resolved: &resolved,
            store: &store,
            session_id: &session_id,
            tools: &tools,
            resources: &resources,
            hooks,
            config: &config,
            permission_mode: &permission_mode,
            permission_rules: &permission_rules,
            permission_broker: None,
            plan: &plan,
        });
        append_initial_entries(
            store.as_ref(),
            &session_id,
            &resolved,
            &system_prompt,
            &tool_names_from_definitions(&toolkit.active_definitions()),
        )?;
        Ok(Self {
            workspace,
            config,
            catalog,
            store,
            session_id,
            session_id_shared,
            resolved,
            provider,
            provider_override,
            tools,
            resources,
            toolkit,
            agent,
            pending_steering: Arc::new(Mutex::new(Vec::new())),
            permission_mode,
            permission_rules,
            permission_broker: None,
            user_config_path,
            user_input_slot,
            plan,
            extensions,
            extension_generation_reported: 0,
        })
    }

    pub fn resume(workspace: impl Into<PathBuf>, session_id: &str) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let config = Config::load(&workspace)?;
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model(&config, &catalog)?;
        Self::resume_with(workspace, config, catalog, session_id, resolved, None, None)
    }

    pub fn resume_with_provider(
        workspace: impl Into<PathBuf>,
        config: Config,
        session_id: &str,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model_with_env(&config, &catalog, &|_| None)?;
        Self::resume_with(
            workspace,
            config,
            catalog,
            session_id,
            resolved,
            Some(provider.clone()),
            Some(provider),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resume_with(
        workspace: PathBuf,
        config: Config,
        catalog: ModelCatalog,
        session_id: &str,
        resolved: ResolvedModel,
        explicit_provider: Option<Arc<dyn ModelProvider>>,
        provider_override: Option<Arc<dyn ModelProvider>>,
    ) -> Result<Self, LoomError> {
        let permission_mode = config::resolved_permission_mode(&config)?;
        let (permission_rules, user_config_path, user_input_slot) =
            resolve_session_settings(&config, &workspace)?;
        let store: Arc<dyn SessionStore> =
            Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
        store.load(session_id)?;
        let session_id_shared = Arc::new(Mutex::new(session_id.to_string()));
        let resources = Arc::new(load_resources(
            &workspace,
            &config_dir(&workspace),
            config.trust_project,
        ));
        // Resuming starts outside plan mode; an existing plan file still shows up
        // in the system prompt via `PlanModeState::plan_contents`.
        let plan = PlanModeState::new(&workspace, session_id);
        let extensions = load_extensions(
            &workspace,
            store.clone(),
            session_id_shared.clone(),
            &resources,
        );
        let provider = match explicit_provider {
            Some(provider) => provider,
            None => select_provider(&extensions, &resolved)?,
        };
        let tools = assemble_tools(
            &workspace,
            &resources,
            extension_tools(&extensions),
            plan.clone(),
            &config,
            user_input_slot.clone(),
        );
        let hooks = extension_hooks(&extensions, &plan, &workspace);
        let (agent, toolkit, _system_prompt) = rebuild_agent(AgentBuild {
            workspace: &workspace,
            provider: &provider,
            resolved: &resolved,
            store: &store,
            session_id,
            tools: &tools,
            resources: &resources,
            hooks,
            config: &config,
            permission_mode: &permission_mode,
            permission_rules: &permission_rules,
            permission_broker: None,
            plan: &plan,
        });
        Ok(Self {
            workspace,
            config,
            catalog,
            store,
            session_id: session_id.to_string(),
            session_id_shared,
            resolved,
            provider,
            provider_override,
            tools,
            resources,
            toolkit,
            agent,
            pending_steering: Arc::new(Mutex::new(Vec::new())),
            permission_mode,
            permission_rules,
            permission_broker: None,
            user_config_path,
            user_input_slot,
            plan,
            extensions,
            extension_generation_reported: 0,
        })
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Shared session store backing this session (used by hosts such as the
    /// app-server to persist interactions and read transcripts).
    pub fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    /// Content-addressed blob store rooted at the workspace `.loom/blobs`.
    pub fn blob_store(&self) -> Arc<dyn BlobStore> {
        Arc::new(FileBlobStore::for_workspace(&self.workspace))
    }

    pub fn model(&self) -> &str {
        &self.resolved.model
    }

    pub fn provider_name(&self) -> &str {
        &self.resolved.provider
    }

    pub fn info(&self) -> &loom_providers::ModelInfo {
        &self.resolved.info
    }

    pub fn permission_mode(&self) -> &PermissionMode {
        &self.permission_mode
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) -> Result<(), LoomError> {
        self.permission_mode = mode;
        self.rebuild_current_agent();
        Ok(())
    }

    pub fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.permission_broker = broker;
        self.rebuild_current_agent();
    }

    pub fn permission_rules(&self) -> &[PermissionRule] {
        &self.permission_rules
    }

    pub fn set_user_config_path(&mut self, path: PathBuf) {
        self.user_config_path = path;
    }

    /// Append one permission rule to the user config and rebuild the policy.
    /// Duplicate rules are a no-op; the in-memory rule list is updated only
    /// after the file write succeeds.
    pub fn add_permission_rule(&mut self, rule: PermissionRule) -> Result<(), LoomError> {
        if self.permission_rules.contains(&rule) {
            return Ok(());
        }
        config::append_permission_rule(&self.user_config_path, &rule)?;
        self.permission_rules.push(rule);
        self.rebuild_current_agent();
        Ok(())
    }

    /// Install a channel-backed broker for interactive approval prompts and
    /// return the receiver the UI answers on.
    pub fn install_interactive_broker(
        &mut self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<ApprovalRequest> {
        let (broker, rx) =
            ChannelPermissionBroker::new(self.store.clone(), self.session_id_shared.clone());
        self.set_permission_broker(Some(Arc::new(broker)));
        rx
    }

    pub fn set_user_input_broker(&mut self, broker: Option<Arc<dyn UserInputBroker>>) {
        *self
            .user_input_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = broker;
    }

    /// Install a channel-backed broker for `ask_user` prompts and return the
    /// receiver the UI answers on.
    pub fn install_interactive_user_input(
        &mut self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<UserInputRequest> {
        let (broker, rx) =
            ChannelUserInputBroker::new(self.store.clone(), self.session_id_shared.clone());
        self.set_user_input_broker(Some(Arc::new(broker)));
        rx
    }

    pub fn model_infos(&self) -> Vec<loom_providers::ModelInfo> {
        self.catalog.iter().cloned().collect()
    }

    pub fn set_plan_mode(&mut self, active: bool) {
        self.plan.set_active(active);
    }

    pub fn is_plan_mode(&self) -> bool {
        self.plan.is_active()
    }

    pub fn plan_path(&self) -> &Path {
        self.plan.plan_path()
    }

    pub fn plan_contents(&self) -> Option<String> {
        self.plan.plan_contents()
    }

    pub fn agent(&self) -> Agent {
        self.agent.clone()
    }

    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    pub fn resources(&self) -> &ResourceSet {
        &self.resources
    }

    pub fn resource_errors(&self) -> Vec<String> {
        self.resources
            .errors
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    pub fn toolkit(&self) -> &Toolkit {
        &self.toolkit
    }

    pub fn active_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.toolkit.active_definitions()
    }

    /// Drain extension diagnostics as formatted strings "source: message".
    /// Reports current extension set load errors once per generation, plus
    /// drained runtime errors.
    pub fn take_extension_errors(&mut self) -> Vec<String> {
        #[cfg(feature = "scripting")]
        {
            let Some(host) = self.extensions.clone() else {
                return Vec::new();
            };
            let set = host.current();
            let mut errors = Vec::new();
            if set.generation() != self.extension_generation_reported {
                for error in set.load_errors() {
                    errors.push(error.to_string());
                }
                self.extension_generation_reported = set.generation();
            }
            for error in set.take_runtime_errors() {
                errors.push(error.to_string());
            }
            errors
        }
        #[cfg(not(feature = "scripting"))]
        {
            Vec::new()
        }
    }

    /// Reload extensions if any script file changed, rebuilding the tool list,
    /// hooks, and agent when a new extension set is available.
    pub fn reload_extensions(&mut self) -> bool {
        #[cfg(feature = "scripting")]
        {
            let Some(host) = self.extensions.clone() else {
                return false;
            };
            if !host.reload_if_changed() {
                return false;
            }
            // An extension-provided provider may have changed with the reload;
            // only explicit overrides pin the provider across reloads.
            if self.provider_override.is_none()
                && let Ok(provider) = select_provider(&self.extensions, &self.resolved)
            {
                self.provider = provider;
            }
            let set = host.current();
            let tools = assemble_tools(
                &self.workspace,
                &self.resources,
                set.tools(),
                self.plan.clone(),
                &self.config,
                self.user_input_slot.clone(),
            );
            let hooks = extension_hooks(&self.extensions, &self.plan, &self.workspace);
            let (agent, toolkit, _system_prompt) = rebuild_agent(AgentBuild {
                workspace: &self.workspace,
                provider: &self.provider,
                resolved: &self.resolved,
                store: &self.store,
                session_id: &self.session_id,
                tools: &tools,
                resources: &self.resources,
                hooks,
                config: &self.config,
                permission_mode: &self.permission_mode,
                permission_rules: &self.permission_rules,
                permission_broker: self.permission_broker.as_ref(),
                plan: &self.plan,
            });
            self.tools = tools;
            self.toolkit = toolkit;
            self.agent = agent;
            true
        }
        #[cfg(not(feature = "scripting"))]
        {
            false
        }
    }

    /// Reload extensions if changed, then run a registered Lua command.
    /// `Ok(None)` if no extension defines `name`.
    pub async fn run_extension_command(
        &mut self,
        name: &str,
        args: &str,
    ) -> Result<Option<String>, LoomError> {
        #[cfg(feature = "scripting")]
        {
            self.reload_extensions();
            if let Some(host) = self.extensions.clone() {
                return host.current().run_command(name, args).await;
            }
            Ok(None)
        }
        #[cfg(not(feature = "scripting"))]
        {
            let _ = (name, args);
            Ok(None)
        }
    }

    fn rebuild_current_agent(&mut self) {
        let hooks = extension_hooks(&self.extensions, &self.plan, &self.workspace);
        let (agent, toolkit, _system_prompt) = rebuild_agent(AgentBuild {
            workspace: &self.workspace,
            provider: &self.provider,
            resolved: &self.resolved,
            store: &self.store,
            session_id: &self.session_id,
            tools: &self.tools,
            resources: &self.resources,
            hooks,
            config: &self.config,
            permission_mode: &self.permission_mode,
            permission_rules: &self.permission_rules,
            permission_broker: self.permission_broker.as_ref(),
            plan: &self.plan,
        });
        self.toolkit = toolkit;
        self.agent = agent;
    }

    pub fn steering_handle(&self) -> SteerHandle {
        SteerHandle {
            agent: self.agent.clone(),
            pending: self.pending_steering.clone(),
        }
    }

    pub fn load_session(&self) -> Result<Session, LoomError> {
        self.store.load(&self.session_id)
    }

    pub fn project(&self) -> Result<Vec<Message>, LoomError> {
        self.load_session()?.project()
    }

    pub fn sessions(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.store.list()
    }

    /// Drive one user turn.
    pub async fn run_turn<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let input: AgentInput = input.into();

        let compaction_config = config::compaction_config(&self.resolved, &self.config);
        let session = self.load_session()?;
        let relevant_usage = latest_relevant_usage(&session)?;
        let projected = session.project()?;
        if needs_compaction_with_usage(
            &projected,
            &compaction_config,
            relevant_usage.map(|usage| usage.prompt_tokens()),
        ) {
            // A usage-based trigger can fire while the local character estimate
            // is still under threshold, so compact forcefully once triggered.
            self.compact(true).await?;
        }
        let mut context = self.project()?;
        // Truncate older large tool results in the request projection only; the
        // session log keeps the original entries.
        context = loom_session::microcompact_messages(
            &context,
            &loom_session::MicroCompactionConfig::default(),
        );
        // Cap older images in the model-visible request only; the session log
        // keeps every original media block.
        limit_context_media(
            &mut context,
            self.config.media.resolved_max_context_images(),
        );

        let definitions = self.toolkit.active_definitions();
        let sections =
            system_prompt_for(&self.workspace, &definitions, &self.resources, &self.plan);
        record_prompt_snapshot(
            self.store.as_ref(),
            &self.session_id,
            &sections.render(),
            &sections.sections,
            &tool_names_from_definitions(&definitions),
        )?;

        let store = self.store.clone();
        let session_id = self.session_id.clone();
        store.append(
            &session_id,
            EntryKind::Message {
                message: input.to_user_message(),
            },
        )?;

        let agent = self.agent.clone();
        let pending = self.pending_steering.clone();
        let mut stream = agent.run(context, input, cancel);
        let mut turn_tool_results: Vec<ContentBlock> = Vec::new();
        let mut end_reason: Option<AgentEndReason> = None;

        while let Some(event) = stream.next().await {
            match &event {
                AgentEvent::ToolExecutionEnd {
                    tool_call_id,
                    tool_name,
                    result,
                    is_error,
                } => {
                    turn_tool_results.push(ContentBlock::tool_result(
                        tool_call_id.clone(),
                        Some(tool_name.clone()),
                        result.content.clone(),
                        *is_error,
                    ));
                }
                AgentEvent::MessageEnd { message } => {
                    store.append(
                        &session_id,
                        EntryKind::Message {
                            message: message.clone(),
                        },
                    )?;
                    if let Some(usage) = message.usage {
                        record_usage(
                            store.as_ref(),
                            &session_id,
                            &usage,
                            Some(self.resolved.model.as_str()),
                        )?;
                    }
                }
                AgentEvent::TurnEnd { .. } => {
                    if !turn_tool_results.is_empty() {
                        let blocks = std::mem::take(&mut turn_tool_results);
                        store.append(
                            &session_id,
                            EntryKind::Message {
                                message: Message::tool_results(blocks),
                            },
                        )?;
                    }
                    let steered: Vec<AgentInput> = {
                        let mut queue = pending.lock().unwrap_or_else(|e| e.into_inner());
                        queue.drain(..).collect()
                    };
                    for s in steered {
                        store.append(
                            &session_id,
                            EntryKind::Message {
                                message: s.to_user_message(),
                            },
                        )?;
                    }
                }
                AgentEvent::AgentEnd { reason } => {
                    end_reason = Some(reason.clone());
                }
                _ => {}
            }
            on_event(&event);
        }

        end_reason.ok_or_else(|| LoomError::session("agent stream ended without agent_end"))
    }

    pub async fn compact(&mut self, force: bool) -> Result<Option<SessionEntry>, LoomError> {
        let compaction_config = config::compaction_config(&self.resolved, &self.config);
        let summarizer = ProviderSummarizer::new(
            self.provider.clone(),
            self.resolved.model.clone(),
            self.resolved.params.clone(),
        );
        if force {
            compact_session_forced(
                self.store.as_ref(),
                &self.session_id,
                &compaction_config,
                &summarizer,
            )
            .await
        } else {
            compact_session(
                self.store.as_ref(),
                &self.session_id,
                &compaction_config,
                &summarizer,
            )
            .await
        }
    }

    fn select_provider_for(
        &self,
        resolved: &ResolvedModel,
    ) -> Result<Arc<dyn ModelProvider>, LoomError> {
        select_provider(&self.extensions, resolved)
    }

    pub fn switch_model(&mut self, model: &str) -> Result<(), LoomError> {
        let temp_config = Config {
            model: Some(model.to_string()),
            ..self.config.clone()
        };
        self.catalog = config::build_catalog(&self.config);
        // An explicit `/model <id>` switch must not be shadowed by LOOM_MODEL.
        let new_resolved = config::resolve_model_with_env(&temp_config, &self.catalog, &|key| {
            if key == "LOOM_MODEL" {
                None
            } else {
                std::env::var(key).ok()
            }
        })?;
        let new_provider = match &self.provider_override {
            Some(provider) => provider.clone(),
            None => self.select_provider_for(&new_resolved)?,
        };
        self.store.append(
            &self.session_id,
            EntryKind::ModelChange {
                model: new_resolved.model.clone(),
                provider: Some(new_resolved.provider.clone()),
            },
        )?;
        self.resolved = new_resolved;
        self.provider = new_provider;
        self.rebuild_current_agent();
        self.pending_steering = Arc::new(Mutex::new(Vec::new()));
        Ok(())
    }

    pub fn new_session(&mut self) -> Result<String, LoomError> {
        let session = self.store.create()?;
        let new_id = session.id;
        *self
            .session_id_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = new_id.clone();
        let plan = PlanModeState::new(&self.workspace, &new_id);
        let tools = assemble_tools(
            &self.workspace,
            &self.resources,
            extension_tools(&self.extensions),
            plan.clone(),
            &self.config,
            self.user_input_slot.clone(),
        );
        let hooks = extension_hooks(&self.extensions, &self.plan, &self.workspace);
        let (agent, toolkit, system_prompt) = rebuild_agent(AgentBuild {
            workspace: &self.workspace,
            provider: &self.provider,
            resolved: &self.resolved,
            store: &self.store,
            session_id: &new_id,
            tools: &tools,
            resources: &self.resources,
            hooks,
            config: &self.config,
            permission_mode: &self.permission_mode,
            permission_rules: &self.permission_rules,
            permission_broker: self.permission_broker.as_ref(),
            plan: &plan,
        });
        append_initial_entries(
            self.store.as_ref(),
            &new_id,
            &self.resolved,
            &system_prompt,
            &tool_names_from_definitions(&toolkit.active_definitions()),
        )?;
        self.session_id = new_id.clone();
        self.plan = plan;
        self.tools = tools;
        self.toolkit = toolkit;
        self.agent = agent;
        self.pending_steering = Arc::new(Mutex::new(Vec::new()));
        Ok(new_id)
    }

    pub async fn fork(&mut self, entry_id: &str) -> Result<Option<String>, LoomError> {
        let summarizer = ProviderSummarizer::new(
            self.provider.clone(),
            self.resolved.model.clone(),
            self.resolved.params.clone(),
        );
        let outcome = loom_session::fork_with_summary(
            self.store.as_ref(),
            &self.session_id,
            entry_id,
            &summarizer,
        )
        .await?;
        Ok(outcome.summary_entry.and_then(|entry| match entry.kind {
            EntryKind::BranchSummary { summary, .. } => Some(summary),
            _ => None,
        }))
    }
}

struct AgentBuild<'a> {
    workspace: &'a Path,
    provider: &'a Arc<dyn ModelProvider>,
    resolved: &'a ResolvedModel,
    store: &'a Arc<dyn SessionStore>,
    session_id: &'a str,
    tools: &'a [Arc<dyn Tool>],
    resources: &'a Arc<ResourceSet>,
    hooks: HookRegistry,
    config: &'a Config,
    permission_mode: &'a PermissionMode,
    permission_rules: &'a [PermissionRule],
    permission_broker: Option<&'a Arc<dyn PermissionBroker>>,
    plan: &'a PlanModeState,
}

fn rebuild_agent(build: AgentBuild<'_>) -> (Agent, Toolkit, SystemPrompt) {
    let toolkit = Toolkit::new(build.tools.to_vec(), builtin_groups(&build.config.tools));
    let definitions = toolkit.active_definitions();
    let system_prompt =
        system_prompt_for(build.workspace, &definitions, build.resources, build.plan);
    let agent = build_agent(&build, toolkit.clone(), system_prompt.clone());
    (agent, toolkit, system_prompt)
}

fn build_agent(build: &AgentBuild<'_>, toolkit: Toolkit, system_prompt: SystemPrompt) -> Agent {
    let compaction_config = config::compaction_config(build.resolved, build.config);
    let summarizer: Arc<dyn Summarizer> = Arc::new(ProviderSummarizer::new(
        build.provider.clone(),
        build.resolved.model.clone(),
        build.resolved.params.clone(),
    ));
    let blob_store: Arc<dyn BlobStore> = Arc::new(FileBlobStore::for_workspace(build.workspace));
    let handler: Arc<dyn CompactionHandler> = Arc::new(CodingCompactionHandler::new(
        build.store.clone(),
        build.session_id.to_string(),
        compaction_config,
        summarizer,
        blob_store.clone(),
    ));
    let policy = Arc::new(CodingPermissionPolicy::new(
        PolicyEngine::with_rules(
            build.permission_mode.clone(),
            build.permission_rules.to_vec(),
        ),
        build.plan.clone(),
    ));
    // Middleware order is outermost-first: media resolution/capability gating
    // runs before retry so those errors are never retried, retry wraps
    // compaction so a compacted-and-retried call stays inside the retry budget,
    // and compaction sits closest to the provider.
    let media = MediaMiddleware::new(
        blob_store.clone(),
        build.resolved.info.effective_capabilities().clone(),
    );
    let retry = RetryMiddleware::new(build.config.retry.resolved());
    let compaction = CompactionMiddleware::new(handler);
    let mut builder = Agent::builder(build.provider.clone(), build.resolved.model.clone())
        .toolkit(toolkit)
        .hooks(build.hooks.clone())
        .params(build.resolved.params.clone())
        .system_prompt(system_prompt)
        .permission_mode(build.permission_mode.clone())
        .permission_policy(policy)
        .blob_store(blob_store)
        .middleware(Arc::new(media))
        .middleware(Arc::new(retry))
        .middleware(Arc::new(compaction));
    if let Some(broker) = build.permission_broker {
        builder = builder.permission_broker(Arc::clone(broker));
    }
    if let Some(max_output_chars) = build.config.output_budget_chars
        && max_output_chars > 0
    {
        builder = builder.output_budget(OutputBudgetConfig::new(max_output_chars));
    }
    if let Some(max_turns) = build.config.max_turns {
        builder = builder.max_turns(max_turns);
    }
    builder.build()
}

fn append_initial_entries(
    store: &dyn SessionStore,
    session_id: &str,
    resolved: &ResolvedModel,
    prompt: &SystemPrompt,
    tools: &[String],
) -> Result<(), LoomError> {
    store.append(
        session_id,
        EntryKind::ModelChange {
            model: resolved.model.clone(),
            provider: Some(resolved.provider.clone()),
        },
    )?;
    record_prompt_snapshot(store, session_id, &prompt.render(), &prompt.sections, tools)?;
    Ok(())
}
