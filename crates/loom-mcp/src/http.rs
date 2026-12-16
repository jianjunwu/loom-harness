//! MCP streamable HTTP transport with OAuth token persistence hooks.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_core::{LoomError, parse_retry_after};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::transport::{
    DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, Transport, dispatch_progress, parse_response,
    progress_token, response_matches, rpc_notification, rpc_request, truncate,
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

#[derive(Clone)]
pub struct HttpConfig {
    pub url: String,
    pub oauth: Option<OAuthConfig>,
    pub headers: Vec<(String, String)>,
    /// Per-request timeout for both the HTTP client and the MCP client layer.
    pub request_timeout: Duration,
}

impl HttpConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            oauth: None,
            headers: Vec::new(),
            request_timeout: Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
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
    let mut error = LoomError::new(kind, message)
        .with_http_status(status)
        .with_phase(ErrorPhase::Transport);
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

pub struct HttpTransport {
    endpoint: String,
    client: Client,
    oauth: Option<OAuthConfig>,
    headers: Vec<(String, String)>,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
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
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let token = progress_token(&params);
        let payload = rpc_request(id, method, params);
        let response = self.send(&payload).await?;

        let is_sse = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));

        if is_sse {
            let bytes = response
                .bytes()
                .await
                .map_err(|e| transport_error("mcp http stream read failed", &e))?;
            let body = String::from_utf8_lossy(&bytes);
            parse_sse_response(&body, id, token.as_ref(), sink.as_ref())
        } else {
            let body = response
                .text()
                .await
                .map_err(|e| transport_error("mcp http body read failed", &e))?;
            let value: Value = serde_json::from_str(&body)
                .map_err(|e| malformed_json(format!("invalid JSON from mcp http server: {e}")))?;
            parse_response(id, value)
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
