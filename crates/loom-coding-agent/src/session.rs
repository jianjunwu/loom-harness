use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use loom_artifacts::BlobStore;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind,
    LoomError, Message, ModelProvider, PermissionBroker, PermissionMode, ThinkingConfig, Tool,
    ToolDefinition, Toolkit, UserInputBroker,
};
use loom_policy::PermissionRule;
use loom_providers::ModelCatalog;
use loom_resources::{ResourceSet, load_resources};
use loom_session::{
    EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary,
    compact_session, compact_session_forced, limit_context_media, needs_compaction_with_usage,
    record_prompt_snapshot, record_usage,
};

use crate::approval::{
    ApprovalRequest, ChannelPermissionBroker, ChannelUserInputBroker, UserInputRequest,
};
use crate::artifacts::FileBlobStore;
use crate::compaction::latest_relevant_usage;
use crate::config::{self, Config, ResolvedModel};
use crate::cost::{CostReport, cost_report_for};
use crate::extensions::{
    Extensions, extension_command_infos, extension_hooks, extension_infos, extension_middlewares,
    extension_tools, load_session_extensions, reload_session_extensions, select_provider,
};
use crate::mcp::{McpManager, McpServerStatus};
use crate::permission::PlanModeState;
use crate::prompt::system_prompt_for;
use crate::session_build::{
    AgentBuild, UserInputSlot, append_initial_entries, assemble_tools, rebuild_agent,
    resolve_session_settings, tool_names_from_definitions,
};
use crate::subagent::{SubagentContext, SubagentHost};

pub use crate::compaction::{ProviderSummarizer, render_transcript};
pub use crate::prompt::{build_system_prompt, build_system_prompt_sections};

pub use crate::session_build::{SESSIONS_SUBDIR, SteerHandle, config_dir, sessions_dir};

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
    subagent: SubagentHost,
    plan: PlanModeState,
    mcp: McpManager,
    #[cfg_attr(not(feature = "scripting"), allow(dead_code))]
    extensions: Extensions,
    #[cfg_attr(not(feature = "scripting"), allow(dead_code))]
    extension_generation_reported: u64,
    package_dirs: Vec<PathBuf>,
    reported_resource_errors: Vec<String>,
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
        mut resolved: ResolvedModel,
        explicit_provider: Option<Arc<dyn ModelProvider>>,
        provider_override: Option<Arc<dyn ModelProvider>>,
    ) -> Result<Self, LoomError> {
        resolved.params.thinking = config::resolved_thinking(&config)?;
        let permission_mode = config::resolved_permission_mode(&config)?;
        let (permission_rules, user_config_path, user_input_slot) =
            resolve_session_settings(&config, &workspace)?;
        let store: Arc<dyn SessionStore> =
            Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
        let session = store.create()?;
        let session_id = session.id;
        let session_id_shared = Arc::new(Mutex::new(session_id.clone()));
        let user_config_dir = config_dir(&workspace);
        let base_resources = Arc::new(load_resources(
            &workspace,
            &user_config_dir,
            config.trust_project,
        ));
        let mcp = McpManager::new(&workspace, &user_config_dir, config.trust_project)?;
        let plan = PlanModeState::new(&workspace, &session_id);
        let loaded = load_session_extensions(
            &workspace,
            &config,
            store.clone(),
            session_id_shared.clone(),
            &base_resources,
        );
        let extensions = loaded.extensions;
        let resources = loaded.resources;
        let package_dirs = loaded.package_dirs;
        let provider = match explicit_provider {
            Some(provider) => provider,
            None => select_provider(&extensions, &config, &resolved)?,
        };
        let subagent = SubagentHost::new(SubagentContext {
            workspace: workspace.clone(),
            store: store.clone(),
            provider: provider.clone(),
            model: resolved.model.clone(),
            params: resolved.params.clone(),
            config: config.clone(),
            session_id: session_id.clone(),
            permission_rules: permission_rules.clone(),
        });
        let tools = assemble_tools(
            &workspace,
            &resources,
            extension_tools(&extensions),
            plan.clone(),
            &config,
            user_input_slot.clone(),
            subagent.clone(),
            mcp.tools(),
        );
        let hooks = extension_hooks(&extensions, &plan, &workspace);
        let extension_middlewares = extension_middlewares(&extensions);
        let (agent, toolkit, system_prompt) = rebuild_agent(AgentBuild {
            workspace: &workspace,
            provider: &provider,
            resolved: &resolved,
            store: &store,
            session_id: &session_id,
            tools: &tools,
            extra_groups: mcp.groups(),
            resources: &resources,
            hooks,
            extension_middlewares: &extension_middlewares,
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
            subagent,
            plan,
            mcp,
            extensions,
            extension_generation_reported: 0,
            package_dirs,
            reported_resource_errors: Vec::new(),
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
        mut resolved: ResolvedModel,
        explicit_provider: Option<Arc<dyn ModelProvider>>,
        provider_override: Option<Arc<dyn ModelProvider>>,
    ) -> Result<Self, LoomError> {
        resolved.params.thinking = config::resolved_thinking(&config)?;
        let permission_mode = config::resolved_permission_mode(&config)?;
        let (permission_rules, user_config_path, user_input_slot) =
            resolve_session_settings(&config, &workspace)?;
        let store: Arc<dyn SessionStore> =
            Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
        store.load(session_id)?;
        let session_id_shared = Arc::new(Mutex::new(session_id.to_string()));
        let user_config_dir = config_dir(&workspace);
        let base_resources = Arc::new(load_resources(
            &workspace,
            &user_config_dir,
            config.trust_project,
        ));
        let mcp = McpManager::new(&workspace, &user_config_dir, config.trust_project)?;
        // Resuming starts outside plan mode; an existing plan file still shows up
        // in the system prompt via `PlanModeState::plan_contents`.
        let plan = PlanModeState::new(&workspace, session_id);
        let loaded = load_session_extensions(
            &workspace,
            &config,
            store.clone(),
            session_id_shared.clone(),
            &base_resources,
        );
        let extensions = loaded.extensions;
        let resources = loaded.resources;
        let package_dirs = loaded.package_dirs;
        let provider = match explicit_provider {
            Some(provider) => provider,
            None => select_provider(&extensions, &config, &resolved)?,
        };
        let subagent = SubagentHost::new(SubagentContext {
            workspace: workspace.clone(),
            store: store.clone(),
            provider: provider.clone(),
            model: resolved.model.clone(),
            params: resolved.params.clone(),
            config: config.clone(),
            session_id: session_id.to_string(),
            permission_rules: permission_rules.clone(),
        });
        let tools = assemble_tools(
            &workspace,
            &resources,
            extension_tools(&extensions),
            plan.clone(),
            &config,
            user_input_slot.clone(),
            subagent.clone(),
            mcp.tools(),
        );
        let hooks = extension_hooks(&extensions, &plan, &workspace);
        let extension_middlewares = extension_middlewares(&extensions);
        let (agent, toolkit, _system_prompt) = rebuild_agent(AgentBuild {
            workspace: &workspace,
            provider: &provider,
            resolved: &resolved,
            store: &store,
            session_id,
            tools: &tools,
            extra_groups: mcp.groups(),
            resources: &resources,
            hooks,
            extension_middlewares: &extension_middlewares,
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
            subagent,
            plan,
            mcp,
            extensions,
            extension_generation_reported: 0,
            package_dirs,
            reported_resource_errors: Vec::new(),
        })
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub(crate) fn package_manager(&self) -> Result<loom_packages::PackageManager, LoomError> {
        crate::packages::build_package_manager_for_workspace(&self.workspace, &self.config)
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

    /// Configured thinking level name, if one was set through config or
    /// [`Self::set_thinking_level`].
    pub fn thinking_level(&self) -> Option<&str> {
        self.config.thinking.as_deref()
    }

    /// Effective thinking configuration sent on model requests.
    pub fn thinking_config(&self) -> Option<&ThinkingConfig> {
        self.resolved.params.thinking.as_ref()
    }

    /// Switch the session's thinking level, validating the level name and
    /// rebuilding the agent with the resolved (clamped) thinking budget.
    pub fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        let trimmed = level.trim();
        ThinkingConfig::from_level(trimmed)?;
        self.config.thinking = Some(trimmed.to_string());
        self.resolved.params.thinking = config::resolved_thinking(&self.config)?;
        self.rebuild_current_agent();
        Ok(())
    }

    /// Per-model token totals and estimated cost for the current session path.
    pub fn cost_report(&self) -> Result<CostReport, LoomError> {
        let session = self.load_session()?;
        cost_report_for(&self.catalog, &session)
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

    /// Point MCP config loading at an explicit user config directory and
    /// reload the manager (used by embedded hosts and tests to avoid env vars).
    pub fn set_user_config_dir(&mut self, dir: PathBuf) -> Result<(), LoomError> {
        self.mcp.set_user_config_dir(dir)?;
        self.rebuild_with_mcp_tools();
        Ok(())
    }

    pub fn mcp_statuses(&self) -> Vec<McpServerStatus> {
        self.mcp.statuses()
    }

    /// Handle `/mcp` commands and rebuild the agent when the tool set changed.
    pub async fn mcp_command(&mut self, arg: &str) -> Result<String, LoomError> {
        let outcome = self.mcp.handle_command(arg).await?;
        if outcome.changed {
            self.rebuild_with_mcp_tools();
        }
        Ok(outcome.output)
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
    /// Reports current extension set load errors once per generation, drained
    /// runtime errors, and resource load errors not yet reported.
    pub fn take_extension_errors(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        #[cfg(feature = "scripting")]
        if let Some(host) = self.extensions.clone() {
            let set = host.current();
            if set.generation() != self.extension_generation_reported {
                for error in set.load_errors() {
                    errors.push(error.to_string());
                }
                self.extension_generation_reported = set.generation();
            }
            for error in set.take_runtime_errors() {
                errors.push(error.to_string());
            }
        }
        for error in &self.resources.errors {
            let formatted = error.to_string();
            if !self.reported_resource_errors.contains(&formatted) {
                self.reported_resource_errors.push(formatted.clone());
                errors.push(formatted);
            }
        }
        errors
    }

    /// Reload extensions when watched files or installed packages changed,
    /// rebuilding resources, the tool list, hooks, and agent.
    pub fn reload_extensions(&mut self) -> bool {
        let base_resources = load_resources(
            &self.workspace,
            &config_dir(&self.workspace),
            self.config.trust_project,
        );
        let Some(resources) = reload_session_extensions(
            &self.workspace,
            &self.config,
            self.store.clone(),
            self.session_id_shared.clone(),
            &base_resources,
            &self.resources,
            &mut self.extensions,
            &mut self.package_dirs,
        ) else {
            return false;
        };
        self.resources = resources;
        // An extension-provided provider may have changed with the reload;
        // only explicit overrides pin the provider across reloads.
        if self.provider_override.is_none()
            && let Ok(provider) = select_provider(&self.extensions, &self.config, &self.resolved)
        {
            self.provider = provider;
        }
        let tools = assemble_tools(
            &self.workspace,
            &self.resources,
            extension_tools(&self.extensions),
            self.plan.clone(),
            &self.config,
            self.user_input_slot.clone(),
            self.subagent.clone(),
            self.mcp.tools(),
        );
        let hooks = extension_hooks(&self.extensions, &self.plan, &self.workspace);
        let extension_middlewares = extension_middlewares(&self.extensions);
        let (agent, toolkit, _system_prompt) = rebuild_agent(AgentBuild {
            workspace: &self.workspace,
            provider: &self.provider,
            resolved: &self.resolved,
            store: &self.store,
            session_id: &self.session_id,
            tools: &tools,
            extra_groups: self.mcp.groups(),
            resources: &self.resources,
            hooks,
            extension_middlewares: &extension_middlewares,
            config: &self.config,
            permission_mode: &self.permission_mode,
            permission_rules: &self.permission_rules,
            permission_broker: self.permission_broker.as_ref(),
            plan: &self.plan,
        });
        self.tools = tools;
        self.toolkit = toolkit;
        self.agent = agent;
        self.refresh_subagent_context();
        true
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

    /// Protocol command listing for extension commands, skills, and templates.
    pub fn command_infos(&self) -> Vec<loom_protocol::results::CommandInfo> {
        extension_command_infos(&self.extensions, &self.resources)
    }

    /// Loaded extension metadata and generation for `extension/list`.
    pub fn extension_infos(&self) -> (u64, Vec<loom_protocol::results::ExtensionInfo>) {
        extension_infos(&self.extensions)
    }

    /// Run an extension command or render a prompt template, mapping unknown
    /// names to `ErrorKind::NotFound`.
    pub async fn run_command(&mut self, name: &str, args: &str) -> Result<String, LoomError> {
        // Refresh extensions and bundled package resources before resolving any
        // command so script edits and installed package changes take effect.
        self.reload_extensions();
        if let Some(output) = self.run_extension_command(name, args).await? {
            return Ok(output);
        }
        if let Some(skill) = self.resources.skill(name) {
            return Ok(skill.body.clone());
        }
        if let Some(template) = self.resources.template(name) {
            return Ok(template.render_args(args));
        }
        Err(LoomError::new(
            ErrorKind::NotFound,
            format!("unknown command: {name}"),
        ))
    }

    fn subagent_context(&self) -> SubagentContext {
        SubagentContext {
            workspace: self.workspace.clone(),
            store: self.store.clone(),
            provider: self.provider.clone(),
            model: self.resolved.model.clone(),
            params: self.resolved.params.clone(),
            config: self.config.clone(),
            session_id: self.session_id.clone(),
            permission_rules: self.permission_rules.clone(),
        }
    }

    fn refresh_subagent_context(&self) {
        self.subagent.update_context(self.subagent_context());
    }

    fn rebuild_current_agent(&mut self) {
        let hooks = extension_hooks(&self.extensions, &self.plan, &self.workspace);
        let extension_middlewares = extension_middlewares(&self.extensions);
        let (agent, toolkit, _system_prompt) = rebuild_agent(AgentBuild {
            workspace: &self.workspace,
            provider: &self.provider,
            resolved: &self.resolved,
            store: &self.store,
            session_id: &self.session_id,
            tools: &self.tools,
            extra_groups: self.mcp.groups(),
            resources: &self.resources,
            hooks,
            extension_middlewares: &extension_middlewares,
            config: &self.config,
            permission_mode: &self.permission_mode,
            permission_rules: &self.permission_rules,
            permission_broker: self.permission_broker.as_ref(),
            plan: &self.plan,
        });
        self.toolkit = toolkit;
        self.agent = agent;
        self.refresh_subagent_context();
    }

    fn rebuild_with_mcp_tools(&mut self) {
        let tools = assemble_tools(
            &self.workspace,
            &self.resources,
            extension_tools(&self.extensions),
            self.plan.clone(),
            &self.config,
            self.user_input_slot.clone(),
            self.subagent.clone(),
            self.mcp.tools(),
        );
        let hooks = extension_hooks(&self.extensions, &self.plan, &self.workspace);
        let extension_middlewares = extension_middlewares(&self.extensions);
        let (agent, toolkit, _system_prompt) = rebuild_agent(AgentBuild {
            workspace: &self.workspace,
            provider: &self.provider,
            resolved: &self.resolved,
            store: &self.store,
            session_id: &self.session_id,
            tools: &tools,
            extra_groups: self.mcp.groups(),
            resources: &self.resources,
            hooks,
            extension_middlewares: &extension_middlewares,
            config: &self.config,
            permission_mode: &self.permission_mode,
            permission_rules: &self.permission_rules,
            permission_broker: self.permission_broker.as_ref(),
            plan: &self.plan,
        });
        self.tools = tools;
        self.toolkit = toolkit;
        self.agent = agent;
        self.refresh_subagent_context();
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
        // MCP connections may have completed since the last turn; pick up new
        // tools/groups before building the prompt snapshot and model request.
        if self.mcp.ensure_ready().await {
            self.rebuild_with_mcp_tools();
        }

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
        select_provider(&self.extensions, &self.config, resolved)
    }

    pub fn switch_model(&mut self, model: &str) -> Result<(), LoomError> {
        let temp_config = Config {
            model: Some(model.to_string()),
            ..self.config.clone()
        };
        self.catalog = config::build_catalog(&self.config);
        // An explicit `/model <id>` switch must not be shadowed by LOOM_MODEL.
        let mut new_resolved =
            config::resolve_model_with_env(&temp_config, &self.catalog, &|key| {
                if key == "LOOM_MODEL" {
                    None
                } else {
                    std::env::var(key).ok()
                }
            })?;
        new_resolved.params.thinking = config::resolved_thinking(&self.config)?;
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
            self.subagent.clone(),
            self.mcp.tools(),
        );
        let hooks = extension_hooks(&self.extensions, &self.plan, &self.workspace);
        let extension_middlewares = extension_middlewares(&self.extensions);
        let (agent, toolkit, system_prompt) = rebuild_agent(AgentBuild {
            workspace: &self.workspace,
            provider: &self.provider,
            resolved: &self.resolved,
            store: &self.store,
            session_id: &new_id,
            tools: &tools,
            extra_groups: self.mcp.groups(),
            resources: &self.resources,
            hooks,
            extension_middlewares: &extension_middlewares,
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
        self.refresh_subagent_context();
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
