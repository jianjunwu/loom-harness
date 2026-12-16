//! MCP streamable HTTP transport with OAuth token persistence hooks.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_providers::{attach_http_status, http_status_of, parse_retry_after};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::transport::{
    DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, Transport, dispatch_progress, initialize_params,
    parse_response, progress_token, response_matches, rpc_notification, rpc_request, truncate,
};

const SESSION_HEADER: &str = "mcp-session-id";
const MAX_ERROR_BODY_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthToken {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
}

/// Persistence hook for OAuth tokens keyed by server name. The crate does not
/// pick a storage backend; apps own token files and refresh flows.
pub trait OAuthTokenStore: Send + Sync {
    fn load(&self, server: &str) -> Option<OAuthToken>;

    fn save(&self, server: &str, token: &OAuthToken) -> Result<(), LoomError>;

    fn clear(&self, _server: &str) -> Result<(), LoomError> {
        Ok(())
    }
}

#[derive(Clone)]
pub struct OAuthConfig {
    pub store: Arc<dyn OAuthTokenStore>,
    pub server: String,
}

impl OAuthConfig {
    fn authorization_header(&self) -> Option<String> {
        let token = self.store.load(&self.server)?;
        let scheme = match token.token_type.as_deref().map(str::trim) {
            Some(kind) if kind.eq_ignore_ascii_case("bearer") => kind,
            _ => "Bearer",
        };
        Some(format!("{scheme} {}", token.access_token))
    }
}

/// Bounded reconnect/retry policy for the streamable HTTP transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectConfig {
    /// Maximum attempts, including the first, for one safe request or for the
    /// re-initialize handshake.
    pub max_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(150),
            max_backoff: Duration::from_secs(2),
        }
    }
}

impl ReconnectConfig {
    /// Delay before retry number `attempt` (1-based), exponential and capped.
    fn delay(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(16);
        let delay = self.initial_backoff.saturating_mul(1u32 << shift);
        delay.min(self.max_backoff)
    }
}

#[derive(Clone)]
pub struct HttpConfig {
    pub url: String,
    pub oauth: Option<OAuthConfig>,
    pub headers: Vec<(String, String)>,
    /// Per-request timeout for both the HTTP client and the MCP client layer.
    pub request_timeout: Duration,
    /// Reconnect/retry policy used after the initialize handshake succeeded.
    pub reconnect: ReconnectConfig,
}

impl HttpConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            oauth: None,
            headers: Vec::new(),
            request_timeout: Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
            reconnect: ReconnectConfig::default(),
        }
    }

    pub fn with_oauth(
        mut self,
        store: Arc<dyn OAuthTokenStore>,
        server: impl Into<String>,
    ) -> Self {
        self.oauth = Some(OAuthConfig {
            store,
            server: server.into(),
        });
        self
    }

    pub fn with_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((key.into(), value.into()));
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn with_reconnect(mut self, reconnect: ReconnectConfig) -> Self {
        self.reconnect = reconnect;
        self
    }
}

fn config_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Config, message).with_phase(ErrorPhase::Setup)
}

fn transport_error(context: &str, error: &reqwest::Error) -> LoomError {
    let kind = if error.is_timeout() {
        ErrorKind::Timeout
    } else {
        ErrorKind::Network
    };
    LoomError::new(kind, format!("{context}: {error}")).with_phase(ErrorPhase::Transport)
}

fn malformed_json(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Internal, message).with_phase(ErrorPhase::Transport)
}

/// Classify a non-2xx HTTP status the same way providers do so retry and
/// protocol layers can branch on `kind` without parsing messages.
fn status_error(status: u16, retry_after: Option<&str>, body: &str) -> LoomError {
    let body = truncate(body.trim(), MAX_ERROR_BODY_CHARS);
    let message = format!("mcp http error (HTTP {status}): {body}");
    let kind = match status {
        401 | 403 => ErrorKind::Auth,
        404 => ErrorKind::NotFound,
        408 => ErrorKind::Timeout,
        429 => ErrorKind::RateLimit,
        400..=499 => ErrorKind::InvalidRequest,
        500..=599 => ErrorKind::Upstream,
        _ => ErrorKind::Upstream,
    };
    let mut error = attach_http_status(
        LoomError::new(kind, message).with_phase(ErrorPhase::Transport),
        status,
    );
    if status == 429
        && let Some(ms) = retry_after
            .and_then(parse_retry_after)
            .and_then(|d| u64::try_from(d.as_millis()).ok())
    {
        error = error.with_retry_after_ms(ms);
    }
    if matches!(kind, ErrorKind::Upstream) && !(500..=599).contains(&status) {
        error = error.with_retryable(false);
    }
    error
}

/// MCP streamable HTTP transport.
///
/// Server-initiated list-change notifications are not exposed: streamable HTTP
/// would need a separate GET SSE notification stream that this transport does
/// not open. Callers rely on reconnect/re-list instead. Notifications
/// multiplexed into a POST response SSE stream are skipped unless they are
/// progress for that request.
pub struct HttpTransport {
    endpoint: String,
    client: Client,
    oauth: Option<OAuthConfig>,
    headers: Vec<(String, String)>,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
    reconnect: ReconnectConfig,
    initialized: AtomicBool,
}

impl HttpTransport {
    pub fn new(config: HttpConfig) -> Self {
        let client = Client::builder()
            .timeout(config.request_timeout)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            endpoint: config.url,
            client,
            oauth: config.oauth,
            headers: config.headers,
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(1),
            reconnect: config.reconnect,
            initialized: AtomicBool::new(false),
        }
    }

    fn session_id(&self) -> Option<String> {
        self.session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_session_id(&self, session_id: String) {
        *self
            .session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session_id);
    }

    fn clear_session_id(&self) {
        *self
            .session_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    fn build_headers(&self) -> Result<Vec<(HeaderName, HeaderValue)>, LoomError> {
        let mut headers = vec![
            (CONTENT_TYPE, HeaderValue::from_static("application/json")),
            (
                ACCEPT,
                HeaderValue::from_static("application/json, text/event-stream"),
            ),
            // MCP streamable HTTP requires the negotiated protocol version on
            // post-initialize requests; the client only speaks this revision.
            (
                HeaderName::from_static("mcp-protocol-version"),
                HeaderValue::from_static("2025-06-18"),
            ),
        ];
        if let Some(session_id) = self.session_id() {
            let value = HeaderValue::from_str(&session_id)
                .map_err(|e| config_error(format!("invalid mcp session id header value: {e}")))?;
            headers.push((HeaderName::from_static(SESSION_HEADER), value));
        }
        for (key, value) in &self.headers {
            let name = HeaderName::from_bytes(key.as_bytes())
                .map_err(|e| config_error(format!("invalid mcp header name `{key}`: {e}")))?;
            let value = HeaderValue::from_str(value)
                .map_err(|e| config_error(format!("invalid mcp header value for `{key}`: {e}")))?;
            headers.push((name, value));
        }
        if let Some(authorization) = self
            .oauth
            .as_ref()
            .and_then(OAuthConfig::authorization_header)
        {
            let value = HeaderValue::from_str(&authorization)
                .map_err(|e| config_error(format!("invalid mcp OAuth token header value: {e}")))?;
            headers.push((AUTHORIZATION, value));
        }
        Ok(headers)
    }

    async fn send(&self, payload: &Value) -> Result<Response, LoomError> {
        let mut request = self.client.post(&self.endpoint);
        for (name, value) in self.build_headers()? {
            request = request.header(name, value);
        }
        let response = request
            .json(payload)
            .send()
            .await
            .map_err(|e| transport_error("mcp http request failed", &e))?;

        if let Some(session_id) = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
        {
            self.set_session_id(session_id.to_string());
        }

        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let body = response
                .text()
                .await
                .map_err(|e| transport_error("mcp http error body read failed", &e))?;
            return Err(status_error(status.as_u16(), retry_after.as_deref(), &body));
        }
        Ok(response)
    }

    async fn send_rpc_request(
        &self,
        id: u64,
        method: &str,
        params: &Value,
        sink: Option<ProgressSink>,
    ) -> Result<Value, LoomError> {
        let token = progress_token(params);
        let payload = rpc_request(id, method, params.clone());
        let response = self.send(&payload).await?;

        let is_sse = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));

        let result = if is_sse {
            let bytes = response
                .bytes()
                .await
                .map_err(|e| transport_error("mcp http stream read failed", &e))?;
            let body = String::from_utf8_lossy(&bytes);
            parse_sse_response(&body, id, token.as_ref(), sink.as_ref())?
        } else {
            let body = response
                .text()
                .await
                .map_err(|e| transport_error("mcp http body read failed", &e))?;
            let value: Value = serde_json::from_str(&body)
                .map_err(|e| malformed_json(format!("invalid JSON from mcp http server: {e}")))?;
            parse_response(id, value)?
        };
        if method == "initialize" {
            self.initialized.store(true, Ordering::SeqCst);
        }
        Ok(result)
    }

    fn is_session_not_found(&self, error: &LoomError) -> bool {
        http_status_of(error) == Some(404)
            && error.kind == ErrorKind::NotFound
            && self.session_id().is_some()
    }

    async fn reinitialize(&self) -> Result<(), LoomError> {
        let attempts = self.reconnect.max_attempts.max(1);
        let mut last_error = None;
        for attempt in 1..=attempts {
            match self.reinitialize_once().await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last_error = Some(error);
                    if attempt < attempts {
                        tokio::time::sleep(self.reconnect.delay(attempt)).await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            LoomError::new(ErrorKind::Internal, "mcp http reconnect failed")
                .with_phase(ErrorPhase::Transport)
        }))
    }

    async fn reinitialize_once(&self) -> Result<(), LoomError> {
        // The old session is gone; drop its header so initialize starts a new
        // session instead of being rejected with the stale id.
        self.clear_session_id();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let params = initialize_params();
        self.send_rpc_request(id, "initialize", &params, None)
            .await?;
        let payload = rpc_notification("notifications/initialized", None);
        self.send(&payload).await?;
        Ok(())
    }
}

/// Requests that are safe to retry after a post-send transport failure.
/// `tools/call` is deliberately excluded: it may mutate server state, so a
/// transport error after the request was sent is surfaced at most once (only
/// a 404 session-not-found rejection, which the server did not execute, is
/// retried after re-initialization).
fn is_safe_to_retry(method: &str) -> bool {
    matches!(method, "tools/list" | "resources/list" | "resources/read")
}

fn is_retryable_transport(error: &LoomError) -> bool {
    matches!(
        error.kind,
        ErrorKind::Network | ErrorKind::Timeout | ErrorKind::Upstream
    ) && error.retryable
}

#[async_trait]
impl Transport for HttpTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError> {
        self.request_with_progress(method, params, None).await
    }

    async fn request_with_progress(
        &self,
        method: &str,
        params: Value,
        sink: Option<ProgressSink>,
    ) -> Result<Value, LoomError> {
        let initialized = self.initialized.load(Ordering::SeqCst);
        let max_attempts = if initialized && is_safe_to_retry(method) {
            self.reconnect.max_attempts.max(1)
        } else {
            1
        };
        let mut attempt = 0u32;
        let mut reinitialized = false;
        loop {
            attempt += 1;
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            match self
                .send_rpc_request(id, method, &params, sink.clone())
                .await
            {
                Ok(value) => return Ok(value),
                Err(error) => {
                    if initialized && !reinitialized && self.is_session_not_found(&error) {
                        self.reinitialize().await?;
                        reinitialized = true;
                        continue;
                    }
                    if attempt < max_attempts && is_retryable_transport(&error) {
                        tokio::time::sleep(self.reconnect.delay(attempt)).await;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError> {
        let payload = rpc_notification(method, params);
        self.send(&payload).await?;
        Ok(())
    }
}

/// Extract the response for `id` from a minimal SSE stream: `data:` lines are
/// accumulated until a blank line, then parsed as one JSON message. Matching
/// progress notifications are forwarded to `sink`; other server notifications
/// and comments are skipped.
fn parse_sse_response(
    body: &str,
    id: u64,
    token: Option<&Value>,
    sink: Option<&ProgressSink>,
) -> Result<Value, LoomError> {
    let mut data_lines: Vec<String> = Vec::new();
    for line in body.lines() {
        if line.is_empty() {
            if let Some(result) = dispatch_sse_event(&mut data_lines, id, token, sink)? {
                return Ok(result);
            }
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            data_lines.push(rest.to_string());
        }
        // `event:`, `id:` and `retry:` fields do not affect the payload.
    }
    if let Some(result) = dispatch_sse_event(&mut data_lines, id, token, sink)? {
        return Ok(result);
    }
    Err(LoomError::new(
        ErrorKind::Internal,
        "mcp http stream ended without response",
    )
    .with_phase(ErrorPhase::Protocol))
}

fn dispatch_sse_event(
    data_lines: &mut Vec<String>,
    id: u64,
    token: Option<&Value>,
    sink: Option<&ProgressSink>,
) -> Result<Option<Value>, LoomError> {
    if data_lines.is_empty() {
        return Ok(None);
    }
    let payload = data_lines.join("\n");
    data_lines.clear();
    let value: Value = serde_json::from_str(&payload)
        .map_err(|e| malformed_json(format!("invalid JSON from mcp http stream: {e}")))?;
    if response_matches(&value, id) {
        parse_response(id, value).map(Some)
    } else {
        dispatch_progress(&value, token, sink);
        Ok(None)
    }
}
