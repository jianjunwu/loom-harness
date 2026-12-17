//! MCP client for loom-harness.
//!
//! Speaks MCP over stdio (newline-delimited JSON-RPC) and streamable HTTP,
//! including session ids, SSE responses, and OAuth bearer token lookup through
//! an app-owned [`OAuthTokenStore`]. [`McpToolAdapter`] wraps discovered MCP
//! tools as [`loom_core::Tool`] values running sequentially by default.
//! Resource discovery and reads (`list_resources`, `read_resource`) expose
//! MCP resources as [`McpResource`] entries and [`loom_core::ContentBlock`]
//! values, mapping text content to text blocks and base64 blobs to media.

pub mod client;
pub mod http;
pub mod naming;
pub mod stdio;
pub mod tool;
pub mod transport;
pub mod types;

pub use client::McpClient;
pub use http::{
    HttpConfig, HttpTransport, OAuthConfig, OAuthToken, OAuthTokenStore, ReconnectConfig,
};
pub use naming::{
    MAX_TOOL_NAME_LENGTH, create_mcp_tool_name, mcp_namespace, sanitize_and_bound_tool_name,
    sanitize_tool_name,
};
pub use stdio::{StdioConfig, StdioTransport};
pub use tool::{McpToolAdapter, adapt_tools, select_tools};
pub use transport::{DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, ServerNotification, Transport};
pub use types::{McpCallResult, McpResource, McpServerInfo, McpTool, parse_resource_read_result};
