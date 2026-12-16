//! MCP stdio transport: newline-delimited JSON-RPC over a child process.

use std::process::Stdio;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::transport::{
    DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, ServerNotification, Transport, dispatch_progress,
    parse_response, parse_server_notification, progress_token, response_matches, rpc_notification,
    rpc_request,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdioConfig {
    pub command: String,
    pub args: Vec<String>,
    /// Extra environment variables merged into the child's inherited env.
    pub env: Vec<(String, String)>,
    /// Per-request timeout applied by the client built from this config.
    pub request_timeout: Duration,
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
            request_timeout: Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
        }
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }
}

fn transport_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Network, message).with_phase(ErrorPhase::Transport)
}

struct Inner {
    /// Held only so the child is killed on drop (`kill_on_drop`).
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Inner {
    async fn write_message(&mut self, value: &Value) -> Result<(), LoomError> {
        let mut line = serde_json::to_string(value).map_err(|e| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize mcp message: {e}"),
            )
            .with_phase(ErrorPhase::Protocol)
        })?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| transport_error(format!("mcp stdio write failed: {e}")))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| transport_error(format!("mcp stdio flush failed: {e}")))
    }
}

pub struct StdioTransport {
    inner: Mutex<Inner>,
    next_id: AtomicU64,
    notifications: UnboundedSender<ServerNotification>,
    notification_rx: StdMutex<Option<UnboundedReceiver<ServerNotification>>>,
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
            transport_error(format!(
                "failed to spawn mcp stdio server `{}`: {e}",
                config.command
            ))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| transport_error("mcp stdio server has no stdin pipe"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| transport_error("mcp stdio server has no stdout pipe"))?;
        let (notifications, notification_rx) = unbounded_channel();
        Ok(Self {
            inner: Mutex::new(Inner {
                _child: child,
                stdin,
                stdout: BufReader::new(stdout),
            }),
            next_id: AtomicU64::new(1),
            notifications,
            notification_rx: StdMutex::new(Some(notification_rx)),
        })
    }
}

#[async_trait]
impl Transport for StdioTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError> {
        self.request_with_progress(method, params, None).await
    }

    async fn request_with_progress(
        &self,
        method: &str,
        params: Value,
        sink: Option<ProgressSink>,
    ) -> Result<Value, LoomError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let token = progress_token(&params);
        let message = rpc_request(id, method, params);
        let mut inner = self.inner.lock().await;
        inner.write_message(&message).await?;
        loop {
            let mut line = String::new();
            let read = inner
                .stdout
                .read_line(&mut line)
                .await
                .map_err(|e| transport_error(format!("mcp stdio read failed: {e}")))?;
            if read == 0 {
                return Err(transport_error("mcp stdio server closed stdout"));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(trimmed).map_err(|e| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("invalid JSON from mcp stdio server: {e}"),
                )
                .with_phase(ErrorPhase::Transport)
            })?;
            if response_matches(&value, id) {
                return parse_response(id, value);
            }
            // Progress for this request is forwarded to its sink; other
            // server notifications go to the notification stream, and
            // responses to other ids are ignored while waiting for the reply.
            if dispatch_progress(&value, token.as_ref(), sink.as_ref()) {
                continue;
            }
            if let Some(notification) = parse_server_notification(&value)
                && notification.method != "notifications/progress"
            {
                let _ = self.notifications.send(notification);
            }
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError> {
        let message = rpc_notification(method, params);
        let mut inner = self.inner.lock().await;
        inner.write_message(&message).await
    }

    fn take_notifications(&self) -> Option<UnboundedReceiver<ServerNotification>> {
        self.notification_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}
