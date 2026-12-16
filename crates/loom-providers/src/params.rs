//! Shared `ModelParams` wire mappings for standard sampling fields and the
//! provider-specific `extra` body overlay.

use loom_core::ToolChoice;
use serde_json::{Map, Value, json};

use crate::shared::json_f32;

fn insert_if_some(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        map.insert(key.to_string(), value);
    }
}

pub(crate) fn insert_top_p(map: &mut Map<String, Value>, top_p: Option<f32>) {
    insert_if_some(map, "top_p", top_p.map(json_f32));
}

pub(crate) fn insert_stop(map: &mut Map<String, Value>, stop: Option<&[String]>) {
    insert_if_some(map, "stop_sequences", stop.map(|stop| json!(stop)));
}

pub(crate) fn insert_stop_openai(map: &mut Map<String, Value>, stop: Option<&[String]>) {
    insert_if_some(map, "stop", stop.map(|stop| json!(stop)));
}

/// Anthropic uses `any` for a required tool and accepts an explicit
/// `{"type":"none"}` marker to disable tool calls.
pub(crate) fn insert_anthropic_tool_choice(
    map: &mut Map<String, Value>,
    choice: Option<&ToolChoice>,
) {
    let value = match choice {
        None => None,
        Some(ToolChoice::Auto) => Some(json!({"type": "auto"})),
        Some(ToolChoice::None) => Some(json!({"type": "none"})),
        Some(ToolChoice::Required) => Some(json!({"type": "any"})),
        Some(ToolChoice::Tool { name }) => Some(json!({"type": "tool", "name": name})),
    };
    insert_if_some(map, "tool_choice", value);
}

pub(crate) fn insert_openai_tool_choice(map: &mut Map<String, Value>, choice: Option<&ToolChoice>) {
    let value = match choice {
        None => None,
        Some(ToolChoice::Auto) => Some(json!("auto")),
        Some(ToolChoice::None) => Some(json!("none")),
        Some(ToolChoice::Required) => Some(json!("required")),
        Some(ToolChoice::Tool { name }) => Some(json!({
            "type": "function",
            "function": {"name": name},
        })),
    };
    insert_if_some(map, "tool_choice", value);
}

pub(crate) fn insert_responses_tool_choice(
    map: &mut Map<String, Value>,
    choice: Option<&ToolChoice>,
) {
    let value = match choice {
        None => None,
        Some(ToolChoice::Auto) => Some(json!("auto")),
        Some(ToolChoice::None) => Some(json!("none")),
        Some(ToolChoice::Required) => Some(json!("required")),
        Some(ToolChoice::Tool { name }) => Some(json!({
            "type": "function",
            "name": name,
        })),
    };
    insert_if_some(map, "tool_choice", value);
}

/// Merge provider-specific extras last so they can override standard fields.
pub(crate) fn merge_extra(map: &mut Map<String, Value>, extra: Option<&Map<String, Value>>) {
    if let Some(extra) = extra {
        for (key, value) in extra {
            map.insert(key.clone(), value.clone());
        }
    }
}
