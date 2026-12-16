//! `ModelProvider` adapter for Lua-registered providers.

use futures::StreamExt;
use loom_core::{LoomError, ModelEvent, ModelProvider, ModelRequest, ModelStream};
use loom_ext::ExtensionContext;
use serde_json::{Map, Value as JsonValue, json};

use crate::actor::ActorHandle;

pub(crate) struct LuaProvider {
    pub(crate) actor: ActorHandle,
    pub(crate) context: ExtensionContext,
    pub(crate) name: String,
    pub(crate) callback_key: String,
}

impl LuaProvider {
    fn record_error(&self, message: impl Into<String>) {
        self.actor
            .record_error(format!("provider:{}", self.name), message);
    }

    fn error_stream(&self, message: String) -> ModelStream {
        self.record_error(message.clone());
        let event = ModelEvent::Error(LoomError::provider(format!(
            "extension provider `{}` failed: {message}",
            self.name
        )));
        futures::stream::once(async move { event }).boxed()
    }
}

/// Converts one Lua provider event table into a model event. The legacy
/// `{ type = "error", error = "message" }` shorthand remains accepted.
pub(crate) fn parse_provider_event(item: JsonValue, name: &str) -> Result<ModelEvent, String> {
    if let JsonValue::Object(map) = &item
        && map.get("type").and_then(JsonValue::as_str) == Some("error")
        && let Some(JsonValue::String(message)) = map.get("error")
    {
        return Ok(ModelEvent::Error(LoomError::provider(message.clone())));
    }
    serde_json::from_value::<ModelEvent>(item)
        .map_err(|error| format!("invalid model event from extension provider `{name}`: {error}"))
}

fn serialize_request(request: &ModelRequest) -> Result<JsonValue, String> {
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
}

impl ModelProvider for LuaProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let request_json = match serialize_request(&request) {
            Ok(value) => value,
            Err(error) => {
                return self.error_stream(format!("failed to serialize request: {error}"));
            }
        };
        let (events, receiver) = futures::channel::mpsc::unbounded::<ModelEvent>();
        if let Err(message) = self.actor.send_stream(
            self.callback_key.clone(),
            self.name.clone(),
            request_json,
            self.context.clone(),
            events,
        ) {
            return self.error_stream(message);
        }
        receiver.boxed()
    }
}
