//! Decision-table handling for hook callbacks (`decision = "continue" |
//! "deny" | "ask" | "modify"`).

use loom_core::{Message, ModelParams, ModelRequest, PromptSection};
use mlua::{Table, Value};
use serde_json::Value as JsonValue;

use crate::convert::{field, lua_to_json};
use crate::registrations::HookEvent;
use crate::runtime::LuaRuntime;

pub(crate) enum Decision {
    Continue,
    Deny(String),
    Ask(String),
    Modify,
}

fn record(runtime: &LuaRuntime, event: HookEvent, message: impl Into<String>) {
    runtime.record_error(event.error_source(), message);
}

pub(crate) fn has_key(table: &Table, key: &str) -> bool {
    table.contains_key(key).unwrap_or(false)
}

pub(crate) fn parse_messages_json(json: JsonValue) -> Result<Vec<Message>, String> {
    // An empty Lua table is the only way a script can spell an empty list here.
    if let JsonValue::Object(map) = &json
        && map.is_empty()
    {
        return Ok(Vec::new());
    }
    serde_json::from_value(json).map_err(|e| e.to_string())
}

fn parse_sections_json(json: JsonValue) -> Result<Vec<PromptSection>, String> {
    if let JsonValue::Object(map) = &json
        && map.is_empty()
    {
        return Ok(Vec::new());
    }
    serde_json::from_value(json).map_err(|e| e.to_string())
}

fn decision_reason(
    runtime: &LuaRuntime,
    event: HookEvent,
    table: &Table,
    default: &str,
) -> Option<String> {
    match field(table, "reason") {
        Value::Nil => Some(default.to_string()),
        Value::String(s) => Some(s.to_string_lossy()),
        other => {
            record(
                runtime,
                event,
                format!(
                    "invalid `reason` value: expected string, got {}",
                    other.type_name()
                ),
            );
            None
        }
    }
}

/// Returns `None` when the table is a legacy-form return (no `decision` key).
pub(crate) fn parse_decision(
    runtime: &LuaRuntime,
    event: HookEvent,
    table: &Table,
) -> Option<Decision> {
    let raw = match table.get::<Value>("decision") {
        Ok(value) => value,
        Err(e) => {
            record(runtime, event, e.to_string());
            return Some(Decision::Continue);
        }
    };
    if matches!(raw, Value::Nil) {
        return None;
    }
    let name = match raw {
        Value::String(s) => s.to_string_lossy(),
        other => {
            record(
                runtime,
                event,
                format!(
                    "invalid `decision` value: expected string, got {}",
                    other.type_name()
                ),
            );
            return Some(Decision::Continue);
        }
    };
    match name.as_str() {
        "continue" => Some(Decision::Continue),
        "modify" => Some(Decision::Modify),
        "deny" => Some(
            decision_reason(runtime, event, table, "denied by extension")
                .map(Decision::Deny)
                .unwrap_or(Decision::Continue),
        ),
        "ask" => Some(
            decision_reason(runtime, event, table, "approval required by extension")
                .map(Decision::Ask)
                .unwrap_or(Decision::Continue),
        ),
        other => {
            record(
                runtime,
                event,
                format!("unknown decision `{other}` from {} hook", event.as_str()),
            );
            Some(Decision::Continue)
        }
    }
}

/// Deny/ask only make sense on hooks returning a [`loom_core::HookDecision`];
/// elsewhere they are recorded as runtime errors and ignored.
pub(crate) fn unsupported_decision(
    runtime: &LuaRuntime,
    event: HookEvent,
    decision: Decision,
) -> Decision {
    match decision {
        Decision::Deny(reason) => {
            record(
                runtime,
                event,
                format!("{} hook cannot deny: {reason}", event.as_str()),
            );
            Decision::Continue
        }
        Decision::Ask(reason) => {
            record(
                runtime,
                event,
                format!("{} hook cannot ask for approval: {reason}", event.as_str()),
            );
            Decision::Continue
        }
        other => other,
    }
}

pub(crate) fn apply_sections_value(
    runtime: &LuaRuntime,
    event: HookEvent,
    value: Value,
    sections: &mut Vec<PromptSection>,
    context: &str,
) {
    match value {
        Value::Table(_) => match lua_to_json(value).and_then(parse_sections_json) {
            Ok(new_sections) => *sections = new_sections,
            Err(e) => record(runtime, event, format!("invalid {context}: {e}")),
        },
        other => record(
            runtime,
            event,
            format!(
                "invalid {context}: expected table, got {}",
                other.type_name()
            ),
        ),
    }
}

pub(crate) fn apply_modify_before_model(
    runtime: &LuaRuntime,
    event: HookEvent,
    table: &Table,
    request: &mut ModelRequest,
) {
    if has_key(table, "model") {
        match field(table, "model") {
            Value::String(s) => request.model = s.to_string_lossy(),
            other => record(
                runtime,
                event,
                format!(
                    "invalid `model` value: expected string, got {}",
                    other.type_name()
                ),
            ),
        }
    }
    if has_key(table, "system") {
        match field(table, "system") {
            Value::String(s) => request.system = Some(s.to_string_lossy()),
            Value::Nil => request.system = None,
            other => record(
                runtime,
                event,
                format!(
                    "invalid `system` value: expected string, got {}",
                    other.type_name()
                ),
            ),
        }
    }
    if has_key(table, "params") {
        match field(table, "params") {
            value @ Value::Table(_) => {
                let parsed = lua_to_json(value).and_then(|json| {
                    serde_json::from_value::<ModelParams>(json).map_err(|e| e.to_string())
                });
                match parsed {
                    Ok(params) => request.params = params,
                    Err(e) => record(runtime, event, format!("invalid `params` value: {e}")),
                }
            }
            other => record(
                runtime,
                event,
                format!(
                    "invalid `params` value: expected table, got {}",
                    other.type_name()
                ),
            ),
        }
    }
    if has_key(table, "messages") {
        match field(table, "messages") {
            value @ Value::Table(_) => {
                let parsed = lua_to_json(value).and_then(parse_messages_json);
                match parsed {
                    Ok(messages) => request.messages = messages,
                    Err(e) => record(runtime, event, format!("invalid `messages` value: {e}")),
                }
            }
            other => record(
                runtime,
                event,
                format!(
                    "invalid `messages` value: expected table, got {}",
                    other.type_name()
                ),
            ),
        }
    }
}
