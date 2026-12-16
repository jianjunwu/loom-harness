//! Adapter from MCP tools to `loom_core::Tool`.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{ExecutionMode, Tool, ToolContext, ToolResult};
use serde_json::Value;

use crate::client::McpClient;
use crate::types::McpTool;

pub struct McpToolAdapter {
    client: Arc<McpClient>,
    exposed_name: String,
    remote_name: String,
    description: String,
    parameters: Value,
}

impl McpToolAdapter {
    pub fn new(client: Arc<McpClient>, tool: McpTool) -> Self {
        Self {
            client,
            exposed_name: tool.name.clone(),
            remote_name: tool.name,
            description: tool.description.unwrap_or_default(),
            parameters: tool.input_schema,
        }
    }

    /// Prepend a literal prefix to the exposed name (e.g. `"server__"` makes
    /// `"tool"` appear as `"server__tool"`). The remote name is unchanged.
    pub fn with_name_prefix(mut self, prefix: &str) -> Self {
        self.exposed_name = format!("{prefix}{}", self.remote_name);
        self
    }
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn name(&self) -> &str {
        &self.exposed_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    /// Remote MCP tools may mutate arbitrary server-side state, so they opt
    /// out of parallel batches unless a loadout decides otherwise.
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        match self.client.call_tool(&self.remote_name, args).await {
            Ok(result) => ToolResult {
                content: result.content,
                is_error: result.is_error,
            },
            Err(error) => ToolResult::error(format!("mcp tool error: {error}")),
        }
    }
}

pub fn adapt_tools(client: Arc<McpClient>, tools: Vec<McpTool>) -> Vec<Arc<dyn Tool>> {
    tools
        .into_iter()
        .map(|tool| Arc::new(McpToolAdapter::new(client.clone(), tool)) as Arc<dyn Tool>)
        .collect()
}

/// Filter discovered tools by an optional allow-list of remote names,
/// preserving the server's ordering.
pub fn select_tools(tools: Vec<McpTool>, allow: Option<&[String]>) -> Vec<McpTool> {
    match allow {
        Some(allow) => tools
            .into_iter()
            .filter(|tool| allow.iter().any(|name| name == &tool.name))
            .collect(),
        None => tools,
    }
}
