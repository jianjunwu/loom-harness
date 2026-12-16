use std::sync::Arc;

use async_trait::async_trait;
use loom_core::message::ToolResult;
use loom_core::tool::{Tool, ToolContext, parse_tool_args};
use serde::Deserialize;
use serde_json::{Value, json};

/// Built-in deterministic eval tools: `echo` and `fail`.
pub fn builtin_tools() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(EchoTool), Arc::new(FailTool)]
}

#[derive(Debug, Deserialize)]
struct EchoArgs {
    text: String,
}

/// Echoes `{text}` back as the tool result text.
#[derive(Debug, Default, Clone, Copy)]
pub struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echo the provided text back as the tool result."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "text": {
                    "type": "string",
                    "description": "Text to echo back."
                }
            },
            "required": ["text"]
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        match parse_tool_args::<EchoArgs>(args) {
            Ok(args) => ToolResult::text(args.text),
            Err(result) => result,
        }
    }
}

#[derive(Debug, Deserialize)]
struct FailArgs {
    #[serde(default)]
    message: Option<String>,
}

/// Always returns an error tool result using `{message}` (defaulting to a fixed text).
#[derive(Debug, Default, Clone, Copy)]
pub struct FailTool;

#[async_trait]
impl Tool for FailTool {
    fn name(&self) -> &str {
        "fail"
    }

    fn description(&self) -> &str {
        "Always fail with an error tool result."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "message": {
                    "type": "string",
                    "description": "Error message for the failed tool result."
                }
            }
        })
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        match parse_tool_args::<FailArgs>(args) {
            Ok(args) => ToolResult::error(
                args.message
                    .unwrap_or_else(|| "eval fail tool invoked".to_string()),
            ),
            Err(result) => result,
        }
    }
}
