use async_trait::async_trait;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::subagent::SubagentHost;

pub const RESPOND_TO_COORDINATOR_TOOL_NAME: &str = "respond_to_coordinator";

#[derive(Debug, Deserialize)]
struct RespondArgs {
    #[serde(default)]
    summary: String,
    message: String,
}

/// Child-only tool that reports a message to the immediate parent session and
/// wakes it. Injected after the definition tool filter so it cannot be
/// removed by an allowlist or disallowed_tools.
pub struct RespondToCoordinatorTool {
    host: SubagentHost,
    child_session_id: String,
}

impl RespondToCoordinatorTool {
    pub fn new(host: SubagentHost, child_session_id: impl Into<String>) -> Self {
        Self {
            host,
            child_session_id: child_session_id.into(),
        }
    }
}

#[async_trait]
impl Tool for RespondToCoordinatorTool {
    fn name(&self) -> &str {
        RESPOND_TO_COORDINATOR_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Send a message to the coordinator/parent session that delegated this task."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "string",
                    "description": "Short summary placed before the message."
                },
                "message": {
                    "type": "string",
                    "description": "Message text delivered to the coordinator."
                }
            },
            "required": ["summary", "message"]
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

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<RespondArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let text = if args.summary.trim().is_empty() {
            args.message
        } else {
            format!("{}\n{}", args.summary, args.message)
        };
        match self.host.report_to_parent(&self.child_session_id, &text) {
            Ok(()) => ToolResult::text("reported to parent"),
            Err(error) => ToolResult::with_error(error.clone(), error.to_string()),
        }
    }
}
