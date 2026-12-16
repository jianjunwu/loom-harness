//! Host implementation for delegating bounded work to fresh child sessions.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex as StdMutex};

use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, ContentBlock, ErrorKind, LoomError, Message, ModelParams,
    ModelProvider, PermissionMode, PromptSection, Role, Tool, ToolDefinition,
};
use loom_policy::{PermissionRule, PolicyEngine};
use loom_resources::ResourceSet;
use loom_session::{EntryKind, SessionStore, record_prompt_snapshot, record_usage};
use loom_subagent::{
    ChildRunResult, ChildSessionHandle, ChildSessionMode, ChildSessionSpec, SubagentProgress,
    SubagentRuntime,
};
use serde_json::json;

use crate::config::Config;

const WORKTREE_DIFF_LIMIT: usize = 4000;
const SUBAGENT_PROMPT: &str =
    "Complete the delegated task and return a concise final answer; you cannot delegate further.";

/// Snapshot of the parent session state a child inherits at run and spawn time.
#[derive(Clone)]
pub struct SubagentContext {
    pub workspace: PathBuf,
    pub store: Arc<dyn SessionStore>,
    pub provider: Arc<dyn ModelProvider>,
    pub model: String,
    pub params: ModelParams,
    pub config: Config,
    pub session_id: String,
    pub permission_rules: Vec<PermissionRule>,
}

/// Shared delegation host: owns the runtime limits and a mutable current
/// context slot that sessions refresh whenever the active model, provider, or
/// session identity changes.
#[derive(Clone)]
pub struct SubagentHost {
    runtime: Arc<SubagentRuntime>,
    context: Arc<StdMutex<SubagentContext>>,
}

impl SubagentHost {
    pub fn new(context: SubagentContext) -> Self {
        let limits = context.config.subagent.resolved();
        Self {
            runtime: Arc::new(SubagentRuntime::new(limits)),
            context: Arc::new(StdMutex::new(context)),
        }
    }

    pub fn runtime(&self) -> Arc<SubagentRuntime> {
        self.runtime.clone()
    }

    /// Clone the current parent context, or `None` if the shared slot is
    /// poisoned.
    pub fn snapshot(&self) -> Option<SubagentContext> {
        self.context.lock().ok().map(|guard| guard.clone())
    }

    pub fn update_context(&self, context: SubagentContext) {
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
        if spec.mode == ChildSessionMode::Fork {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "fork mode is not supported for subagents",
            ));
        }
        let context = self.snapshot().ok_or_else(|| {
            LoomError::new(ErrorKind::Internal, "subagent context is not available")
        })?;
        let child = context.store.create()?;
        let data = json!({
            "parent_session_id": spec.parent_session_id.clone(),
            "parent_entry_id": spec.parent_entry_id.clone(),
            "mode": "fresh",
            "name": spec.name.clone(),
            "worktree": worktree,
        });
        context.store.append(
            &child.id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data,
            },
        )?;
        Ok(ChildSessionHandle {
            child_session_id: child.id,
            mode: spec.mode,
        })
    }
}

impl SubagentHost {
    /// Run a child agent loop in the parent workspace or a fresh git worktree.
    pub async fn run_child_with_worktree(
        &self,
        child_session_id: &str,
        prompt: &str,
        max_turns: usize,
        worktree: bool,
        cancel: loom_core::CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let context = self.snapshot().ok_or_else(|| {
            LoomError::new(ErrorKind::Internal, "subagent context is not available")
        })?;
        let worktree_path = if worktree {
            Some(create_worktree(&context.workspace, child_session_id)?)
        } else {
            None
        };
        let child_workspace = worktree_path
            .clone()
            .unwrap_or_else(|| context.workspace.clone());
        let max_image_bytes = context.config.media.resolved_read_max_image_bytes();
        let child_tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(crate::tools::ReadTool::with_max_image_bytes(
                child_workspace.clone(),
                max_image_bytes,
            )),
            Arc::new(crate::tools::WriteTool::new(child_workspace.clone())),
            Arc::new(crate::tools::EditTool::new(child_workspace.clone())),
            Arc::new(crate::tools::BashTool::new(child_workspace.clone())),
            Arc::new(crate::tools::GlobTool::new(child_workspace.clone())),
            Arc::new(crate::tools::GrepTool::new(child_workspace.clone())),
        ];
        let definitions: Vec<ToolDefinition> = child_tools
            .iter()
            .map(|tool| ToolDefinition::from(&tool.spec()))
            .collect();
        let tool_names = crate::session_build::tool_names_from_definitions(&definitions);
        let mut system_prompt = crate::prompt::build_system_prompt_sections_with_plan(
            &child_workspace,
            &definitions,
            &ResourceSet::default(),
            None,
        );
        system_prompt.push(PromptSection::new("subagent", "Subagent", SUBAGENT_PROMPT));
        let bypass = PermissionMode::new(PermissionMode::BYPASS);
        let policy = Arc::new(PolicyEngine::with_rules(
            bypass.clone(),
            context.permission_rules.clone(),
        ));
        // Child compaction is intentionally skipped; max_turns bounds the run.
        let agent = Agent::builder(context.provider.clone(), context.model.clone())
            .tools(child_tools)
            .params(context.params.clone())
            .max_turns(max_turns)
            .system_prompt(system_prompt.clone())
            .permission_mode(bypass)
            .permission_policy(policy)
            .build();

        let store = context.store.clone();
        store.append(
            child_session_id,
            EntryKind::ModelChange {
                model: context.model.clone(),
                provider: Some(context.provider.name().to_string()),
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
        let mut last_assistant_text = String::new();
        let mut end_reason: Option<AgentEndReason> = None;
        let mut stream_error: Option<LoomError> = None;
        while let Some(event) = stream.next().await {
            match &event {
                AgentEvent::MessageEnd { message } => {
                    if message.role == Role::Assistant {
                        last_assistant_text = assistant_text(message);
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
                            Some(context.model.as_str()),
                        )?;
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
                    tool_results.push(ContentBlock::tool_result(
                        tool_call_id.clone(),
                        Some(tool_name.clone()),
                        result.content.clone(),
                        *is_error,
                    ));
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
        if let Some(error) = stream_error {
            return Err(error);
        }
        match end_reason {
            Some(AgentEndReason::Completed) => {
                let diff_summary = match worktree_path.as_deref() {
                    Some(path) => {
                        let diff = worktree_diff_summary(path)?;
                        Some(if diff.is_empty() {
                            format!("worktree: {}", path.display())
                        } else {
                            format!("worktree: {}\n{diff}", path.display())
                        })
                    }
                    None => None,
                };
                Ok(ChildRunResult {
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
        }
    }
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

fn create_worktree(workspace: &Path, child_session_id: &str) -> Result<PathBuf, LoomError> {
    let repo_root = git_output(workspace, &["rev-parse", "--show-toplevel"])?;
    if repo_root.trim().is_empty() {
        return Err(LoomError::new(
            ErrorKind::ToolError,
            "failed to resolve git repository root for worktree",
        ));
    }
    let worktree_path = workspace
        .join(".loom")
        .join("worktrees")
        .join(child_session_id);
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
        .arg(workspace)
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

fn worktree_diff_summary(worktree: &Path) -> Result<String, LoomError> {
    // `git diff HEAD` omits untracked files, so stage new files in the worktree
    // first; the worktree stays on disk after the run for review.
    let _ = git_output(worktree, &["add", "-A"]);
    let diff = git_output(worktree, &["diff", "--stat", "HEAD"])?;
    let trimmed = diff.trim_end();
    if trimmed.chars().count() > WORKTREE_DIFF_LIMIT {
        let truncated: String = trimmed.chars().take(WORKTREE_DIFF_LIMIT).collect();
        Ok(format!("{truncated}\n... (diff summary truncated)"))
    } else {
        Ok(trimmed.to_string())
    }
}
