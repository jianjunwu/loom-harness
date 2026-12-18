use async_trait::async_trait;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::subagent::SubagentHost;

pub const STOP_SUBAGENT_TOOL_NAME: &str = "stop_subagent";

#[derive(Debug, Deserialize)]
struct StopSubagentArgs {
    child_session_id: String,
}

/// Cancel a running background subagent child.
pub struct StopSubagentTool {
    host: SubagentHost,
}

impl StopSubagentTool {
    pub fn new(host: SubagentHost) -> Self {
        Self { host }
    }
}

#[async_trait]
impl Tool for StopSubagentTool {
    fn name(&self) -> &str {
        STOP_SUBAGENT_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Stop a running background subagent child session. Stopped children do not send a completion notification."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "child_session_id": {
                    "type": "string",
                    "description": "Child session id of the running background subagent."
                }
            },
            "required": ["child_session_id"]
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
        let args = match parse_tool_args::<StopSubagentArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        match self.host.stop_subagent(&args.child_session_id) {
            Ok(()) => ToolResult::text(format!("stopped {}", args.child_session_id)),
            Err(error) => ToolResult::with_error(error.clone(), error.to_string()),
        }
    }
}
