use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, HookRegistry, LoomError,
    Message, ModelEvent, ModelParams, ModelProvider, ModelRequest, PromptSection, Role,
    SystemPrompt, Tool, ToolDefinition,
};
use loom_providers::ModelCatalog;
use loom_session::{
    EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary, Summarizer,
    compact_session, compact_session_forced, needs_compaction, record_prompt_snapshot,
};

use crate::config::{self, Config, ResolvedModel};
use crate::tools;

pub const SESSIONS_SUBDIR: &str = ".loom/sessions";

#[cfg(feature = "scripting")]
type Extensions = Option<Arc<loom_script::ExtensionHost>>;
#[cfg(not(feature = "scripting"))]
struct Extensions;

fn load_extensions(workspace: &Path) -> Extensions {
    #[cfg(feature = "scripting")]
    {
        Some(Arc::new(loom_script::ExtensionHost::load(
            workspace.to_path_buf(),
            loom_script::default_config_dir(),
        )))
    }
    #[cfg(not(feature = "scripting"))]
    {
        let _ = workspace;
        Extensions
    }
}

fn select_provider(
    #[cfg_attr(not(feature = "scripting"), allow(unused_variables))] extensions: &Extensions,
    resolved: &ResolvedModel,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    #[cfg(feature = "scripting")]
    {
        if let Some(host) = extensions.as_ref()
            && let Some((_, provider)) = host
                .current()
                .providers()
                .into_iter()
                .find(|(name, _)| name == &resolved.provider)
        {
            return Ok(provider);
        }
    }
    config::build_provider(resolved)
}

pub fn sessions_dir(workspace: &Path) -> PathBuf {
    workspace.join(SESSIONS_SUBDIR)
}

const GUIDELINES: [&str; 5] = [
    "- Use tools to inspect and modify files in the workspace.",
    "- Prefer read and edit over bash for file edits.",
    "- Paths are resolved relative to the workspace.",
    "- Keep answers concise.",
    "- Report what changed.",
];

/// Structured, deterministic system prompt. Sections stay addressable so
/// snapshots can report per-section changes; the wire prompt is `render()`.
pub fn build_system_prompt_sections(workspace: &Path, tools: &[ToolDefinition]) -> SystemPrompt {
    let workspace_path = std::fs::canonicalize(workspace)
        .or_else(|_| std::path::absolute(workspace))
        .unwrap_or_else(|_| workspace.to_path_buf());

    let tool_lines = tools
        .iter()
        .map(|tool| format!("- {}: {}", tool.name, tool.description))
        .collect::<Vec<_>>()
        .join("\n");

    let mut prompt = SystemPrompt::new();
    prompt.push(PromptSection::new(
        "role",
        "Role",
        "You are loom, a coding agent working in the user's workspace.",
    ));
    prompt.push(PromptSection::new(
        "workspace",
        "Workspace",
        workspace_path.display().to_string(),
    ));
    prompt.push(PromptSection::new("tools", "Tools", tool_lines));
    prompt.push(PromptSection::new(
        "guidelines",
        "Guidelines",
        GUIDELINES.join("\n"),
    ));
    prompt
}

/// Rendered system prompt text for backward-compatible callers and snapshots.
pub fn build_system_prompt(workspace: &Path, tools: &[ToolDefinition]) -> String {
    build_system_prompt_sections(workspace, tools).render()
}

fn system_prompt_for(workspace: &Path, tools: &[Arc<dyn Tool>]) -> SystemPrompt {
    let definitions: Vec<ToolDefinition> = tools
        .iter()
        .map(|tool| ToolDefinition::from(&tool.spec()))
        .collect();
    build_system_prompt_sections(workspace, &definitions)
}

fn tool_names(tools: &[Arc<dyn Tool>]) -> Vec<String> {
    tools.iter().map(|tool| tool.name().to_string()).collect()
}

const SUMMARIZER_SYSTEM_PROMPT: &str = "You summarize conversations for context compaction. Keep decisions, files changed, commands run, and open tasks; reply with the summary text only.";

pub struct ProviderSummarizer {
    provider: Arc<dyn ModelProvider>,
    model: String,
    params: ModelParams,
}

impl ProviderSummarizer {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        model: impl Into<String>,
        params: ModelParams,
    ) -> Self {
        Self {
            provider,
            model: model.into(),
            params,
        }
    }
}

#[async_trait]
impl Summarizer for ProviderSummarizer {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        let request = ModelRequest {
            model: self.model.clone(),
            system: Some(SUMMARIZER_SYSTEM_PROMPT.to_string()),
            messages: vec![Message::user(render_transcript(messages))],
            tools: Vec::new(),
            params: self.params.clone(),
            cancel: CancellationToken::new(),
        };
        let mut stream = self.provider.stream(request);
        while let Some(event) = stream.next().await {
            match event {
                ModelEvent::Message(message) => {
                    let text: String = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    if text.trim().is_empty() {
                        return Err(LoomError::provider("summarizer returned no text"));
                    }
                    return Ok(text);
                }
                ModelEvent::Error(error) => return Err(error),
                _ => {}
            }
        }
        Err(LoomError::provider(
            "summarizer stream ended without a message",
        ))
    }
}

/// Plain-text transcript for summarizing.
pub fn render_transcript(messages: &[Message]) -> String {
    messages
        .iter()
        .map(render_message)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_message(message: &Message) -> String {
    let role = match message.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut lines = vec![format!("[{role}]")];
    for block in &message.content {
        lines.push(render_block(block));
    }
    lines.join("\n")
}

fn render_block(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text { text } => text.clone(),
        ContentBlock::Thinking { thinking, .. } => format!("[thinking] {thinking}"),
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } => {
            let args = serde_json::to_string(arguments).unwrap_or_else(|_| arguments.to_string());
            format!("tool_call {name}({id}): {args}")
        }
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            let text = content
                .iter()
                .filter_map(|inner| match inner {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let marker = if *is_error { " [error]" } else { "" };
            format!("tool_result {tool_call_id}{marker}: {text}")
        }
        ContentBlock::Image { .. } => "[image]".to_string(),
        ContentBlock::Hint { hint } => format!("[hint] {hint}"),
        ContentBlock::Custom { kind, .. } => format!("[custom {kind}]"),
    }
}

#[derive(Clone)]
pub struct SteerHandle {
    agent: Agent,
    pending: Arc<Mutex<Vec<String>>>,
}

impl SteerHandle {
    /// Queue steering input for the running turn.
    pub fn steer(&self, input: impl Into<String>) {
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
    resolved: ResolvedModel,
    provider: Arc<dyn ModelProvider>,
    provider_override: Option<Arc<dyn ModelProvider>>,
    tools: Vec<Arc<dyn Tool>>,
    agent: Agent,
    pending_steering: Arc<Mutex<Vec<String>>>,
    #[cfg(feature = "scripting")]
    extensions: Option<Arc<loom_script::ExtensionHost>>,
    #[cfg_attr(not(feature = "scripting"), allow(dead_code))]
    extension_generation_reported: u64,
}

impl CodingSession {
    pub fn new(workspace: impl Into<PathBuf>) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let config = Config::load(&workspace)?;
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model(&config, &catalog)?;
        let extensions = load_extensions(&workspace);
        let provider = select_provider(&extensions, &resolved)?;
        Self::create_with(
            workspace, config, catalog, resolved, provider, None, extensions,
        )
    }

    pub fn new_with_provider(
        workspace: impl Into<PathBuf>,
        config: Config,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model_with_env(&config, &catalog, &|_| None)?;
        let extensions = load_extensions(&workspace);
        Self::create_with(
            workspace,
            config,
            catalog,
            resolved,
            provider.clone(),
            Some(provider),
            extensions,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_with(
        workspace: PathBuf,
        config: Config,
        catalog: ModelCatalog,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        provider_override: Option<Arc<dyn ModelProvider>>,
        #[cfg_attr(not(feature = "scripting"), allow(unused_variables))] extensions: Extensions,
    ) -> Result<Self, LoomError> {
        let store: Arc<dyn SessionStore> =
            Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
        let session = store.create()?;
        let session_id = session.id;
        let tools = {
            #[cfg(feature = "scripting")]
            {
                let mut tools = tools::builtin_tools(workspace.clone());
                if let Some(host) = &extensions {
                    tools.extend(host.current().tools());
                }
                tools
            }
            #[cfg(not(feature = "scripting"))]
            {
                tools::builtin_tools(workspace.clone())
            }
        };
        let hooks = {
            #[allow(unused_mut)]
            let mut hooks = HookRegistry::new();
            #[cfg(feature = "scripting")]
            if let Some(host) = &extensions {
                for hook in host.current().hooks() {
                    hooks.add(hook);
                }
            }
            hooks
        };
        append_initial_entries(store.as_ref(), &session_id, &workspace, &tools, &resolved)?;
        let system_prompt = system_prompt_for(&workspace, &tools);
        let agent = build_agent(provider.clone(), &tools, &resolved, hooks, system_prompt);
        Ok(Self {
            workspace,
            config,
            catalog,
            store,
            session_id,
            resolved,
            provider,
            provider_override,
            tools,
            agent,
            pending_steering: Arc::new(Mutex::new(Vec::new())),
            #[cfg(feature = "scripting")]
            extensions,
            extension_generation_reported: 0,
        })
    }

    pub fn resume(workspace: impl Into<PathBuf>, session_id: &str) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let config = Config::load(&workspace)?;
        let catalog = config::build_catalog(&config);
        let resolved = config::resolve_model(&config, &catalog)?;
        let extensions = load_extensions(&workspace);
        let provider = select_provider(&extensions, &resolved)?;
        Self::resume_with(
            workspace, config, catalog, session_id, resolved, provider, None, extensions,
        )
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
        let extensions = load_extensions(&workspace);
        Self::resume_with(
            workspace,
            config,
            catalog,
            session_id,
            resolved,
            provider.clone(),
            Some(provider),
            extensions,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resume_with(
        workspace: PathBuf,
        config: Config,
        catalog: ModelCatalog,
        session_id: &str,
        resolved: ResolvedModel,
        provider: Arc<dyn ModelProvider>,
        provider_override: Option<Arc<dyn ModelProvider>>,
        #[cfg_attr(not(feature = "scripting"), allow(unused_variables))] extensions: Extensions,
    ) -> Result<Self, LoomError> {
        let store: Arc<dyn SessionStore> =
            Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
        store.load(session_id)?;
        let tools = {
            #[cfg(feature = "scripting")]
            {
                let mut tools = tools::builtin_tools(workspace.clone());
                if let Some(host) = &extensions {
                    tools.extend(host.current().tools());
                }
                tools
            }
            #[cfg(not(feature = "scripting"))]
            {
                tools::builtin_tools(workspace.clone())
            }
        };
        let hooks = {
            #[allow(unused_mut)]
            let mut hooks = HookRegistry::new();
            #[cfg(feature = "scripting")]
            if let Some(host) = &extensions {
                for hook in host.current().hooks() {
                    hooks.add(hook);
                }
            }
            hooks
        };
        let system_prompt = system_prompt_for(&workspace, &tools);
        let agent = build_agent(provider.clone(), &tools, &resolved, hooks, system_prompt);
        Ok(Self {
            workspace,
            config,
            catalog,
            store,
            session_id: session_id.to_string(),
            resolved,
            provider,
            provider_override,
            tools,
            agent,
            pending_steering: Arc::new(Mutex::new(Vec::new())),
            #[cfg(feature = "scripting")]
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

    pub fn model(&self) -> &str {
        &self.resolved.model
    }

    pub fn provider_name(&self) -> &str {
        &self.resolved.provider
    }

    pub fn info(&self) -> &loom_providers::ModelInfo {
        &self.resolved.info
    }

    pub fn agent(&self) -> Agent {
        self.agent.clone()
    }

    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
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
            let set = host.current();
            let mut tools = tools::builtin_tools(self.workspace.clone());
            tools.extend(set.tools());
            let mut hooks = HookRegistry::new();
            for hook in set.hooks() {
                hooks.add(hook);
            }
            let system_prompt = system_prompt_for(&self.workspace, &tools);
            let agent = build_agent(
                self.provider.clone(),
                &tools,
                &self.resolved,
                hooks,
                system_prompt,
            );
            self.tools = tools;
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

    fn extension_hooks(&self) -> HookRegistry {
        #[allow(unused_mut)]
        let mut hooks = HookRegistry::new();
        #[cfg(feature = "scripting")]
        if let Some(host) = &self.extensions {
            for hook in host.current().hooks() {
                hooks.add(hook);
            }
        }
        hooks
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
    pub async fn run_turn(
        &mut self,
        input: impl Into<String>,
        cancel: CancellationToken,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<AgentEndReason, LoomError> {
        let input = input.into();

        let compaction_config = config::compaction_config(&self.resolved, &self.config);
        let projected = self.project()?;
        if needs_compaction(&projected, &compaction_config) {
            self.compact(false).await?;
        }
        let context = self.project()?;

        let sections = system_prompt_for(&self.workspace, &self.tools);
        record_prompt_snapshot(
            self.store.as_ref(),
            &self.session_id,
            &sections.render(),
            &sections.sections,
            &tool_names(&self.tools),
        )?;

        let store = self.store.clone();
        let session_id = self.session_id.clone();
        store.append(
            &session_id,
            EntryKind::Message {
                message: Message::user(input.clone()),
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
                    let steered: Vec<String> = {
                        let mut queue = pending.lock().unwrap_or_else(|e| e.into_inner());
                        queue.drain(..).collect()
                    };
                    for s in steered {
                        store.append(
                            &session_id,
                            EntryKind::Message {
                                message: Message::user(s),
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
        #[cfg(feature = "scripting")]
        {
            select_provider(&self.extensions, resolved)
        }
        #[cfg(not(feature = "scripting"))]
        {
            config::build_provider(resolved)
        }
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
        let system_prompt = system_prompt_for(&self.workspace, &self.tools);
        let agent = build_agent(
            new_provider.clone(),
            &self.tools,
            &new_resolved,
            self.extension_hooks(),
            system_prompt,
        );
        self.resolved = new_resolved;
        self.provider = new_provider;
        self.agent = agent;
        self.pending_steering = Arc::new(Mutex::new(Vec::new()));
        Ok(())
    }

    pub fn new_session(&mut self) -> Result<String, LoomError> {
        let session = self.store.create()?;
        let new_id = session.id;
        append_initial_entries(
            self.store.as_ref(),
            &new_id,
            &self.workspace,
            &self.tools,
            &self.resolved,
        )?;
        let system_prompt = system_prompt_for(&self.workspace, &self.tools);
        let agent = build_agent(
            self.provider.clone(),
            &self.tools,
            &self.resolved,
            self.extension_hooks(),
            system_prompt,
        );
        self.session_id = new_id.clone();
        self.agent = agent;
        self.pending_steering = Arc::new(Mutex::new(Vec::new()));
        Ok(new_id)
    }

    pub fn fork(&mut self, entry_id: &str) -> Result<(), LoomError> {
        let entry_id = entry_id.to_string();
        self.store.fork(&self.session_id, &entry_id)?;
        Ok(())
    }
}

fn build_agent(
    provider: Arc<dyn ModelProvider>,
    tools: &[Arc<dyn Tool>],
    resolved: &ResolvedModel,
    hooks: HookRegistry,
    system_prompt: SystemPrompt,
) -> Agent {
    Agent::builder(provider, resolved.model.clone())
        .tools(tools.iter().cloned())
        .hooks(hooks)
        .params(resolved.params.clone())
        .system_prompt(system_prompt)
        .build()
}

fn append_initial_entries(
    store: &dyn SessionStore,
    session_id: &str,
    workspace: &Path,
    tools: &[Arc<dyn Tool>],
    resolved: &ResolvedModel,
) -> Result<(), LoomError> {
    store.append(
        session_id,
        EntryKind::ModelChange {
            model: resolved.model.clone(),
            provider: Some(resolved.provider.clone()),
        },
    )?;
    let sections = system_prompt_for(workspace, tools);
    let prompt = sections.render();
    let names = tool_names(tools);
    record_prompt_snapshot(store, session_id, &prompt, &sections.sections, &names)?;
    Ok(())
}
