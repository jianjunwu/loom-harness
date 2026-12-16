//! MCP client: initialize handshake, tool discovery, and tool calls.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::http::{HttpConfig, HttpTransport};
use crate::stdio::{StdioConfig, StdioTransport};
use crate::transport::{DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, Transport};
use crate::types::{McpCallResult, McpServerInfo, McpTool, parse_call_result};

const PROTOCOL_VERSION: &str = "2025-06-18";

pub struct McpClient {
    transport: Arc<dyn Transport>,
    server_info: McpServerInfo,
    request_timeout: Duration,
    next_progress_token: AtomicU64,
}

#[derive(Deserialize)]
struct ToolsListResult {
    #[serde(default)]
    tools: Vec<McpTool>,
    #[serde(default, rename = "nextCursor")]
    next_cursor: Option<String>,
}

async fn request_with_timeout(
    transport: &dyn Transport,
    method: &str,
    params: Value,
    sink: Option<ProgressSink>,
    timeout: Duration,
) -> Result<Value, LoomError> {
    match tokio::time::timeout(
        timeout,
        transport.request_with_progress(method, params, sink),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(LoomError::new(
            ErrorKind::Timeout,
            format!(
                "mcp request `{method}` timed out after {}ms",
                timeout.as_millis()
            ),
        )
        .with_phase(ErrorPhase::Transport)),
    }
}

impl McpClient {
    pub async fn connect_stdio(config: StdioConfig) -> Result<Self, LoomError> {
        let timeout = config.request_timeout;
        let transport = StdioTransport::connect(config).await?;
        Self::from_transport_with_timeout(Arc::new(transport), timeout).await
    }

    pub async fn connect_http(config: HttpConfig) -> Result<Self, LoomError> {
        let timeout = config.request_timeout;
        let transport = HttpTransport::new(config);
        Self::from_transport_with_timeout(Arc::new(transport), timeout).await
    }

    /// Perform the initialize handshake over an already-built transport using
    /// the default 120s per-request timeout.
    pub async fn from_transport(transport: Arc<dyn Transport>) -> Result<Self, LoomError> {
        Self::from_transport_with_timeout(
            transport,
            Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
        )
        .await
    }

    /// Perform the initialize handshake over an already-built transport with
    /// an explicit per-request timeout.
    pub async fn from_transport_with_timeout(
        transport: Arc<dyn Transport>,
        request_timeout: Duration,
    ) -> Result<Self, LoomError> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "loom-mcp",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        let result = request_with_timeout(
            transport.as_ref(),
            "initialize",
            params,
            None,
            request_timeout,
        )
        .await?;
        let server_info = McpServerInfo::from_initialize_result(&result);
        let client = Self {
            transport,
            server_info,
            request_timeout,
            next_progress_token: AtomicU64::new(1),
        };
        client.notify("notifications/initialized", None).await?;
        Ok(client)
    }

    pub fn server_info(&self) -> &McpServerInfo {
        &self.server_info
    }

    /// Per-request timeout applied to every request and exposed to the agent
    /// loop as the adapter tool's timeout.
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError> {
        match tokio::time::timeout(self.request_timeout, self.transport.notify(method, params))
            .await
        {
            Ok(result) => result,
            Err(_) => Err(LoomError::new(
                ErrorKind::Timeout,
                format!(
                    "mcp notification `{method}` timed out after {}ms",
                    self.request_timeout.as_millis()
                ),
            )
            .with_phase(ErrorPhase::Transport)),
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        sink: Option<ProgressSink>,
    ) -> Result<Value, LoomError> {
        request_with_timeout(
            self.transport.as_ref(),
            method,
            params,
            sink,
            self.request_timeout,
        )
        .await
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
            let result = self.request("tools/list", params, None).await?;
            let page: ToolsListResult = serde_json::from_value(result).map_err(|e| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("invalid tools/list result: {e}"),
                )
                .with_phase(ErrorPhase::Protocol)
            })?;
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
        self.call_tool_with_progress(name, arguments, None).await
    }

    /// Call a tool, forwarding `notifications/progress` for this call to
    /// `sink`. When a sink is attached the request carries a generated
    /// `_meta.progressToken` the server is expected to echo.
    pub async fn call_tool_with_progress(
        &self,
        name: &str,
        arguments: Value,
        sink: Option<ProgressSink>,
    ) -> Result<McpCallResult, LoomError> {
        let mut params = json!({
            "name": name,
            "arguments": arguments,
        });
        if sink.is_some() {
            let token = self.next_progress_token.fetch_add(1, Ordering::SeqCst);
            params["_meta"] = json!({ "progressToken": format!("loom-progress-{token}") });
        }
        let result = self.request("tools/call", params, sink).await?;
        parse_call_result(result)
    }
}
