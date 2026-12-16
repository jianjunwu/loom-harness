//! MCP client for loom-harness.
//!
//! Speaks MCP over stdio (newline-delimited JSON-RPC) and streamable HTTP,
//! including session ids, SSE responses, and OAuth bearer token lookup through
//! an app-owned [`OAuthTokenStore`]. [`McpToolAdapter`] wraps discovered MCP
//! tools as [`loom_core::Tool`] values running sequentially by default.

pub mod client;
pub mod http;
pub mod stdio;
pub mod tool;
pub mod transport;
pub mod types;

pub use client::McpClient;
pub use http::{HttpConfig, HttpTransport, OAuthConfig, OAuthToken, OAuthTokenStore};
pub use stdio::{StdioConfig, StdioTransport};
pub use tool::{McpToolAdapter, adapt_tools, select_tools};
pub use transport::{DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, Transport};
pub use types::{McpCallResult, McpServerInfo, McpTool};
