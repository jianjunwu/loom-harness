use async_trait::async_trait;
use loom_core::{
    CancellationToken, ErrorKind, ExecutionMode, LoomError, Tool, ToolContext, ToolResult,
    parse_tool_args,
};
use loom_subagent::{
    ChildAgentRunner, ChildRunResult, ChildSessionHandle, ChildSessionLauncher, ChildSessionMode,
    ChildSessionSpec, SubagentProgress,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::subagent::SubagentHost;

#[derive(Debug, Deserialize)]
struct DelegateArgs {
    prompt: String,
    #[serde(default)]
    worktree: bool,
}

/// Delegate a bounded task to a fresh child session with a restricted tool set.
pub struct DelegateTool {
    host: SubagentHost,
}

impl DelegateTool {
    pub fn new(host: SubagentHost) -> Self {
        Self { host }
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
        child_session_id: &str,
        prompt: &str,
        max_turns: usize,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.host
            .run_child_with_worktree(
                child_session_id,
                prompt,
                max_turns,
                self.worktree,
                cancel,
                progress,
            )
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

#[async_trait]
impl Tool for DelegateTool {
    fn name(&self) -> &str {
        "delegate"
    }

    fn description(&self) -> &str {
        "Delegate a bounded task to a fresh subagent with read/write/edit/bash/glob/grep tools and return its final answer."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "Bounded task for the subagent; include all context it needs."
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
        ExecutionMode::Sequential
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_concurrency_safe(&self) -> bool {
        false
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
        let Some(context) = self.host.snapshot() else {
            return ToolResult::error_kind(
                ErrorKind::Internal,
                "subagent host context is not available",
            );
        };
        let spec = ChildSessionSpec::new(context.session_id.clone(), ChildSessionMode::Fresh)
            .with_name(brief_name(&args.prompt));
        let updates = ctx.updates.clone();
        let progress: SubagentProgress = std::sync::Arc::new(move |update: Value| {
            if let Some(sender) = &updates {
                sender.send(update);
            }
        });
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
            .delegate(
                &launcher,
                &runner,
                spec,
                &args.prompt,
                ctx.cancel.clone(),
                Some(progress),
                None,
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
