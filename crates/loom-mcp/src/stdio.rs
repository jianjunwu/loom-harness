//! MCP stdio transport: newline-delimited JSON-RPC over a child process.

use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use loom_core::LoomError;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::transport::{
    Transport, parse_response, response_matches, rpc_notification, rpc_request,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdioConfig {
    pub command: String,
    pub args: Vec<String>,
    /// Extra environment variables merged into the child's inherited env.
    pub env: Vec<(String, String)>,
}

impl StdioConfig {
    pub fn new<S: Into<String>>(
        command: impl Into<String>,
        args: impl IntoIterator<Item = S>,
    ) -> Self {
        Self {
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
            env: Vec::new(),
        }
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
}

struct Inner {
    /// Held only so the child is killed on drop (`kill_on_drop`).
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Inner {
    async fn write_message(&mut self, value: &Value) -> Result<(), LoomError> {
        let mut line = serde_json::to_string(value)
            .map_err(|e| LoomError::Tool(format!("failed to serialize mcp message: {e}")))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| LoomError::Tool(format!("mcp stdio write failed: {e}")))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| LoomError::Tool(format!("mcp stdio flush failed: {e}")))
    }
}

pub struct StdioTransport {
    inner: Mutex<Inner>,
    next_id: AtomicU64,
}

impl StdioTransport {
    pub async fn connect(config: StdioConfig) -> Result<Self, LoomError> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .envs(config.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // stderr is discarded: server logs must not block on an unread pipe.
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|e| {
            LoomError::Tool(format!(
                "failed to spawn mcp stdio server `{}`: {e}",
                config.command
            ))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| LoomError::Tool("mcp stdio server has no stdin pipe".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| LoomError::Tool("mcp stdio server has no stdout pipe".into()))?;
        Ok(Self {
            inner: Mutex::new(Inner {
                _child: child,
                stdin,
                stdout: BufReader::new(stdout),
            }),
            next_id: AtomicU64::new(1),
        })
    }
}

#[async_trait]
impl Transport for StdioTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let message = rpc_request(id, method, params);
        let mut inner = self.inner.lock().await;
        inner.write_message(&message).await?;
        loop {
            let mut line = String::new();
            let read = inner
                .stdout
                .read_line(&mut line)
                .await
                .map_err(|e| LoomError::Tool(format!("mcp stdio read failed: {e}")))?;
            if read == 0 {
                return Err(LoomError::Tool("mcp stdio server closed stdout".into()));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(trimmed)
                .map_err(|e| LoomError::Tool(format!("invalid JSON from mcp stdio server: {e}")))?;
            if response_matches(&value, id) {
                return parse_response(id, value);
            }
            // Notifications and responses to other ids are ignored while
            // waiting for this request's reply.
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError> {
        let message = rpc_notification(method, params);
        let mut inner = self.inner.lock().await;
        inner.write_message(&message).await
    }
}
