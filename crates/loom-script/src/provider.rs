//! `ModelProvider` adapter for Lua-registered providers.

use std::sync::Arc;

use loom_core::{LoomError, ModelEvent, ModelProvider, ModelRequest, ModelStream};
use mlua::{Lua, Value};
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::{json_to_lua, lua_to_json};
use crate::runtime::{LuaRuntime, callback};

pub(crate) struct LuaProvider {
    pub(crate) runtime: Arc<LuaRuntime>,
    pub(crate) name: String,
    pub(crate) callback_key: String,
}

async fn call_provider(
    runtime: &LuaRuntime,
    callback_key: &str,
    request_json: &JsonValue,
) -> Result<Vec<JsonValue>, String> {
    let guard = runtime.lua.lock().await;
    let lua: &Lua = &guard;
    let request = json_to_lua(lua, request_json)
        .map_err(|e| format!("failed to convert request to Lua: {e}"))?;
    let func = callback(lua, callback_key).map_err(|e| e.to_string())?;
    let raw = func
        .call_async::<Value>(request)
        .await
        .map_err(|e| e.to_string())?;
    let json = match raw {
        Value::Table(_) => lua_to_json(raw)?,
        other => {
            return Err(format!(
                "stream callback must return a table of events, got {}",
                other.type_name()
            ));
        }
    };
    match json {
        JsonValue::Array(items) => Ok(items),
        JsonValue::Object(map) if map.is_empty() => Ok(Vec::new()),
        other => Err(format!(
            "stream callback must return an array table of events, got {other}"
        )),
    }
}

impl ModelProvider for LuaProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let runtime = Arc::clone(&self.runtime);
        let callback_key = self.callback_key.clone();
        let name = self.name.clone();
        let request_json = (|| -> Result<JsonValue, String> {
            let mut payload = Map::new();
            payload.insert("model".into(), json!(request.model));
            if let Some(system) = &request.system {
                payload.insert("system".into(), json!(system));
            }
            payload.insert(
                "messages".into(),
                serde_json::to_value(&request.messages).map_err(|e| e.to_string())?,
            );
            payload.insert(
                "tools".into(),
                serde_json::to_value(&request.tools).map_err(|e| e.to_string())?,
            );
            payload.insert(
                "params".into(),
                serde_json::to_value(&request.params).map_err(|e| e.to_string())?,
            );
            Ok(JsonValue::Object(payload))
        })();

        Box::pin(async_stream::stream! {
            let source = format!("provider:{name}");
            let request_json = match request_json {
                Ok(value) => value,
                Err(e) => {
                    let message = format!("failed to serialize request: {e}");
                    runtime.record_error(&source, message.clone());
                    yield ModelEvent::Error(LoomError::provider(format!(
                        "extension provider `{name}` failed: {message}"
                    )));
                    return;
                }
            };

            let items = match call_provider(&runtime, &callback_key, &request_json).await {
                Ok(items) => items,
                Err(message) => {
                    runtime.record_error(&source, message.clone());
                    yield ModelEvent::Error(LoomError::provider(format!(
                        "extension provider `{name}` failed: {message}"
                    )));
                    return;
                }
            };

            for item in items {
                let convenience_error = match &item {
                    JsonValue::Object(map)
                        if map.get("type").and_then(JsonValue::as_str) == Some("error") =>
                    {
                        match map.get("error") {
                            Some(JsonValue::String(message)) => Some(message.clone()),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some(message) = convenience_error {
                    yield ModelEvent::Error(LoomError::provider(message));
                    continue;
                }
                match serde_json::from_value::<ModelEvent>(item) {
                    Ok(event) => yield event,
                    Err(e) => {
                        let message = format!(
                            "invalid model event from extension provider `{name}`: {e}"
                        );
                        runtime.record_error(&source, message.clone());
                        yield ModelEvent::Error(LoomError::provider(message));
                    }
                }
            }
        })
    }
}
