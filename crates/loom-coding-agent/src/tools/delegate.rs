use async_trait::async_trait;
use loom_core::{
    ChildSessionMode, ChildSessionSpec, ErrorKind, ExecutionMode, SubagentProgress, Tool,
    ToolContext, ToolResult, parse_tool_args,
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
        let Some(context) = self.host.snapshot() else {
            return ToolResult::error_kind(
                ErrorKind::Internal,
                "subagent host context is not available",
            );
        };
        let spec = ChildSessionSpec::new(context.session_id.clone(), ChildSessionMode::Fresh)
            .with_worktree(args.worktree)
            .with_name(brief_name(&args.prompt));
        let updates = ctx.updates.clone();
        let progress: SubagentProgress = std::sync::Arc::new(move |update: Value| {
            if let Some(sender) = &updates {
                sender.send(update);
            }
        });
        let runtime = self.host.runtime();
        let outcome = runtime
            .delegate(
                &self.host,
                &self.host,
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
