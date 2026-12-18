use async_trait::async_trait;
use loom_core::{
    CancellationToken, ErrorKind, ExecutionMode, LoomError, Tool, ToolContext, ToolResult,
    parse_tool_args,
};
use loom_session::EntryKind;
use loom_subagent::{
    ChildAgentRunner, ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionLauncher,
    ChildSessionMode, ChildSessionSpec, DELEGATE_TOOL_NAME, SubAgentEvent, SubagentProgress,
    SubagentRegistry,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::subagent::SubagentHost;

const MAX_STATUS_TEXT_CHARS: usize = 2000;

#[derive(Debug, Deserialize)]
struct DelegateArgs {
    prompt: String,
    #[serde(default)]
    subagent: Option<String>,
    #[serde(default)]
    worktree: bool,
}

fn delegate_description(registry: &SubagentRegistry) -> String {
    let definitions = registry
        .iter()
        .map(|definition| {
            let description = definition.description.trim();
            if description.is_empty() {
                definition.name.clone()
            } else {
                format!("{}: {description}", definition.name)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let definitions = if definitions.is_empty() {
        "none".to_string()
    } else {
        definitions
    };
    format!(
        "Delegate a bounded task to a fresh subagent and return its final answer.\nAvailable subagent definitions:\n{definitions}\nWhen making multiple parallel delegations into the shared workspace without worktrees, assign disjoint write sets."
    )
}

/// Delegate a bounded task to a fresh child session using a named definition.
pub struct DelegateTool {
    host: SubagentHost,
    depth: usize,
    parent_session_id: Option<String>,
    description: String,
}

impl DelegateTool {
    pub fn new(host: SubagentHost) -> Self {
        Self::at_depth(host, 0)
    }

    /// Build the delegation tool for a parent agent at `depth` (root is 0);
    /// each execution spawns a child at `depth + 1`.
    pub fn at_depth(host: SubagentHost, depth: usize) -> Self {
        let description = delegate_description(&host.registry());
        Self {
            host,
            depth,
            parent_session_id: None,
            description,
        }
    }

    /// Record the session id that owns this tool so nested delegations link to
    /// the immediate child session rather than the root session.
    pub fn with_parent_session(mut self, session_id: impl Into<String>) -> Self {
        self.parent_session_id = Some(session_id.into());
        self
    }
}

/// Per-call launcher carrying the coding-agent worktree flag outside the
/// generic subagent contract.
struct DelegateLauncher {
    host: SubagentHost,
    worktree: bool,
}

#[async_trait]
impl ChildSessionLauncher for DelegateLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        self.host
            .spawn_child_with_worktree(spec, self.worktree)
            .await
    }
}

struct DelegateRunner {
    host: SubagentHost,
    worktree: bool,
}

#[async_trait]
impl ChildAgentRunner for DelegateRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.host
            .run_child_with_worktree(&spec, self.worktree, cancel, progress)
            .await
    }
}

fn brief_name(prompt: &str) -> String {
    let collapsed = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(48).collect();
    if truncated.is_empty() {
        "subagent".to_string()
    } else {
        truncated
    }
}

fn truncate_status_text(text: &str) -> String {
    if text.chars().count() <= MAX_STATUS_TEXT_CHARS {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(MAX_STATUS_TEXT_CHARS - 3).collect();
    truncated.push_str("...");
    truncated
}

#[async_trait]
impl Tool for DelegateTool {
    fn name(&self) -> &str {
        DELEGATE_TOOL_NAME
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "Bounded task for the subagent; include all context it needs."
                },
                "subagent": {
                    "type": "string",
                    "description": "Named subagent definition to run; defaults to \"default\"."
                },
                "worktree": {
                    "type": "boolean",
                    "description": "Run the subagent in an isolated git worktree at .loom/worktrees/<session>; defaults to sharing the workspace."
                }
            },
            "required": ["prompt"]
        })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<DelegateArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if args.prompt.trim().is_empty() {
            return ToolResult::error_kind(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            );
        }
        let subagent_name = args
            .subagent
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("default");
        let definition = match self.host.resolve_definition(subagent_name) {
            Ok(definition) => definition,
            Err(error) => {
                return ToolResult::with_error(
                    error.clone(),
                    format!("delegation failed: {error}"),
                );
            }
        };
        let Some(context) = self.host.snapshot() else {
            return ToolResult::error_kind(
                ErrorKind::Internal,
                "subagent host context is not available",
            );
        };
        let depth = self.depth + 1;
        let parent_session_id = self
            .parent_session_id
            .clone()
            .unwrap_or_else(|| context.session_id.clone());
        let status_parent_session_id = parent_session_id.clone();
        let status_store = context.store.clone();
        let spec = ChildSessionSpec::new(parent_session_id, ChildSessionMode::Fresh)
            .with_name(brief_name(&args.prompt))
            .with_definition(definition.clone())
            .with_depth(depth);
        let updates = ctx.updates.clone();
        let progress: SubagentProgress = std::sync::Arc::new(move |update: Value| {
            if let Some(sender) = &updates {
                sender.send(update);
            }
        });
        let events = move |event: SubAgentEvent| {
            let data = match event {
                SubAgentEvent::Started {
                    child_session_id, ..
                } => json!({
                    "record": "status",
                    "child_session_id": child_session_id,
                    "status": "running",
                }),
                SubAgentEvent::Completed {
                    child_session_id,
                    summary,
                } => json!({
                    "record": "status",
                    "child_session_id": child_session_id,
                    "status": "completed",
                    "text": truncate_status_text(summary.as_deref().unwrap_or("")),
                }),
                SubAgentEvent::Failed {
                    child_session_id,
                    error,
                } => json!({
                    "record": "status",
                    "child_session_id": child_session_id,
                    "status": "failed",
                    "error": error,
                }),
                SubAgentEvent::Message { .. } => return,
            };
            let _ = status_store.append(
                &status_parent_session_id,
                EntryKind::Custom {
                    namespace: Some("subagent".to_string()),
                    data,
                },
            );
        };
        let runtime = self.host.runtime();
        let launcher = DelegateLauncher {
            host: self.host.clone(),
            worktree: args.worktree,
        };
        let runner = DelegateRunner {
            host: self.host.clone(),
            worktree: args.worktree,
        };
        let outcome = runtime
            .delegate_with_definition(
                &launcher,
                &runner,
                spec,
                &args.prompt,
                &definition,
                depth,
                ctx.cancel.clone(),
                Some(progress),
                Some(&events),
            )
            .await;
        match outcome {
            Ok(outcome) => {
                let mut parts = vec![outcome.result.final_text];
                if let Some(diff) = outcome.result.diff_summary {
                    parts.push(format!("--- subagent diff ---\n{diff}"));
                }
                parts.push(format!("subagent session: {}", outcome.child_session_id));
                ToolResult::text(parts.join("\n\n"))
            }
            Err(error) => {
                ToolResult::with_error(error.clone(), format!("delegation failed: {error}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text_truncates_at_char_boundary() {
        let short = "a".repeat(MAX_STATUS_TEXT_CHARS);
        assert_eq!(truncate_status_text(&short), short);
        let long = format!("{}é", "a".repeat(MAX_STATUS_TEXT_CHARS));
        let truncated = truncate_status_text(&long);
        assert_eq!(truncated.chars().count(), MAX_STATUS_TEXT_CHARS);
        assert!(truncated.ends_with("..."));
    }
}
