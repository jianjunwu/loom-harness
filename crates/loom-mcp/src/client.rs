//! MCP client: initialize handshake, tool discovery, and tool calls.

use std::collections::HashSet;
use std::sync::Arc;

use loom_core::LoomError;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::http::{HttpConfig, HttpTransport};
use crate::stdio::{StdioConfig, StdioTransport};
use crate::transport::Transport;
use crate::types::{McpCallResult, McpServerInfo, McpTool, parse_call_result};

const PROTOCOL_VERSION: &str = "2025-06-18";

pub struct McpClient {
    transport: Arc<dyn Transport>,
    server_info: McpServerInfo,
}

#[derive(Deserialize)]
struct ToolsListResult {
    #[serde(default)]
    tools: Vec<McpTool>,
    #[serde(default, rename = "nextCursor")]
    next_cursor: Option<String>,
}

impl McpClient {
    pub async fn connect_stdio(config: StdioConfig) -> Result<Self, LoomError> {
        let transport = StdioTransport::connect(config).await?;
        Self::from_transport(Arc::new(transport)).await
    }

    pub async fn connect_http(config: HttpConfig) -> Result<Self, LoomError> {
        Self::from_transport(Arc::new(HttpTransport::new(config))).await
    }

    /// Perform the initialize handshake over an already-built transport.
    pub async fn from_transport(transport: Arc<dyn Transport>) -> Result<Self, LoomError> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "loom-mcp",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        let result = transport.request("initialize", params).await?;
        let server_info = McpServerInfo::from_initialize_result(&result);
        transport.notify("notifications/initialized", None).await?;
        Ok(Self {
            transport,
            server_info,
        })
    }

    pub fn server_info(&self) -> &McpServerInfo {
        &self.server_info
    }

    pub async fn list_tools(&self) -> Result<Vec<McpTool>, LoomError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: HashSet<String> = HashSet::new();
        loop {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.transport.request("tools/list", params).await?;
            let page: ToolsListResult = serde_json::from_value(result)
                .map_err(|e| LoomError::Tool(format!("invalid tools/list result: {e}")))?;
            tools.extend(page.tools);
            match page.next_cursor {
                // A repeated cursor would loop forever against a buggy server.
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(tools)
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<McpCallResult, LoomError> {
        let result = self
            .transport
            .request(
                "tools/call",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
            .await?;
        parse_call_result(result)
    }
}
