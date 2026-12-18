//! Host implementation for delegating bounded work to fresh child sessions.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex as StdMutex};

use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, ContentBlock, ErrorKind, HookRegistry, LoomError, Message,
    Middleware, ModelParams, ModelProvider, PermissionPolicy, PromptSection, Role, Tool,
    ToolDefinition, Toolkit,
};
use loom_policy::PolicyEngine;
use loom_resources::ResourceSet;
use loom_session::{EntryKind, SessionStore, record_prompt_snapshot, record_usage};
use loom_subagent::{
    ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionSpec, DELEGATE_TOOL_NAME,
    ParentChildRecord, SubagentDefinition, SubagentProgress, SubagentRegistry, SubagentRuntime,
    apply_tool_filter, ensure_toolset_non_empty,
};
use serde_json::json;

use crate::config::{
    Config, ResolvedModel, WorktreeCleanup, build_catalog, build_subagent_registry,
};
use crate::permission::CodingPermissionSnapshot;
use crate::tools::DelegateTool;

const WORKTREE_DIFF_LIMIT: usize = 4000;
const SUBAGENT_PROMPT: &str = "Complete the delegated task and return a concise final answer.";
const SUBAGENT_PROMPT_LEAF: &str =
    "Complete the delegated task and return a concise final answer; you cannot delegate further.";
const SUBAGENT_EXCLUDED_TOOLS: [&str; 3] = ["ask_user", "enter_plan_mode", "exit_plan_mode"];

pub type ProviderResolver =
    Arc<dyn Fn(&ResolvedModel) -> Result<Arc<dyn ModelProvider>, LoomError> + Send + Sync>;

/// Snapshot of the parent session state a child inherits at run and spawn time.
#[derive(Clone)]
pub struct SubagentContext {
    pub workspace: PathBuf,
    pub store: Arc<dyn SessionStore>,
    pub provider: Arc<dyn ModelProvider>,
    pub provider_name: String,
    pub model: String,
    pub params: ModelParams,
    pub config: Config,
    pub session_id: String,
    pub permission_snapshot: CodingPermissionSnapshot,
    pub resources: Arc<ResourceSet>,
    pub toolkit: Toolkit,
    pub hooks: HookRegistry,
    pub middlewares: Vec<Arc<dyn Middleware>>,
    pub provider_resolver: Option<ProviderResolver>,
}

/// Shared delegation host: owns the runtime limits and a mutable current
/// context slot that sessions refresh whenever the active model, provider, or
/// session identity changes.
#[derive(Clone)]
pub struct SubagentHost {
    runtime: Arc<SubagentRuntime>,
    context: Arc<StdMutex<SubagentContext>>,
    registry: Arc<StdMutex<SubagentRegistry>>,
}

fn registry_for_context(context: &SubagentContext) -> Result<SubagentRegistry, LoomError> {
    let catalog = build_catalog(&context.config);
    build_subagent_registry(&context.config, &catalog, &context.provider_name)
}

impl SubagentHost {
    pub fn new(context: SubagentContext) -> Result<Self, LoomError> {
        let limits = context.config.subagent.resolved();
        let registry = registry_for_context(&context)?;
        Ok(Self {
            runtime: Arc::new(SubagentRuntime::new(limits)),
            context: Arc::new(StdMutex::new(context)),
            registry: Arc::new(StdMutex::new(registry)),
        })
    }

    pub fn runtime(&self) -> Arc<SubagentRuntime> {
        self.runtime.clone()
    }

    /// Clone the current definitions registry. Definitions are built-in
    /// `default` plus config definitions in precedence order with the global
    /// timeout applied.
    pub fn registry(&self) -> SubagentRegistry {
        self.registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Resolve one definition by name, listing available names on failure.
    pub fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        self.registry().resolve(name)
    }

    /// Clone the current parent context, or `None` if the shared slot is
    /// poisoned.
    pub fn snapshot(&self) -> Option<SubagentContext> {
        self.context.lock().ok().map(|guard| guard.clone())
    }

    pub fn update_context(&self, context: SubagentContext) {
        if let Ok(registry) = registry_for_context(&context) {
            let mut guard = self
                .registry
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *guard = registry;
        }
        let mut guard = self
            .context
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *guard = context;
    }
}

impl SubagentHost {
    /// Create a persisted child session; `worktree` is recorded in the
    /// coding-agent's subagent session metadata entry.
    pub async fn spawn_child_with_worktree(
        &self,
        spec: ChildSessionSpec,
        worktree: bool,
    ) -> Result<ChildSessionHandle, LoomError> {
        let context = self.snapshot().ok_or_else(|| {
            LoomError::new(ErrorKind::Internal, "subagent context is not available")
        })?;
        let child = context.store.create()?;
        let worktree_path = if worktree {
            match create_worktree(&context.workspace, &child.id) {
                Ok(path) => Some(path),
                Err(error) => {
                    let _ = context.store.delete(&child.id);
                    return Err(error);
                }
            }
        } else {
            None
        };
        let mut data = json!({
            "parent_session_id": spec.parent_session_id.clone(),
            "parent_entry_id": spec.parent_entry_id.clone(),
            "mode": "fresh",
            "name": spec.name.clone(),
            "worktree": worktree,
        });
        if let Some(path) = &worktree_path {
            data["worktree_path"] = json!(path.display().to_string());
        }
        if let Err(error) = context.store.append(
            &child.id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data,
            },
        ) {
            cleanup_spawned_child(&context, &child.id, worktree_path.as_deref());
            return Err(error);
        }
        let parent_record =
            match serde_json::to_value(ParentChildRecord::from_spec(&spec, child.id.clone())) {
                Ok(value) => value,
                Err(error) => {
                    cleanup_spawned_child(&context, &child.id, worktree_path.as_deref());
                    return Err(LoomError::new(
                        ErrorKind::Internal,
                        format!("failed to serialize parent-child record: {error}"),
                    ));
                }
            };
        if let Err(error) = context.store.append(
            &spec.parent_session_id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: parent_record,
            },
        ) {
            cleanup_spawned_child(&context, &child.id, worktree_path.as_deref());
            return Err(error);
        }
        Ok(ChildSessionHandle {
            child_session_id: child.id,
            mode: spec.mode,
        })
    }
}

fn cleanup_spawned_child(context: &SubagentContext, child_id: &str, worktree_path: Option<&Path>) {
    if let Some(path) = worktree_path {
        let _ = remove_worktree(&context.workspace, path);
    }
    let _ = context.store.delete(child_id);
}

impl SubagentHost {
    /// Run a child agent loop in the parent workspace or a fresh git worktree.
    pub async fn run_child_with_worktree(
        &self,
        spec: &ChildRunSpec,
        worktree: bool,
        cancel: loom_core::CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let context = self.snapshot().ok_or_else(|| {
            LoomError::new(ErrorKind::Internal, "subagent context is not available")
        })?;
        let child_session_id = spec.child_session_id.as_str();
        let prompt = spec.prompt.as_str();
        let max_turns = spec.max_turns;
        let definition = &spec.definition;
        let worktree_path = if worktree {
            let path = worktree_path_for(&context.workspace, child_session_id)?;
            if !path.is_dir() {
                return Err(LoomError::new(
                    ErrorKind::ToolError,
                    format!("worktree does not exist: {}", path.display()),
                ));
            }
            Some(path)
        } else {
            None
        };
        let child_workspace = worktree_path
            .clone()
            .unwrap_or_else(|| context.workspace.clone());
        let max_image_bytes = context.config.media.resolved_read_max_image_bytes();
        let parent_tools = context.toolkit.active_tools();
        let mut assembled_tools = Vec::with_capacity(parent_tools.len() + 1);
        let delegate_tool: Arc<dyn Tool> = wrap_child_tool(
            Arc::new(
                DelegateTool::at_depth(self.clone(), spec.depth)
                    .with_parent_session(child_session_id.to_string()),
            ),
            &context.config,
        );
        let mut delegate_placed = false;
        for tool in &parent_tools {
            if tool.name() == DELEGATE_TOOL_NAME {
                if !delegate_placed {
                    assembled_tools.push(delegate_tool.clone());
                    delegate_placed = true;
                }
                continue;
            }
            if worktree_path.is_some()
                && let Some(rebound) = workspace_tool(
                    tool.name(),
                    &child_workspace,
                    max_image_bytes,
                    &context.config,
                )
            {
                assembled_tools.push(rebound);
            } else {
                assembled_tools.push(tool.clone());
            }
        }
        if !delegate_placed {
            assembled_tools.push(delegate_tool);
        }
        let max_depth = self.runtime.limits().max_depth;
        let child_tools = apply_tool_filter(
            assembled_tools,
            definition,
            spec.depth,
            max_depth,
            &SUBAGENT_EXCLUDED_TOOLS,
        );
        ensure_toolset_non_empty(definition, &child_tools)?;
        let definitions: Vec<ToolDefinition> = child_tools
            .iter()
            .map(|tool| ToolDefinition::from(&tool.spec()))
            .collect();
        let tool_names = crate::session_build::tool_names_from_definitions(&definitions);
        let mut system_prompt = crate::prompt::build_system_prompt_sections_with_trust(
            &child_workspace,
            &definitions,
            &context.resources,
            context.config.trust_project,
        );
        let subagent_prompt = if spec.depth < max_depth {
            SUBAGENT_PROMPT
        } else {
            SUBAGENT_PROMPT_LEAF
        };
        system_prompt.push(PromptSection::new("subagent", "Subagent", subagent_prompt));
        if let Some(definition_prompt) = definition
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
        {
            system_prompt.push(PromptSection::new(
                "subagent_definition",
                "Subagent Definition",
                definition_prompt,
            ));
        }
        let restriction: Option<Arc<dyn PermissionPolicy>> = definition
            .permission_mode
            .as_ref()
            .map(|mode| Arc::new(PolicyEngine::new(mode.clone())) as Arc<dyn PermissionPolicy>);
        let policy = Arc::new(context.permission_snapshot.narrowed(restriction));
        let permission_mode = definition
            .permission_mode
            .clone()
            .unwrap_or_else(|| context.permission_snapshot.mode().clone());
        let (child_provider, child_provider_name, child_model, child_params) =
            match definition.model.as_deref() {
                Some(reference) => {
                    let catalog = build_catalog(&context.config);
                    let resolved = crate::config::resolve_subagent_model(
                        &context.config,
                        &catalog,
                        &context.provider_name,
                        reference,
                    )?;
                    let provider = if resolved.provider == context.provider_name {
                        context.provider.clone()
                    } else if let Some(resolver) = &context.provider_resolver {
                        resolver(&resolved)?
                    } else {
                        crate::config::build_provider_with_config(&context.config, &resolved)?
                    };
                    let mut params = context.params.clone();
                    if params.max_tokens.is_none() && resolved.params.max_tokens.is_some() {
                        params.max_tokens = resolved.params.max_tokens;
                    }
                    (provider, resolved.provider, resolved.model, params)
                }
                None => (
                    context.provider.clone(),
                    logical_provider_name(&context),
                    context.model.clone(),
                    context.params.clone(),
                ),
            };
        let mut builder = Agent::builder(child_provider, child_model.clone())
            .tools(child_tools)
            .hooks(context.hooks.clone())
            .params(child_params)
            .max_turns(max_turns)
            .system_prompt(system_prompt.clone())
            .permission_mode(permission_mode)
            .permission_policy(policy);
        for middleware in &context.middlewares {
            builder = builder.middleware(Arc::clone(middleware));
        }
        let agent = builder.build();

        let store = context.store.clone();
        store.append(
            child_session_id,
            EntryKind::ModelChange {
                model: child_model.clone(),
                provider: Some(child_provider_name),
            },
        )?;
        record_prompt_snapshot(
            store.as_ref(),
            child_session_id,
            &system_prompt.render(),
            &system_prompt.sections,
            &tool_names,
        )?;
        store.append(
            child_session_id,
            EntryKind::Message {
                message: Message::user(prompt),
            },
        )?;

        let mut stream = agent.run(Vec::new(), prompt, cancel);
        let mut tool_results: Vec<ContentBlock> = Vec::new();
        let mut result_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut pending_calls: Vec<(String, String)> = Vec::new();
        let mut last_assistant_text = String::new();
        let mut end_reason: Option<AgentEndReason> = None;
        let mut stream_error: Option<LoomError> = None;
        while let Some(event) = stream.next().await {
            match &event {
                AgentEvent::MessageEnd { message } => {
                    // The host persists the child prompt itself; ignore the
                    // core agent's echoed user message event.
                    if message.role != Role::User {
                        if message.role == Role::Assistant {
                            let text = assistant_text(message);
                            if !text.is_empty() {
                                last_assistant_text = text;
                            }
                            for block in &message.content {
                                if let ContentBlock::ToolCall { id, name, .. } = block {
                                    pending_calls.push((id.clone(), name.clone()));
                                }
                            }
                        }
                        if message.role == Role::Tool {
                            let mut delivered = Vec::new();
                            for block in &message.content {
                                if let ContentBlock::ToolResult { tool_call_id, .. } = block {
                                    result_ids.insert(tool_call_id.clone());
                                    delivered.push(tool_call_id.clone());
                                }
                            }
                            if !delivered.is_empty() {
                                tool_results.retain(|block| match block {
                                    ContentBlock::ToolResult { tool_call_id, .. } => {
                                        !delivered.contains(tool_call_id)
                                    }
                                    _ => true,
                                });
                            }
                        }
                        store.append(
                            child_session_id,
                            EntryKind::Message {
                                message: message.clone(),
                            },
                        )?;
                        if let Some(usage) = message.usage {
                            record_usage(
                                store.as_ref(),
                                child_session_id,
                                &usage,
                                Some(child_model.as_str()),
                            )?;
                        }
                    }
                }
                AgentEvent::ToolExecutionUpdate {
                    tool_name, update, ..
                } => {
                    if let Some(progress) = &progress {
                        progress(json!({
                            "kind": "subagent_tool_update",
                            "tool": tool_name,
                            "update": update,
                        }));
                    }
                }
                AgentEvent::ToolExecutionEnd {
                    tool_call_id,
                    tool_name,
                    result,
                    is_error,
                } => {
                    if let Some(progress) = &progress {
                        progress(json!({
                            "kind": "subagent_tool_end",
                            "tool": tool_name,
                            "is_error": is_error,
                        }));
                    }
                    if result_ids.insert(tool_call_id.clone()) {
                        tool_results.push(ContentBlock::tool_result(
                            tool_call_id.clone(),
                            Some(tool_name.clone()),
                            result.content.clone(),
                            *is_error,
                        ));
                    }
                }
                AgentEvent::TurnEnd { .. } => {
                    if !tool_results.is_empty() {
                        let blocks = std::mem::take(&mut tool_results);
                        store.append(
                            child_session_id,
                            EntryKind::Message {
                                message: Message::tool_results(blocks),
                            },
                        )?;
                    }
                    pending_calls.retain(|(id, _)| !result_ids.contains(id));
                }
                AgentEvent::AgentEnd { reason } => {
                    end_reason = Some(reason.clone());
                }
                AgentEvent::Error { error } if stream_error.is_none() => {
                    stream_error = Some(error.clone());
                }
                _ => {}
            }
        }
        // Finalize any pending tool calls so the persisted child session
        // remains provider-valid and can be inspected after delegation returns.
        if !tool_results.is_empty() {
            let blocks = std::mem::take(&mut tool_results);
            store.append(
                child_session_id,
                EntryKind::Message {
                    message: Message::tool_results(blocks),
                },
            )?;
        }
        let synthetic_reason = match end_reason {
            Some(AgentEndReason::Cancelled) => "tool call cancelled",
            Some(AgentEndReason::Error) => "tool call aborted: agent run ended with error",
            Some(AgentEndReason::MaxTurns) => "tool call not completed: maximum turns reached",
            Some(AgentEndReason::Completed) | None => "tool call ended without a result",
        };
        let synthetic: Vec<ContentBlock> = pending_calls
            .into_iter()
            .filter(|(id, _)| !result_ids.contains(id))
            .map(|(id, name)| {
                ContentBlock::tool_result(
                    id,
                    Some(name),
                    vec![ContentBlock::text(synthetic_reason)],
                    true,
                )
            })
            .collect();
        if !synthetic.is_empty() {
            store.append(
                child_session_id,
                EntryKind::Message {
                    message: Message::tool_results(synthetic),
                },
            )?;
        }
        if let Some(error) = stream_error {
            let cleanup = context.config.subagent.resolved_worktree_cleanup();
            let warning =
                cleanup_warning(cleanup, false, &context.workspace, worktree_path.as_deref());
            apply_cleanup_warning(Err(error), warning)
        } else {
            let result = match end_reason {
                Some(AgentEndReason::Completed) => {
                    let diff_summary = match worktree_path.as_deref() {
                        Some(path) => worktree_diff_summary(path).map(|diff| {
                            Some(if diff.is_empty() {
                                format!("worktree: {}", path.display())
                            } else {
                                format!("worktree: {}\n{diff}", path.display())
                            })
                        }),
                        None => Ok(None),
                    };
                    diff_summary.map(|diff_summary| ChildRunResult {
                        final_text: last_assistant_text,
                        diff_summary,
                    })
                }
                Some(AgentEndReason::Cancelled) => Err(LoomError::cancel()),
                Some(AgentEndReason::MaxTurns) => Err(LoomError::new(
                    ErrorKind::ToolError,
                    format!("subagent exceeded max turns ({max_turns})"),
                )),
                Some(AgentEndReason::Error) => Err(LoomError::new(
                    ErrorKind::ToolError,
                    "subagent ended with error",
                )),
                None => Err(LoomError::new(
                    ErrorKind::ToolError,
                    "subagent stream ended without agent_end",
                )),
            };
            let cleanup = context.config.subagent.resolved_worktree_cleanup();
            let success = result.is_ok();
            let warning = cleanup_warning(
                cleanup,
                success,
                &context.workspace,
                worktree_path.as_deref(),
            );
            apply_cleanup_warning(result, warning)
        }
    }
}

fn wrap_child_tool(tool: Arc<dyn Tool>, config: &Config) -> Arc<dyn Tool> {
    if config.tools.default_timeout_ms.is_some() || !config.tools.timeouts.is_empty() {
        let timeout = config.tools.resolve_timeout(tool.name());
        return Arc::new(crate::tools::TimeoutTool::new(tool, timeout));
    }
    tool
}

fn workspace_tool(
    name: &str,
    workspace: &Path,
    max_image_bytes: usize,
    config: &Config,
) -> Option<Arc<dyn Tool>> {
    let tool: Arc<dyn Tool> = match name {
        "read" => Arc::new(crate::tools::ReadTool::with_max_image_bytes(
            workspace.to_path_buf(),
            max_image_bytes,
        )),
        "write" => Arc::new(crate::tools::WriteTool::new(workspace.to_path_buf())),
        "edit" => Arc::new(crate::tools::EditTool::new(workspace.to_path_buf())),
        "bash" => Arc::new(crate::tools::BashTool::new(workspace.to_path_buf())),
        "glob" => Arc::new(crate::tools::GlobTool::new(workspace.to_path_buf())),
        "grep" => Arc::new(crate::tools::GrepTool::new(workspace.to_path_buf())),
        _ => return None,
    };
    Some(wrap_child_tool(tool, config))
}

fn apply_cleanup_warning(
    result: Result<ChildRunResult, LoomError>,
    warning: Option<String>,
) -> Result<ChildRunResult, LoomError> {
    match (result, warning) {
        (Ok(mut run_result), Some(warning)) => {
            run_result.diff_summary = Some(match run_result.diff_summary.take() {
                Some(diff) => format!("{warning}\n{diff}"),
                None => warning,
            });
            Ok(run_result)
        }
        (Ok(run_result), None) => Ok(run_result),
        (Err(mut error), Some(warning)) => {
            error.message = format!("{warning}; {}", error.message);
            Err(error)
        }
        (Err(error), None) => Err(error),
    }
}

fn cleanup_warning(
    cleanup: WorktreeCleanup,
    success: bool,
    workspace: &Path,
    worktree: Option<&Path>,
) -> Option<String> {
    let path = worktree?;
    let remove = match cleanup {
        WorktreeCleanup::Keep => false,
        WorktreeCleanup::CleanOnSuccess => success,
        WorktreeCleanup::Clean => true,
    };
    if !remove {
        return None;
    }
    remove_worktree(workspace, path)
        .err()
        .map(|error| format!("warning: {error}"))
}

fn assistant_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn logical_provider_name(context: &SubagentContext) -> String {
    let mut config = context.config.clone();
    config.model = Some(context.model.clone());
    let catalog = crate::config::build_catalog(&config);
    crate::config::resolve_model_with_env(&config, &catalog, &|key| {
        if key == "LOOM_MODEL" {
            None
        } else {
            std::env::var(key).ok()
        }
    })
    .map(|resolved| resolved.provider)
    .unwrap_or_else(|_| context.provider.name().to_string())
}

fn git_output(workspace: &Path, args: &[&str]) -> Result<String, LoomError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()
        .map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!("failed to run git {}: {error}", args.join(" ")),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!("git {} failed: {stderr}", args.join(" ")),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git_output_with_index(
    workspace: &Path,
    args: &[&str],
    index: &str,
) -> Result<String, LoomError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .output()
        .map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!("failed to run git {}: {error}", args.join(" ")),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!("git {} failed: {stderr}", args.join(" ")),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn worktree_path_for(workspace: &Path, child_session_id: &str) -> Result<PathBuf, LoomError> {
    // `git -C` changes into the workspace before resolving later arguments, so
    // a relative workspace would otherwise make the worktree path relative to
    // the workspace itself instead of the process working directory.
    let workspace = std::path::absolute(workspace).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to resolve workspace path {}: {error}",
                workspace.display()
            ),
        )
    })?;
    Ok(workspace
        .join(".loom")
        .join("worktrees")
        .join(child_session_id))
}

fn create_worktree(workspace: &Path, child_session_id: &str) -> Result<PathBuf, LoomError> {
    let workspace = std::path::absolute(workspace).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to resolve workspace path {}: {error}",
                workspace.display()
            ),
        )
    })?;
    let repo_root = git_output(&workspace, &["rev-parse", "--show-toplevel"])?;
    if repo_root.trim().is_empty() {
        return Err(LoomError::new(
            ErrorKind::ToolError,
            "failed to resolve git repository root for worktree",
        ));
    }
    let worktree_path = worktree_path_for(&workspace, child_session_id)?;
    if let Some(parent) = worktree_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!(
                    "failed to create worktree directory {}: {error}",
                    parent.display()
                ),
            )
        })?;
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(&workspace)
        .arg("worktree")
        .arg("add")
        .arg("--detach")
        .arg(&worktree_path)
        .arg("HEAD")
        .output()
        .map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!("failed to run git worktree add: {error}"),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to create git worktree at {}: {stderr}",
                worktree_path.display()
            ),
        ));
    }
    Ok(worktree_path)
}

fn remove_worktree(workspace: &Path, worktree: &Path) -> Result<(), LoomError> {
    let workspace = std::path::absolute(workspace).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to resolve workspace path {}: {error}",
                workspace.display()
            ),
        )
    })?;
    let worktree = std::path::absolute(worktree).map_err(|error| {
        LoomError::new(
            ErrorKind::ToolError,
            format!(
                "failed to resolve worktree path {}: {error}",
                worktree.display()
            ),
        )
    })?;
    git_output(
        &workspace,
        &["worktree", "remove", "--force", &worktree.to_string_lossy()],
    )?;
    Ok(())
}

fn write_warning(error: &LoomError) -> String {
    format!("warning: {error}; untracked files may be missing from the diff summary")
}

fn worktree_diff_summary(worktree: &Path) -> Result<String, LoomError> {
    // Stage into a temporary index under the worktree's git directory so
    // untracked files appear in the summary without mutating the real index.
    let git_dir = git_output(worktree, &["rev-parse", "--absolute-git-dir"])?;
    let index_path = PathBuf::from(git_dir.trim()).join("loom-diff-index");
    let _ = std::fs::remove_file(&index_path);
    let index = index_path.to_string_lossy().into_owned();
    let _ = git_output_with_index(worktree, &["read-tree", "HEAD"], &index);
    let add_result = git_output_with_index(worktree, &["add", "-A"], &index);
    let diff_result = match &add_result {
        Ok(_) => git_output_with_index(worktree, &["diff", "--cached", "--stat", "HEAD"], &index),
        Err(_) => git_output(worktree, &["diff", "--stat", "HEAD"]),
    };
    let _ = std::fs::remove_file(&index_path);
    let diff = diff_result?;
    let summary = truncate_diff_summary(diff.trim_end());
    match add_result {
        Ok(_) => Ok(summary),
        Err(error) => {
            let warning = write_warning(&error);
            if summary.is_empty() {
                Ok(warning)
            } else {
                Ok(format!("{warning}\n{summary}"))
            }
        }
    }
}

fn truncate_diff_summary(trimmed: &str) -> String {
    if trimmed.len() <= WORKTREE_DIFF_LIMIT {
        return trimmed.to_string();
    }
    let mut end = WORKTREE_DIFF_LIMIT;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n... (diff summary truncated)", &trimmed[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_diff_summary_caps_bytes_on_char_boundary() {
        // 1500 three-byte characters are under the character limit but over
        // the byte limit.
        let summary = "文".repeat(1500);
        let truncated = truncate_diff_summary(&summary);
        let body = truncated
            .strip_suffix("\n... (diff summary truncated)")
            .expect("truncated summary carries a marker");
        assert!(body.len() <= WORKTREE_DIFF_LIMIT);
        assert!(body.len() > WORKTREE_DIFF_LIMIT - 4);
        assert_eq!(body, "文".repeat(body.len() / 3));
        assert!(std::str::from_utf8(body.as_bytes()).is_ok());
    }

    #[test]
    fn truncate_diff_summary_keeps_short_summary() {
        assert_eq!(truncate_diff_summary("a.txt | 1 +"), "a.txt | 1 +");
    }
}
