//! Provider request and response hooks.

use loom_core::{HookDecision, LoomError, Message, ModelRequest};
use serde_json::{Value as JsonValue, json};

use crate::convert::{LuaReply, json_type_name};
use crate::decision::{
    Decision, apply_modify_before_model, has_key, parse_decision, parse_messages_json,
    parse_model_params, unsupported_decision,
};
use crate::registrations::HookEvent;

use super::{HookRegistration, LuaHook};

fn parse_message_json(json: JsonValue) -> Result<Message, String> {
    if !matches!(json, JsonValue::Object(_) | JsonValue::Array(_)) {
        return Err(format!("expected table, got {}", json_type_name(&json)));
    }
    serde_json::from_value(json).map_err(|error| error.to_string())
}

pub(super) async fn before_provider_request(
    hook: &LuaHook,
    request: &mut ModelRequest,
) -> Result<HookDecision, LoomError> {
    let event = HookEvent::BeforeModelCall;
    for reg in hook.hooks_for(event) {
        let messages = hook.serialize(reg, "messages", &request.messages)?;
        let tools = hook.serialize(reg, "tools", &request.tools)?;
        let params = hook.serialize(reg, "params", &request.params)?;
        let mut event_json = json!({
            "type": reg.event_name.as_str(),
            "model": request.model,
            "messages": messages,
            "tools": tools,
            "params": params,
        });
        if let Some(system) = &request.system {
            event_json["system"] = json!(system);
        }
        let reply = hook.call(reg, event_json).await?;
        if reply.is_pass() {
            continue;
        }
        let json = match reply {
            LuaReply::Table(json) => json,
            other => {
                return Err(hook.invalid_return(reg, "table, nil, or false", &other));
            }
        };
        let JsonValue::Object(map) = &json else {
            return Err(hook.invalid_return(reg, "table, nil, or false", &LuaReply::Table(json)));
        };
        if let Some(decision) =
            parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))?
        {
            match decision {
                Decision::Continue => continue,
                Decision::Deny(reason) => return Ok(HookDecision::Deny(reason)),
                Decision::Ask(reason) => return Ok(HookDecision::Ask(reason)),
                Decision::Modify => {
                    let mut candidate = request.clone();
                    apply_modify_before_model(map, &mut candidate)
                        .map_err(|e| hook.fail(reg, e))?;
                    *request = candidate;
                    continue;
                }
            }
        }

        let mut candidate = request.clone();
        if let Some(value) = map.get("deny") {
            match value {
                JsonValue::Null | JsonValue::Bool(false) => {}
                JsonValue::Bool(true) => {
                    return Ok(HookDecision::Deny("denied by extension".to_string()));
                }
                JsonValue::String(reason) => return Ok(HookDecision::Deny(reason.clone())),
                other => {
                    return Err(hook.fail(
                        reg,
                        format!(
                            "invalid `deny` value: expected string or boolean, got {}",
                            json_type_name(other)
                        ),
                    ));
                }
            }
        }
        if let Some(value) = map.get("model") {
            match value {
                JsonValue::String(model) => candidate.model = model.clone(),
                other => {
                    return Err(hook.fail(
                        reg,
                        format!(
                            "invalid `model` value: expected string, got {}",
                            json_type_name(other)
                        ),
                    ));
                }
            }
        }
        // Legacy tables update only the keys they contain; `system` absent keeps
        // the current prompt and an explicit null clears it.
        if let Some(value) = map.get("system") {
            candidate.system = match value {
                JsonValue::Null => None,
                JsonValue::String(system) => Some(system.clone()),
                other => {
                    return Err(hook.fail(
                        reg,
                        format!(
                            "invalid `system` value: expected string, got {}",
                            json_type_name(other)
                        ),
                    ));
                }
            };
        }
        if let Some(value) = map.get("params") {
            candidate.params = parse_model_params(value.clone()).map_err(|e| hook.fail(reg, e))?;
        }
        if let Some(value) = map.get("messages") {
            candidate.messages = match value {
                value @ (JsonValue::Object(_) | JsonValue::Array(_)) => {
                    parse_messages_json(value.clone())
                        .map_err(|e| hook.fail(reg, format!("invalid `messages` value: {e}")))?
                }
                other => {
                    return Err(hook.fail(
                        reg,
                        format!(
                            "invalid `messages` value: expected table, got {}",
                            json_type_name(other)
                        ),
                    ));
                }
            };
        }
        *request = candidate;
    }
    Ok(HookDecision::Continue)
}

fn apply_legacy_response(
    hook: &LuaHook,
    reg: &HookRegistration,
    json: JsonValue,
    message: &mut Message,
) -> Result<(), LoomError> {
    let parsed = parse_message_json(json)
        .map_err(|e| hook.fail(reg, format!("invalid message returned: {e}")))?;
    *message = parsed;
    Ok(())
}

pub(super) async fn after_provider_response(
    hook: &LuaHook,
    message: &mut Message,
) -> Result<(), LoomError> {
    let event = HookEvent::AfterModelCall;
    for reg in hook.hooks_for(event) {
        let message_json = hook.serialize(reg, "message", &*message)?;
        let event_json = json!({
            "type": reg.event_name.as_str(),
            "message": message_json,
        });
        let reply = hook.call(reg, event_json).await?;
        if reply.is_pass() {
            continue;
        }
        let json = match reply {
            LuaReply::Table(json) => json,
            other => {
                return Err(hook.invalid_return(reg, "table or nil", &other));
            }
        };
        if let JsonValue::Object(map) = &json
            && let Some(decision) =
                parse_decision(map, &reg.event_name).map_err(|e| hook.fail(reg, e))?
        {
            match decision {
                Decision::Continue => continue,
                Decision::Modify => {
                    if has_key(map, "message") {
                        let value = map.get("message").cloned().unwrap_or(JsonValue::Null);
                        let parsed = parse_message_json(value)
                            .map_err(|e| hook.fail(reg, format!("invalid `message` value: {e}")))?;
                        *message = parsed;
                    }
                    continue;
                }
                Decision::Deny(_) | Decision::Ask(_) => {
                    unsupported_decision(&reg.event_name, decision)
                        .map_err(|e| hook.fail(reg, e))?;
                    continue;
                }
            }
        }
        apply_legacy_response(hook, reg, json, message)?;
    }
    Ok(())
}
