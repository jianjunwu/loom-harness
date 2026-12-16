//! JSON-RPC 2.0 helpers and the transport trait shared by stdio and HTTP.

use async_trait::async_trait;
use loom_core::LoomError;
use serde_json::{Map, Value, json};

pub use crate::http::{HttpConfig, HttpTransport, OAuthConfig, OAuthToken, OAuthTokenStore};
pub use crate::stdio::{StdioConfig, StdioTransport};

#[async_trait]
pub trait Transport: Send + Sync {
    /// Send a JSON-RPC request and wait for the response matching its id.
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError>;

    /// Send a JSON-RPC notification (no id, no response expected).
    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError>;
}

pub fn rpc_request(id: u64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

pub fn rpc_notification(method: &str, params: Option<Value>) -> Value {
    let mut obj = Map::new();
    obj.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    obj.insert("method".to_string(), Value::String(method.to_string()));
    if let Some(params) = params {
        obj.insert("params".to_string(), params);
    }
    Value::Object(obj)
}

/// True when the JSON value is a JSON-RPC response carrying the given id.
pub(crate) fn response_matches(value: &Value, id: u64) -> bool {
    value.get("id").and_then(Value::as_u64) == Some(id)
}

/// Parse a JSON-RPC response for `expected_id` into its result value.
///
/// JSON-RPC errors become [`LoomError::Tool`] rendered as
/// `mcp error {code}: {message}`.
pub fn parse_response(expected_id: u64, value: Value) -> Result<Value, LoomError> {
    let Some(obj) = value.as_object() else {
        return Err(LoomError::Tool(format!(
            "invalid JSON-RPC response: expected an object, got {}",
            truncate(&value.to_string(), 200)
        )));
    };

    if let Some(response_id) = obj.get("id")
        && !response_id.is_null()
        && response_id.as_u64() != Some(expected_id)
    {
        return Err(LoomError::Tool(format!(
            "mcp response id mismatch: expected {expected_id}, got {response_id}"
        )));
    }

    if let Some(error) = obj.get("error").filter(|err| !err.is_null()) {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        let mut rendered = format!("mcp error {code}: {message}");
        if let Some(data) = error.get("data").filter(|data| !data.is_null()) {
            let data = serde_json::to_string(data).unwrap_or_else(|_| data.to_string());
            rendered.push_str(&format!(" (data: {})", truncate(&data, 200)));
        }
        return Err(LoomError::Tool(rendered));
    }

    match obj.get("result") {
        Some(result) => Ok(result.clone()),
        None => Err(LoomError::Tool(format!(
            "invalid JSON-RPC response: missing result ({})",
            truncate(&value.to_string(), 200)
        ))),
    }
}

/// Bound error bodies so a huge HTML error page does not flood the transcript.
pub(crate) fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("...");
    out
}
