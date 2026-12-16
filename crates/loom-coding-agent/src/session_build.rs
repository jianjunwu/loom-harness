use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_artifacts::{BlobStore, OutputBudgetConfig, OutputBudgetMiddleware};
use loom_compaction::{CompactionHandler, CompactionMiddleware};
use loom_core::{
    Agent, AgentInput, HookRegistry, LoomError, Middleware, ModelProvider, PermissionBroker,
    PermissionMode, RetryMiddleware, SystemPrompt, Tool, ToolDefinition, ToolGroup, Toolkit,
    UserInputBroker,
};
use loom_policy::{PermissionRule, PolicyEngine};
use loom_resources::{ResourceSet, SkillTool};
use loom_session::{EntryKind, SessionStore, Summarizer, record_prompt_snapshot};

use crate::artifacts::FileBlobStore;
use crate::compaction::{CodingCompactionHandler, ProviderSummarizer};
use crate::config::{self, Config, ResolvedModel};
use crate::media::MediaMiddleware;
use crate::permission::{CodingPermissionPolicy, PlanModeState};
use crate::prompt::system_prompt_for;
use crate::subagent::SubagentHost;
use crate::tools;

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

#[derive(Clone)]
pub struct SteerHandle {
    pub(crate) agent: Agent,
    pub(crate) pending: Arc<Mutex<Vec<AgentInput>>>,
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

pub(crate) type UserInputSlot = Arc<Mutex<Option<Arc<dyn UserInputBroker>>>>;

pub(crate) fn builtin_groups(settings: &config::ToolsSettings) -> Vec<ToolGroup> {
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

pub(crate) fn resolve_session_settings(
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble_tools(
    workspace: &Path,
    resources: &Arc<ResourceSet>,
    mut extension_tools: Vec<Arc<dyn Tool>>,
    plan: PlanModeState,
    config: &Config,
    user_input: UserInputSlot,
    subagent: SubagentHost,
    mcp_tools: &[Arc<dyn Tool>],
) -> Vec<Arc<dyn Tool>> {
    let mut tools = tools::builtin_tools_with_image_limit(
        workspace.to_path_buf(),
        plan,
        config.media.resolved_read_max_image_bytes(),
    );
    tools.push(Arc::new(tools::AskUserTool::new(user_input)));
    tools.push(Arc::new(tools::DelegateTool::new(subagent)));
    tools.append(&mut extension_tools);
    if !resources.skills.is_empty() {
        tools.push(Arc::new(SkillTool::new(resources.clone())));
    }
    // MCP tools are grouped by server in the toolkit, so they stay deferred
    // until `tool_search` activates their group.
    tools.extend(mcp_tools.iter().cloned());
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

pub(crate) fn tool_names_from_definitions(definitions: &[ToolDefinition]) -> Vec<String> {
    definitions
        .iter()
        .map(|definition| definition.name.clone())
        .collect()
}

pub(crate) struct AgentBuild<'a> {
    pub(crate) workspace: &'a Path,
    pub(crate) provider: &'a Arc<dyn ModelProvider>,
    pub(crate) resolved: &'a ResolvedModel,
    pub(crate) store: &'a Arc<dyn SessionStore>,
    pub(crate) session_id: &'a str,
    pub(crate) tools: &'a [Arc<dyn Tool>],
    /// Extra deferred tool groups (for example one `mcp:<server>` group per
    /// connected MCP server) appended after the builtin groups.
    pub(crate) extra_groups: &'a [ToolGroup],
    pub(crate) resources: &'a Arc<ResourceSet>,
    pub(crate) hooks: HookRegistry,
    /// Extension middlewares in registration order, appended innermost after
    /// the built-in media/retry/compaction/budget chain.
    pub(crate) extension_middlewares: &'a [Arc<dyn Middleware>],
    pub(crate) config: &'a Config,
    pub(crate) permission_mode: &'a PermissionMode,
    pub(crate) permission_rules: &'a [PermissionRule],
    pub(crate) permission_broker: Option<&'a Arc<dyn PermissionBroker>>,
    pub(crate) plan: &'a PlanModeState,
}

pub(crate) fn rebuild_agent(build: AgentBuild<'_>) -> (Agent, Toolkit, SystemPrompt) {
    let mut groups = builtin_groups(&build.config.tools);
    groups.extend(build.extra_groups.iter().cloned());
    let toolkit = tools::toolkit_with_tool_search(build.tools.to_vec(), groups);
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
        .middleware(Arc::new(media))
        .middleware(Arc::new(retry))
        .middleware(Arc::new(compaction));
    if let Some(broker) = build.permission_broker {
        builder = builder.permission_broker(Arc::clone(broker));
    }
    if let Some(max_output_chars) = build.config.output_budget_chars
        && max_output_chars > 0
    {
        builder = builder.middleware(Arc::new(OutputBudgetMiddleware::new(
            OutputBudgetConfig::new(max_output_chars),
            Some(blob_store.clone()),
        )));
    }
    for middleware in build.extension_middlewares {
        builder = builder.middleware(Arc::clone(middleware));
    }
    if let Some(max_turns) = build.config.max_turns {
        builder = builder.max_turns(max_turns);
    }
    builder.build()
}

pub(crate) fn append_initial_entries(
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
