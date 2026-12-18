use async_trait::async_trait;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult, parse_tool_args};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::subagent::{SendMessageOutcome, SubagentHost};

pub const SEND_MESSAGE_TOOL_NAME: &str = "send_message";

#[derive(Debug, Deserialize)]
struct SendMessageArgs {
    child_session_id: String,
    text: String,
}

/// Send follow-up input to a delegated child session, steering it when
/// running or resuming it when finished.
pub struct SendMessageTool {
    host: SubagentHost,
    caller_session_id: Option<String>,
}

impl SendMessageTool {
    pub fn new(host: SubagentHost) -> Self {
        Self {
            host,
            caller_session_id: None,
        }
    }

    /// Attribute child ownership and notifications to the calling child
    /// session for nested delegation.
    pub fn with_caller_session(mut self, session_id: impl Into<String>) -> Self {
        self.caller_session_id = Some(session_id.into());
        self
    }
}

#[async_trait]
impl Tool for SendMessageTool {
    fn name(&self) -> &str {
        SEND_MESSAGE_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Send a follow-up message to a delegated subagent session. A running child receives it as steering between turns; a finished child resumes with the message as a new turn."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "child_session_id": {
                    "type": "string",
                    "description": "Child session id returned by delegate or a notification."
                },
                "text": {
                    "type": "string",
                    "description": "Message to send to the child."
                }
            },
            "required": ["child_session_id", "text"]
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
        let args = match parse_tool_args::<SendMessageArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        let outcome = match &self.caller_session_id {
            Some(caller) => self
                .host
                .send_message_from(caller, &args.child_session_id, &args.text),
            None => self.host.send_message(&args.child_session_id, &args.text),
        };
        match outcome {
            Ok(SendMessageOutcome::Sent) => {
                ToolResult::text(format!("sent to {}", args.child_session_id))
            }
            Ok(SendMessageOutcome::Resumed) => {
                ToolResult::text(format!("resumed {}", args.child_session_id))
            }
            Err(error) => ToolResult::with_error(error.clone(), error.to_string()),
        }
    }
}
