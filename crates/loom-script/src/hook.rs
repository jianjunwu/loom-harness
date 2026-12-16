//! `Hook` adapter dispatching all Lua hook callbacks in registration order.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    Hook, HookDecision, LoomError, Message, ModelParams, ModelRequest, ToolCallContext, ToolResult,
};
use mlua::{Lua, Value};
use serde_json::{Value as JsonValue, json};

use crate::convert::{field, json_to_lua, lua_to_json};
use crate::registrations::{HookEvent, HookRegistration};
use crate::runtime::{LuaRuntime, callback};

pub(crate) struct LuaHook {
    pub(crate) runtime: Arc<LuaRuntime>,
    pub(crate) hooks: Vec<HookRegistration>,
}

struct HookCaller<'a> {
    runtime: &'a LuaRuntime,
    lua: &'a Lua,
    hooks: &'a [HookRegistration],
}

impl HookCaller<'_> {
    fn record(&self, event: HookEvent, message: impl Into<String>) {
        self.runtime.record_error(event.error_source(), message);
    }

    /// Builds a JSON event table for a callback. Returns `None` after recording
    /// an error if the event cannot be converted.
    fn event(&self, event: HookEvent, value: &JsonValue) -> Option<Value> {
        match json_to_lua(self.lua, value) {
            Ok(value) => Some(value),
            Err(e) => {
                self.record(event, format!("failed to build hook event: {e}"));
                None
            }
        }
    }

    async fn call(&self, event: HookEvent, reg: &HookRegistration, value: Value) -> Option<Value> {
        let func = match callback(self.lua, &reg.callback_key) {
            Ok(func) => func,
            Err(e) => {
                self.record(event, e.to_string());
                return None;
            }
        };
        match func.call_async::<Value>(value).await {
            Ok(value) => Some(value),
            Err(e) => {
                self.record(event, e.to_string());
                None
            }
        }
    }

    fn hooks_for(&self, event: HookEvent) -> impl Iterator<Item = &HookRegistration> {
        self.hooks.iter().filter(move |reg| reg.event == event)
    }
}

fn serialize<T: serde::Serialize>(value: &T) -> Result<JsonValue, String> {
    serde_json::to_value(value).map_err(|e| e.to_string())
}

fn parse_messages_json(json: JsonValue) -> Result<Vec<Message>, String> {
    // An empty Lua table is the only way a script can spell an empty list here.
    if let JsonValue::Object(map) = &json
        && map.is_empty()
    {
        return Ok(Vec::new());
    }
    serde_json::from_value(json).map_err(|e| e.to_string())
}

fn is_pass(value: &Value) -> bool {
    matches!(value, Value::Nil | Value::Boolean(false))
}

fn invalid_return(event: HookEvent, value: &Value, expected: &str) -> String {
    format!(
        "invalid return from {} hook: expected {expected}, got {}",
        event.as_str(),
        value.type_name()
    )
}

#[async_trait]
impl Hook for LuaHook {
    async fn transform_input(&self, input: &mut String) -> Result<(), LoomError> {
        const EVENT: HookEvent = HookEvent::TransformInput;
        let guard = self.runtime.lua.lock().await;
        let caller = HookCaller {
            runtime: &self.runtime,
            lua: &guard,
            hooks: &self.hooks,
        };
        for reg in caller.hooks_for(EVENT) {
            let event_json = json!({ "type": "transform_input", "input": input.as_str() });
            let Some(event) = caller.event(EVENT, &event_json) else {
                continue;
            };
            let Some(result) = caller.call(EVENT, reg, event).await else {
                continue;
            };
            match result {
                Value::Nil | Value::Boolean(false) => {}
                Value::String(s) => *input = s.to_string_lossy(),
                other => caller.record(EVENT, invalid_return(EVENT, &other, "string or nil")),
            }
        }
        Ok(())
    }

    async fn transform_context(&self, messages: &mut Vec<Message>) -> Result<(), LoomError> {
        const EVENT: HookEvent = HookEvent::TransformContext;
        let guard = self.runtime.lua.lock().await;
        let caller = HookCaller {
            runtime: &self.runtime,
            lua: &guard,
            hooks: &self.hooks,
        };
        for reg in caller.hooks_for(EVENT) {
            let messages_json = match serialize(&*messages) {
                Ok(value) => value,
                Err(e) => {
                    caller.record(EVENT, format!("failed to serialize messages: {e}"));
                    continue;
                }
            };
            let event_json = json!({ "type": "transform_context", "messages": messages_json });
            let Some(event) = caller.event(EVENT, &event_json) else {
                continue;
            };
            let Some(result) = caller.call(EVENT, reg, event).await else {
                continue;
            };
            if is_pass(&result) {
                continue;
            }
            if !matches!(result, Value::Table(_)) {
                caller.record(EVENT, invalid_return(EVENT, &result, "table or nil"));
                continue;
            }
            let parsed = lua_to_json(result).and_then(parse_messages_json);
            match parsed {
                Ok(new_messages) => *messages = new_messages,
                Err(e) => caller.record(EVENT, format!("invalid messages returned: {e}")),
            }
        }
        Ok(())
    }

    async fn before_model_call(
        &self,
        request: &mut ModelRequest,
    ) -> Result<HookDecision, LoomError> {
        const EVENT: HookEvent = HookEvent::BeforeModelCall;
        let guard = self.runtime.lua.lock().await;
        let caller = HookCaller {
            runtime: &self.runtime,
            lua: &guard,
            hooks: &self.hooks,
        };
        for reg in caller.hooks_for(EVENT) {
            let messages_json = match serialize(&request.messages) {
                Ok(value) => value,
                Err(e) => {
                    caller.record(EVENT, format!("failed to serialize messages: {e}"));
                    continue;
                }
            };
            let tools_json = match serialize(&request.tools) {
                Ok(value) => value,
                Err(e) => {
                    caller.record(EVENT, format!("failed to serialize tools: {e}"));
                    continue;
                }
            };
            let params_json = match serialize(&request.params) {
                Ok(value) => value,
                Err(e) => {
                    caller.record(EVENT, format!("failed to serialize params: {e}"));
                    continue;
                }
            };
            let mut event_json = json!({
                "type": "before_model_call",
                "model": request.model,
                "messages": messages_json,
                "tools": tools_json,
                "params": params_json,
            });
            if let Some(system) = &request.system {
                event_json["system"] = json!(system);
            }
            let Some(event) = caller.event(EVENT, &event_json) else {
                continue;
            };
            let Some(result) = caller.call(EVENT, reg, event).await else {
                continue;
            };
            if is_pass(&result) {
                continue;
            }
            let Value::Table(table) = result else {
                caller.record(
                    EVENT,
                    invalid_return(EVENT, &result, "table, nil, or false"),
                );
                continue;
            };

            match field(&table, "deny") {
                Value::Nil | Value::Boolean(false) => {}
                Value::Boolean(true) => {
                    return Ok(HookDecision::Deny("denied by extension".to_string()));
                }
                Value::String(s) => return Ok(HookDecision::Deny(s.to_string_lossy())),
                other => caller.record(
                    EVENT,
                    format!(
                        "invalid `deny` value: expected string or boolean, got {}",
                        other.type_name()
                    ),
                ),
            }

            match field(&table, "model") {
                Value::Nil => {}
                Value::String(s) => request.model = s.to_string_lossy(),
                other => caller.record(
                    EVENT,
                    format!(
                        "invalid `model` value: expected string, got {}",
                        other.type_name()
                    ),
                ),
            }

            // A returned table fully specifies the system prompt: omitting it
            // (Lua nil) clears request.system to None.
            match field(&table, "system") {
                Value::Nil => request.system = None,
                Value::String(s) => request.system = Some(s.to_string_lossy()),
                other => caller.record(
                    EVENT,
                    format!(
                        "invalid `system` value: expected string, got {}",
                        other.type_name()
                    ),
                ),
            }

            match field(&table, "params") {
                Value::Nil => {}
                value @ Value::Table(_) => {
                    let parsed = lua_to_json(value).and_then(|json| {
                        serde_json::from_value::<ModelParams>(json).map_err(|e| e.to_string())
                    });
                    match parsed {
                        Ok(params) => request.params = params,
                        Err(e) => caller.record(EVENT, format!("invalid `params` value: {e}")),
                    }
                }
                other => caller.record(
                    EVENT,
                    format!(
                        "invalid `params` value: expected table, got {}",
                        other.type_name()
                    ),
                ),
            }

            match field(&table, "messages") {
                Value::Nil => {}
                value @ Value::Table(_) => {
                    let parsed = lua_to_json(value).and_then(parse_messages_json);
                    match parsed {
                        Ok(messages) => request.messages = messages,
                        Err(e) => caller.record(EVENT, format!("invalid `messages` value: {e}")),
                    }
                }
                other => caller.record(
                    EVENT,
                    format!(
                        "invalid `messages` value: expected table, got {}",
                        other.type_name()
                    ),
                ),
            }
        }
        Ok(HookDecision::Continue)
    }

    async fn after_model_call(&self, message: &mut Message) -> Result<(), LoomError> {
        const EVENT: HookEvent = HookEvent::AfterModelCall;
        let guard = self.runtime.lua.lock().await;
        let caller = HookCaller {
            runtime: &self.runtime,
            lua: &guard,
            hooks: &self.hooks,
        };
        for reg in caller.hooks_for(EVENT) {
            let message_json = match serialize(&*message) {
                Ok(value) => value,
                Err(e) => {
                    caller.record(EVENT, format!("failed to serialize message: {e}"));
                    continue;
                }
            };
            let event_json = json!({ "type": "after_model_call", "message": message_json });
            let Some(event) = caller.event(EVENT, &event_json) else {
                continue;
            };
            let Some(result) = caller.call(EVENT, reg, event).await else {
                continue;
            };
            if is_pass(&result) {
                continue;
            }
            if !matches!(result, Value::Table(_)) {
                caller.record(EVENT, invalid_return(EVENT, &result, "table or nil"));
                continue;
            }
            let parsed = lua_to_json(result).and_then(|json| {
                serde_json::from_value::<Message>(json).map_err(|e| e.to_string())
            });
            match parsed {
                Ok(new_message) => *message = new_message,
                Err(e) => caller.record(EVENT, format!("invalid message returned: {e}")),
            }
        }
        Ok(())
    }

    async fn before_tool_call(
        &self,
        call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        const EVENT: HookEvent = HookEvent::BeforeToolCall;
        let guard = self.runtime.lua.lock().await;
        let caller = HookCaller {
            runtime: &self.runtime,
            lua: &guard,
            hooks: &self.hooks,
        };
        for reg in caller.hooks_for(EVENT) {
            let event_json = json!({
                "type": "before_tool_call",
                "tool_call_id": call.call_id,
                "tool_name": call.tool_name,
                "arguments": call.arguments,
            });
            let Some(event) = caller.event(EVENT, &event_json) else {
                continue;
            };
            let Some(result) = caller.call(EVENT, reg, event).await else {
                continue;
            };
            if is_pass(&result) {
                continue;
            }
            let Value::Table(table) = result else {
                caller.record(
                    EVENT,
                    invalid_return(EVENT, &result, "table, nil, or false"),
                );
                continue;
            };

            let deny = field(&table, "deny");
            let has_deny = !matches!(deny, Value::Nil);
            match deny {
                Value::Nil | Value::Boolean(false) => {}
                Value::Boolean(true) => {
                    return Ok(HookDecision::Deny("denied by extension".to_string()));
                }
                Value::String(s) => return Ok(HookDecision::Deny(s.to_string_lossy())),
                other => caller.record(
                    EVENT,
                    format!(
                        "invalid `deny` value: expected string or boolean, got {}",
                        other.type_name()
                    ),
                ),
            }

            let arguments = field(&table, "arguments");
            let has_arguments = !matches!(arguments, Value::Nil);
            let tool_name = field(&table, "tool_name");
            let has_tool_name = !matches!(tool_name, Value::Nil);

            if has_arguments || has_tool_name {
                if has_arguments {
                    match lua_to_json(arguments) {
                        Ok(json) => call.arguments = json,
                        Err(e) => caller.record(EVENT, format!("invalid `arguments` value: {e}")),
                    }
                }
                if has_tool_name {
                    match tool_name {
                        Value::String(s) => call.tool_name = s.to_string_lossy(),
                        other => caller.record(
                            EVENT,
                            format!(
                                "invalid `tool_name` value: expected string, got {}",
                                other.type_name()
                            ),
                        ),
                    }
                }
            } else if !has_deny {
                // No recognized keys: the table itself is the replacement arguments object.
                match lua_to_json(Value::Table(table)) {
                    Ok(json) => call.arguments = json,
                    Err(e) => caller.record(EVENT, format!("invalid arguments table: {e}")),
                }
            }
        }
        Ok(HookDecision::Continue)
    }

    async fn after_tool_call(
        &self,
        call: &ToolCallContext,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        const EVENT: HookEvent = HookEvent::AfterToolCall;
        let guard = self.runtime.lua.lock().await;
        let caller = HookCaller {
            runtime: &self.runtime,
            lua: &guard,
            hooks: &self.hooks,
        };
        for reg in caller.hooks_for(EVENT) {
            let result_json = match serialize(&*result) {
                Ok(value) => value,
                Err(e) => {
                    caller.record(EVENT, format!("failed to serialize result: {e}"));
                    continue;
                }
            };
            let event_json = json!({
                "type": "after_tool_call",
                "tool_call_id": call.call_id,
                "tool_name": call.tool_name,
                "arguments": call.arguments,
                "result": result_json,
            });
            let Some(event) = caller.event(EVENT, &event_json) else {
                continue;
            };
            let Some(raw) = caller.call(EVENT, reg, event).await else {
                continue;
            };
            if is_pass(&raw) {
                continue;
            }
            let Value::Table(table) = raw else {
                caller.record(EVENT, invalid_return(EVENT, &raw, "table, nil, or false"));
                continue;
            };
            apply_tool_result_replacement(&caller, EVENT, &table, result);
        }
        Ok(())
    }
}

fn apply_tool_result_replacement(
    caller: &HookCaller<'_>,
    event: HookEvent,
    table: &mlua::Table,
    result: &mut ToolResult,
) {
    match field(table, "error") {
        Value::Nil => {}
        Value::String(s) => {
            *result = ToolResult::error(s.to_string_lossy());
            return;
        }
        other => {
            caller.record(
                event,
                format!(
                    "invalid `error` replacement: expected string, got {}",
                    other.type_name()
                ),
            );
            return;
        }
    }

    let content = field(table, "content");
    match content {
        Value::Nil => {
            caller.record(
                event,
                "invalid after_tool_call return: table must contain `error` or `content`",
            );
        }
        Value::String(s) => {
            let is_error = match field(table, "is_error") {
                Value::Nil => false,
                Value::Boolean(b) => b,
                other => {
                    caller.record(
                        event,
                        format!(
                            "invalid `is_error` value: expected boolean, got {}",
                            other.type_name()
                        ),
                    );
                    return;
                }
            };
            *result = if is_error {
                ToolResult::error(s.to_string_lossy())
            } else {
                ToolResult::text(s.to_string_lossy())
            };
        }
        Value::Table(content_table) if matches!(content_table.len(), Ok(0)) => {
            let is_error = match field(table, "is_error") {
                Value::Nil => false,
                Value::Boolean(b) => b,
                other => {
                    caller.record(
                        event,
                        format!(
                            "invalid `is_error` value: expected boolean, got {}",
                            other.type_name()
                        ),
                    );
                    return;
                }
            };
            *result = ToolResult {
                content: Vec::new(),
                is_error,
            };
        }
        Value::Table(_) => {
            let parsed = lua_to_json(Value::Table(table.clone())).and_then(|json| {
                serde_json::from_value::<ToolResult>(json).map_err(|e| e.to_string())
            });
            match parsed {
                Ok(new_result) => *result = new_result,
                Err(e) => caller.record(event, format!("invalid ToolResult returned: {e}")),
            }
        }
        other => caller.record(
            event,
            format!(
                "invalid `content` replacement: expected string or content block array, got {}",
                other.type_name()
            ),
        ),
    }
}
