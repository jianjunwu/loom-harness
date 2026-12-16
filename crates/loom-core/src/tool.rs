use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::cancellation::CancellationToken;
use crate::error::ErrorKind;
pub use crate::message::ToolResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Sequential,
    #[default]
    Parallel,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema object describing the tool's arguments.
    pub parameters: serde_json::Value,
    pub timeout: Option<Duration>,
    pub execution_mode: ExecutionMode,
}

/// Handle a tool uses to stream progress updates while it runs. Updates are
/// delivered as [`AgentEvent::ToolExecutionUpdate`](crate::event::AgentEvent)
/// before the call's terminal `ToolExecutionEnd`.
#[derive(Debug, Clone)]
pub struct ToolUpdateSender {
    tx: futures::channel::mpsc::UnboundedSender<serde_json::Value>,
}

impl ToolUpdateSender {
    pub fn new(tx: futures::channel::mpsc::UnboundedSender<serde_json::Value>) -> Self {
        Self { tx }
    }

    /// Returns false once the receiver is gone (run cancelled or call ended).
    pub fn send(&self, update: serde_json::Value) -> bool {
        self.tx.unbounded_send(update).is_ok()
    }
}

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub call_id: String,
    pub tool_name: String,
    pub cancel: CancellationToken,
    pub updates: Option<ToolUpdateSender>,
}

impl ToolContext {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Emit a progress update for this call; returns false when no update
    /// channel is attached or the receiver has been dropped.
    pub fn emit_update(&self, update: serde_json::Value) -> bool {
        self.updates
            .as_ref()
            .is_some_and(|sender| sender.send(update))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

impl From<&ToolSpec> for ToolDefinition {
    fn from(spec: &ToolSpec) -> Self {
        Self {
            name: spec.name.clone(),
            description: spec.description.clone(),
            parameters: spec.parameters.clone(),
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;

    fn description(&self) -> &str;

    /// JSON Schema for the tool's arguments.
    fn parameters(&self) -> serde_json::Value;

    fn timeout(&self) -> Option<Duration> {
        None
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    /// Whether the tool only observes state. Permission policies use this to
    /// distinguish read-only calls from mutating ones.
    fn is_read_only(&self) -> bool {
        false
    }

    /// Whether concurrent calls to this tool are safe. Tools with shared
    /// mutable state must opt out.
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.parameters(),
            timeout: self.timeout(),
            execution_mode: self.execution_mode(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult;
}

// The error side is the ready-made ToolResult a tool returns unchanged; boxing
// it would only complicate every `?` site in tool implementations.
#[allow(clippy::result_large_err)]
pub fn parse_tool_args<T: serde::de::DeserializeOwned>(
    args: serde_json::Value,
) -> Result<T, ToolResult> {
    serde_json::from_value(args).map_err(|e| {
        ToolResult::error_kind(ErrorKind::InvalidRequest, format!("invalid arguments: {e}"))
    })
}

pub fn schema_for<T: JsonSchema>() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(T)).expect("schema serializes to JSON")
}
