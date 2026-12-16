//! MCP stdio transport: newline-delimited JSON-RPC over a child process.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::transport::{
    DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, ServerNotification, Transport, dispatch_progress,
    parse_response, parse_server_notification, progress_token, rpc_notification, rpc_request,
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

struct PendingRequest {
    token: Option<Value>,
    sink: Option<ProgressSink>,
    responder: oneshot::Sender<Result<Value, LoomError>>,
}

#[derive(Default)]
struct ReaderState {
    pending: HashMap<u64, PendingRequest>,
    closed: Option<LoomError>,
}

impl ReaderState {
    fn fail_all(&mut self, error: LoomError) {
        if self.closed.is_none() {
            self.closed = Some(error.clone());
        }
        for (_, pending) in std::mem::take(&mut self.pending) {
            let _ = pending.responder.send(Err(error.clone()));
        }
    }
}

/// Removes the pending entry if the request is cancelled or times out while
/// waiting for the background reader.
struct PendingGuard {
    state: Arc<StdMutex<ReaderState>>,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending
            .remove(&self.id);
    }
}

fn lock_state(state: &StdMutex<ReaderState>) -> std::sync::MutexGuard<'_, ReaderState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn fail_reader(state: &StdMutex<ReaderState>, error: LoomError) {
    lock_state(state).fail_all(error);
}

fn dispatch_reader_message(
    state: &StdMutex<ReaderState>,
    notifications: &UnboundedSender<ServerNotification>,
    value: Value,
) {
    let response_id = value.get("id").and_then(Value::as_u64);
    if let Some(id) = response_id {
        let pending = lock_state(state).pending.remove(&id);
        if let Some(pending) = pending {
            let result = parse_response(id, value);
            let _ = pending.responder.send(result);
        }
        // Responses to unknown or already-cancelled ids are ignored.
        return;
    }
    let progress_targets: Vec<(Option<Value>, Option<ProgressSink>)> = {
        let guard = lock_state(state);
        guard
            .pending
            .values()
            .map(|pending| (pending.token.clone(), pending.sink.clone()))
            .collect()
    };
    let mut handled = false;
    for (token, sink) in &progress_targets {
        if dispatch_progress(&value, token.as_ref(), sink.as_ref()) {
            handled = true;
        }
    }
    if handled {
        return;
    }
    if let Some(notification) = parse_server_notification(&value)
        && notification.method != "notifications/progress"
    {
        let _ = notifications.send(notification);
    }
}

async fn write_message(stdin: &Mutex<ChildStdin>, value: &Value) -> Result<(), LoomError> {
    let mut line = serde_json::to_string(value).map_err(|e| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to serialize mcp message: {e}"),
        )
        .with_phase(ErrorPhase::Protocol)
    })?;
    line.push('\n');
    let mut stdin = stdin.lock().await;
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| transport_error(format!("mcp stdio write failed: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| transport_error(format!("mcp stdio flush failed: {e}")))
}

pub struct StdioTransport {
    /// Held so the child is killed on drop (`kill_on_drop`).
    _child: StdMutex<Child>,
    stdin: Mutex<ChildStdin>,
    /// Serializes requests while the background reader dispatches responses by
    /// id to the active waiter.
    request_lock: Mutex<()>,
    state: Arc<StdMutex<ReaderState>>,
    reader: StdMutex<Option<JoinHandle<()>>>,
    next_id: AtomicU64,
    _notifications: UnboundedSender<ServerNotification>,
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
        let state = Arc::new(StdMutex::new(ReaderState::default()));
        let reader_state = state.clone();
        let reader_notifications = notifications.clone();
        let reader = tokio::spawn(read_stdout(stdout, reader_state, reader_notifications));
        Ok(Self {
            _child: StdMutex::new(child),
            stdin: Mutex::new(stdin),
            request_lock: Mutex::new(()),
            state,
            reader: StdMutex::new(Some(reader)),
            next_id: AtomicU64::new(1),
            _notifications: notifications,
            notification_rx: StdMutex::new(Some(notification_rx)),
        })
    }

    fn closed_error(&self) -> Option<LoomError> {
        lock_state(&self.state).closed.clone()
    }
}

async fn read_stdout(
    stdout: ChildStdout,
    state: Arc<StdMutex<ReaderState>>,
    notifications: UnboundedSender<ServerNotification>,
) {
    let mut stdout = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let read = match stdout.read_line(&mut line).await {
            Ok(read) => read,
            Err(error) => {
                fail_reader(
                    &state,
                    transport_error(format!("mcp stdio read failed: {error}")),
                );
                return;
            }
        };
        if read == 0 {
            fail_reader(&state, transport_error("mcp stdio server closed stdout"));
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                fail_reader(
                    &state,
                    LoomError::new(
                        ErrorKind::Internal,
                        format!("invalid JSON from mcp stdio server: {error}"),
                    )
                    .with_phase(ErrorPhase::Transport),
                );
                return;
            }
        };
        dispatch_reader_message(&state, &notifications, value);
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        if let Some(reader) = self
            .reader
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            reader.abort();
        }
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
        let _serialized = self.request_lock.lock().await;
        let (responder, receiver) = oneshot::channel();
        {
            let mut state = lock_state(&self.state);
            if let Some(error) = &state.closed {
                return Err(error.clone());
            }
            state.pending.insert(
                id,
                PendingRequest {
                    token,
                    sink,
                    responder,
                },
            );
        }
        let _guard = PendingGuard {
            state: self.state.clone(),
            id,
        };
        write_message(&self.stdin, &message).await?;
        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(self
                .closed_error()
                .unwrap_or_else(|| transport_error("mcp stdio response channel closed"))),
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError> {
        let message = rpc_notification(method, params);
        write_message(&self.stdin, &message).await
    }

    fn take_notifications(&self) -> Option<UnboundedReceiver<ServerNotification>> {
        self.notification_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}
