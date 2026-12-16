//! JSON fail-closed decision-table helpers for hooks and middleware.
//!
//! Every malformed return value is an `Err(String)`: wrapping hooks map it to a
//! hook error and middleware maps it to an error event/result. Nothing is
//! silently treated as pass-through.

use loom_core::{Message, ModelParams, ModelRequest, PromptSection};
use serde_json::{Map, Value as JsonValue};

use crate::convert::json_type_name;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Continue,
    Deny(String),
    Ask(String),
    Modify,
}

pub(crate) fn has_key(map: &Map<String, JsonValue>, key: &str) -> bool {
    map.contains_key(key)
}

/// Parses a message array table; an empty Lua table deserializes as `{}` and
/// means an empty list.
pub(crate) fn parse_messages_json(json: JsonValue) -> Result<Vec<Message>, String> {
    if let JsonValue::Object(map) = &json
        && map.is_empty()
    {
        return Ok(Vec::new());
    }
    if !matches!(json, JsonValue::Object(_) | JsonValue::Array(_)) {
        return Err(format!("expected table, got {}", json_type_name(&json)));
    }
    serde_json::from_value(json).map_err(|error| error.to_string())
}

pub(crate) fn parse_sections_json(json: JsonValue) -> Result<Vec<PromptSection>, String> {
    if let JsonValue::Object(map) = &json
        && map.is_empty()
    {
        return Ok(Vec::new());
    }
    if !matches!(json, JsonValue::Object(_) | JsonValue::Array(_)) {
        return Err(format!("expected table, got {}", json_type_name(&json)));
    }
    serde_json::from_value(json).map_err(|error| error.to_string())
}

pub(crate) fn apply_sections_json(
    value: JsonValue,
    sections: &mut Vec<PromptSection>,
    context: &str,
) -> Result<(), String> {
    match value {
        value @ (JsonValue::Array(_) | JsonValue::Object(_)) => {
            let parsed = parse_sections_json(value)
                .map_err(|error| format!("invalid {context}: {error}"))?;
            *sections = parsed;
            Ok(())
        }
        other => Err(format!(
            "invalid {context}: expected table, got {}",
            json_type_name(&other)
        )),
    }
}

fn decision_reason(map: &Map<String, JsonValue>, default: &str) -> Result<String, String> {
    match map.get("reason") {
        None | Some(JsonValue::Null) => Ok(default.to_string()),
        Some(JsonValue::String(reason)) => Ok(reason.clone()),
        Some(other) => Err(format!(
            "invalid `reason` value: expected string, got {}",
            json_type_name(other)
        )),
    }
}

/// Returns `None` when the table is a legacy-form return (no `decision` key).
pub(crate) fn parse_decision(
    map: &Map<String, JsonValue>,
    event: &str,
) -> Result<Option<Decision>, String> {
    let Some(raw) = map.get("decision") else {
        return Ok(None);
    };
    let name = match raw {
        JsonValue::String(name) => name.as_str(),
        other => {
            return Err(format!(
                "invalid `decision` value: expected string, got {}",
                json_type_name(other)
            ));
        }
    };
    match name {
        "continue" => Ok(Some(Decision::Continue)),
        "modify" => Ok(Some(Decision::Modify)),
        "deny" => Ok(Some(Decision::Deny(decision_reason(
            map,
            "denied by extension",
        )?))),
        "ask" => Ok(Some(Decision::Ask(decision_reason(
            map,
            "approval required by extension",
        )?))),
        other => Err(format!("unknown decision `{other}` from {event} hook")),
    }
}

/// Deny/ask only make sense on hooks returning a [`loom_core::HookDecision`].
pub(crate) fn unsupported_decision(event: &str, decision: Decision) -> Result<(), String> {
    match decision {
        Decision::Deny(reason) => Err(format!("{event} hook cannot deny: {reason}")),
        Decision::Ask(reason) => Err(format!("{event} hook cannot ask for approval: {reason}")),
        Decision::Continue | Decision::Modify => Ok(()),
    }
}

pub(crate) fn parse_model_params(value: JsonValue) -> Result<ModelParams, String> {
    if !matches!(value, JsonValue::Object(_) | JsonValue::Array(_)) {
        return Err(format!(
            "invalid `params` value: expected table, got {}",
            json_type_name(&value)
        ));
    }
    serde_json::from_value(value).map_err(|error| format!("invalid `params` value: {error}"))
}

pub(crate) fn apply_modify_before_model(
    map: &Map<String, JsonValue>,
    request: &mut ModelRequest,
) -> Result<(), String> {
    if let Some(value) = map.get("model") {
        match value {
            JsonValue::String(model) => request.model = model.clone(),
            other => {
                return Err(format!(
                    "invalid `model` value: expected string, got {}",
                    json_type_name(other)
                ));
            }
        }
    }
    if let Some(value) = map.get("system") {
        match value {
            JsonValue::String(system) => request.system = Some(system.clone()),
            JsonValue::Null => request.system = None,
            other => {
                return Err(format!(
                    "invalid `system` value: expected string, got {}",
                    json_type_name(other)
                ));
            }
        }
    }
    if let Some(value) = map.get("params").cloned() {
        request.params = parse_model_params(value)?;
    }
    if let Some(value) = map.get("messages") {
        match value {
            value @ (JsonValue::Object(_) | JsonValue::Array(_)) => {
                request.messages = parse_messages_json(value.clone())
                    .map_err(|error| format!("invalid `messages` value: {error}"))?;
            }
            other => {
                return Err(format!(
                    "invalid `messages` value: expected table, got {}",
                    json_type_name(other)
                ));
            }
        }
    }
    Ok(())
}
