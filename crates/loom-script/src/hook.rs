//! `Hook` adapter dispatching all Lua hook callbacks in registration order.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    AgentInput, ContentBlock, ContextTransform, Hook, HookDecision, HookEvent as CoreHookEvent,
    LoomError, Message, ModelParams, ModelRequest, PromptSection, ToolCallContext, ToolResult,
};
use mlua::{Lua, Value};
use serde_json::{Value as JsonValue, json};

use crate::convert::{field, json_to_lua, lua_to_json};
use crate::decision::{
    Decision, apply_modify_before_model, apply_sections_value, has_key, parse_decision,
    parse_messages_json, unsupported_decision,
};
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

fn core_event_name(event: &CoreHookEvent) -> &'static str {
    match event {
        CoreHookEvent::AgentStart => "agent_start",
        CoreHookEvent::TurnStart { .. } => "turn_start",
        CoreHookEvent::TurnEnd { .. } => "turn_end",
        CoreHookEvent::AgentEnd { .. } => "agent_end",
        CoreHookEvent::ModelCallStart { .. } => "model_call_start",
        CoreHookEvent::ModelCallEnd { .. } => "model_call_end",
        CoreHookEvent::ToolCallStart { .. } => "tool_call_start",
        CoreHookEvent::ToolCallEnd { .. } => "tool_call_end",
        CoreHookEvent::SystemPromptAssembled { .. } => "system_prompt_assembled",
        CoreHookEvent::Custom { .. } => "custom",
    }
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
// Lua event names (`transform_context`, `before_model_call`,
// `after_model_call`) stay stable across the Rust method renames.
// `convert_to_llm` intentionally keeps the trait's no-op default for now.
impl Hook for LuaHook {
    async fn transform_input(&self, input: &mut AgentInput) -> Result<(), LoomError> {
        const EVENT: HookEvent = HookEvent::TransformInput;
        let guard = self.runtime.lua.lock().await;
        let caller = HookCaller {
            runtime: &self.runtime,
            lua: &guard,
            hooks: &self.hooks,
        };
        for reg in caller.hooks_for(EVENT) {
            // Single-text input keeps the legacy string `ev.input` contract so
            // existing scripts work unchanged. Any other input (empty, media,
            // or multiple blocks) is exposed as `ev.content`, a serialized
            // content-block array, so media is never flattened to text.
            let single_text = match input.content.as_slice() {
                [ContentBlock::Text { text }] => Some(text.clone()),
                _ => None,
            };
            let event_json = match &single_text {
                Some(text) => json!({ "type": "transform_input", "input": text }),
                None => match serialize(&input.content) {
                    Ok(content) => json!({ "type": "transform_input", "content": content }),
                    Err(e) => {
                        caller.record(EVENT, format!("failed to serialize input: {e}"));
                        continue;
                    }
                },
            };
            let Some(event) = caller.event(EVENT, &event_json) else {
                continue;
            };
            let Some(result) = caller.call(EVENT, reg, event).await else {
                continue;
            };
            if single_text.is_some() {
                apply_text_input(&caller, EVENT, result, input);
            } else {
                apply_block_input(&caller, EVENT, result, input);
            }
        }
        Ok(())
    }

    async fn transform_context(&self, context: &mut ContextTransform<'_>) -> Result<(), LoomError> {
        const EVENT: HookEvent = HookEvent::TransformContext;
        let guard = self.runtime.lua.lock().await;
        let caller = HookCaller {
            runtime: &self.runtime,
            lua: &guard,
            hooks: &self.hooks,
        };
        for reg in caller.hooks_for(EVENT) {
            let messages_json = match serialize(&*context.messages) {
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
            let Value::Table(table) = result else {
                caller.record(EVENT, invalid_return(EVENT, &result, "table or nil"));
                continue;
            };
            match parse_decision(caller.runtime, EVENT, &table) {
                Some(decision) => match unsupported_decision(caller.runtime, EVENT, decision) {
                    Decision::Continue => {}
                    Decision::Modify => {
                        if has_key(&table, "messages") {
                            let value = field(&table, "messages");
                            match value {
                                Value::Table(_) => {
                                    match lua_to_json(value).and_then(parse_messages_json) {
                                        Ok(new_messages) => *context.messages = new_messages,
                                        Err(e) => caller.record(
                                            EVENT,
                                            format!("invalid `messages` value: {e}"),
                                        ),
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
                    }
                    Decision::Deny(_) | Decision::Ask(_) => unreachable!(),
                },
                None => {
                    let parsed = lua_to_json(Value::Table(table)).and_then(parse_messages_json);
                    match parsed {
                        Ok(new_messages) => *context.messages = new_messages,
                        Err(e) => caller.record(EVENT, format!("invalid messages returned: {e}")),
                    }
                }
            }
        }
        Ok(())
    }

    async fn before_provider_request(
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

            match parse_decision(caller.runtime, EVENT, &table) {
                Some(Decision::Continue) => continue,
                Some(Decision::Deny(reason)) => return Ok(HookDecision::Deny(reason)),
                Some(Decision::Ask(reason)) => return Ok(HookDecision::Ask(reason)),
                Some(Decision::Modify) => {
                    apply_modify_before_model(caller.runtime, EVENT, &table, request);
                    continue;
                }
                None => {}
            }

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

    async fn after_provider_response(&self, message: &mut Message) -> Result<(), LoomError> {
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
            let Value::Table(table) = result else {
                caller.record(EVENT, invalid_return(EVENT, &result, "table or nil"));
                continue;
            };
            match parse_decision(caller.runtime, EVENT, &table) {
                Some(decision) => match unsupported_decision(caller.runtime, EVENT, decision) {
                    Decision::Continue => {}
                    Decision::Modify => {
                        if has_key(&table, "message") {
                            match field(&table, "message") {
                                Value::Table(_) => {
                                    let value = field(&table, "message");
                                    let parsed = lua_to_json(value).and_then(|json| {
                                        serde_json::from_value::<Message>(json)
                                            .map_err(|e| e.to_string())
                                    });
                                    match parsed {
                                        Ok(new_message) => *message = new_message,
                                        Err(e) => caller
                                            .record(EVENT, format!("invalid `message` value: {e}")),
                                    }
                                }
                                other => caller.record(
                                    EVENT,
                                    format!(
                                        "invalid `message` value: expected table, got {}",
                                        other.type_name()
                                    ),
                                ),
                            }
                        }
                    }
                    Decision::Deny(_) | Decision::Ask(_) => unreachable!(),
                },
                None => {
                    let parsed = lua_to_json(Value::Table(table)).and_then(|json| {
                        serde_json::from_value::<Message>(json).map_err(|e| e.to_string())
                    });
                    match parsed {
                        Ok(new_message) => *message = new_message,
                        Err(e) => caller.record(EVENT, format!("invalid message returned: {e}")),
                    }
                }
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

            match parse_decision(caller.runtime, EVENT, &table) {
                Some(Decision::Continue) => continue,
                Some(Decision::Deny(reason)) => return Ok(HookDecision::Deny(reason)),
                Some(Decision::Ask(reason)) => return Ok(HookDecision::Ask(reason)),
                Some(Decision::Modify) => {
                    if has_key(&table, "arguments") {
                        let arguments = field(&table, "arguments");
                        match lua_to_json(arguments) {
                            Ok(json) => call.arguments = json,
                            Err(e) => {
                                caller.record(EVENT, format!("invalid `arguments` value: {e}"))
                            }
                        }
                    }
                    if has_key(&table, "tool_name") {
                        match field(&table, "tool_name") {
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
                    continue;
                }
                None => {}
            }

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
            match parse_decision(caller.runtime, EVENT, &table) {
                Some(decision) => match unsupported_decision(caller.runtime, EVENT, decision) {
                    Decision::Continue => {}
                    Decision::Modify => {
                        if has_key(&table, "result") {
                            match field(&table, "result") {
                                Value::Table(_) => {
                                    let value = field(&table, "result");
                                    let parsed = lua_to_json(value).and_then(|json| {
                                        serde_json::from_value::<ToolResult>(json)
                                            .map_err(|e| e.to_string())
                                    });
                                    match parsed {
                                        Ok(new_result) => *result = new_result,
                                        Err(e) => caller
                                            .record(EVENT, format!("invalid `result` value: {e}")),
                                    }
                                }
                                other => caller.record(
                                    EVENT,
                                    format!(
                                        "invalid `result` value: expected table, got {}",
                                        other.type_name()
                                    ),
                                ),
                            }
                        }
                    }
                    Decision::Deny(_) | Decision::Ask(_) => unreachable!(),
                },
                None => apply_tool_result_replacement(&caller, EVENT, &table, result),
            }
        }
        Ok(())
    }

    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        const EVENT: HookEvent = HookEvent::OnSystemPrompt;
        if !self.hooks.iter().any(|reg| reg.event == EVENT) {
            return Ok(());
        }
        let guard = self.runtime.lua.lock().await;
        let caller = HookCaller {
            runtime: &self.runtime,
            lua: &guard,
            hooks: &self.hooks,
        };
        for reg in caller.hooks_for(EVENT) {
            let sections_json = match serialize(&*sections) {
                Ok(value) => value,
                Err(e) => {
                    caller.record(EVENT, format!("failed to serialize sections: {e}"));
                    continue;
                }
            };
            let event_json = json!({
                "type": "on_system_prompt",
                "sections": sections_json,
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
                caller.record(EVENT, invalid_return(EVENT, &result, "table or nil"));
                continue;
            };
            let decision = field(&table, "decision");
            if !matches!(decision, Value::Nil) {
                match decision {
                    Value::String(s) => match s.to_string_lossy().as_str() {
                        "continue" => {}
                        "modify" => {
                            if has_key(&table, "sections") {
                                apply_sections_value(
                                    caller.runtime,
                                    EVENT,
                                    field(&table, "sections"),
                                    sections,
                                    "`sections` value",
                                );
                            } else {
                                caller.record(
                                    EVENT,
                                    "invalid on_system_prompt return: `decision = \"modify\"` requires `sections`",
                                );
                            }
                        }
                        "deny" => {
                            let message = match field(&table, "reason") {
                                Value::Nil => "prompt assembly cannot be denied".to_string(),
                                Value::String(reason) => format!(
                                    "prompt assembly cannot be denied: {}",
                                    reason.to_string_lossy()
                                ),
                                other => format!(
                                    "prompt assembly cannot be denied (invalid reason type {})",
                                    other.type_name()
                                ),
                            };
                            caller.record(EVENT, message);
                        }
                        "ask" => caller.record(
                            EVENT,
                            "prompt assembly cannot be denied: `ask` decision is not supported",
                        ),
                        other => caller.record(
                            EVENT,
                            format!("unknown decision `{other}` from on_system_prompt hook"),
                        ),
                    },
                    other => caller.record(
                        EVENT,
                        format!(
                            "invalid `decision` value: expected string, got {}",
                            other.type_name()
                        ),
                    ),
                }
            } else if has_key(&table, "sections") {
                apply_sections_value(
                    caller.runtime,
                    EVENT,
                    field(&table, "sections"),
                    sections,
                    "`sections` value",
                );
            } else {
                apply_sections_value(
                    caller.runtime,
                    EVENT,
                    Value::Table(table),
                    sections,
                    "sections returned",
                );
            }
        }
        Ok(())
    }

    async fn on_event(&self, event: &CoreHookEvent) -> Result<(), LoomError> {
        let event_name = core_event_name(event);
        let Some(reg_event) = HookEvent::parse(event_name) else {
            return Ok(());
        };
        if !self.hooks.iter().any(|reg| reg.event == reg_event) {
            return Ok(());
        }
        let event_json = match serde_json::to_value(event) {
            Ok(value) => value,
            Err(e) => {
                self.runtime.record_error(
                    reg_event.error_source(),
                    format!("failed to serialize hook event: {e}"),
                );
                return Ok(());
            }
        };
        let guard = self.runtime.lua.lock().await;
        let caller = HookCaller {
            runtime: &self.runtime,
            lua: &guard,
            hooks: &self.hooks,
        };
        for reg in caller.hooks_for(reg_event) {
            let Some(value) = caller.event(reg_event, &event_json) else {
                continue;
            };
            let _ = caller.call(reg_event, reg, value).await;
        }
        Ok(())
    }
}

/// Applies a `transform_input` return value for single-text input: a string or
/// `{ input = "..." }` replaces the text, `nil`/false/continue passes through.
fn apply_text_input(
    caller: &HookCaller<'_>,
    event: HookEvent,
    result: Value,
    input: &mut AgentInput,
) {
    match result {
        Value::Nil | Value::Boolean(false) => {}
        Value::String(s) => *input = AgentInput::text(s.to_string_lossy()),
        Value::Table(table) => match parse_decision(caller.runtime, event, &table) {
            Some(decision) => match unsupported_decision(caller.runtime, event, decision) {
                Decision::Continue => {}
                Decision::Modify => {
                    if has_key(&table, "input") {
                        match field(&table, "input") {
                            Value::String(s) => *input = AgentInput::text(s.to_string_lossy()),
                            other => caller.record(
                                event,
                                format!(
                                    "invalid `input` value: expected string, got {}",
                                    other.type_name()
                                ),
                            ),
                        }
                    }
                }
                Decision::Deny(_) | Decision::Ask(_) => unreachable!(),
            },
            None => caller.record(
                event,
                invalid_return(event, &Value::Table(table), "string, table, or nil"),
            ),
        },
        other => caller.record(event, invalid_return(event, &other, "string or nil")),
    }
}

/// Applies a `transform_input` return value for multi-block input: a string
/// collapses the input to one text block, a bare array table or
/// `{ decision = "modify", content = {...} }` replaces the content blocks.
fn apply_block_input(
    caller: &HookCaller<'_>,
    event: HookEvent,
    result: Value,
    input: &mut AgentInput,
) {
    match result {
        Value::Nil | Value::Boolean(false) => {}
        Value::String(s) => *input = AgentInput::text(s.to_string_lossy()),
        Value::Table(table) => match parse_decision(caller.runtime, event, &table) {
            Some(decision) => match unsupported_decision(caller.runtime, event, decision) {
                Decision::Continue => {}
                Decision::Modify => {
                    if has_key(&table, "content") {
                        match parse_content_blocks(field(&table, "content")) {
                            Ok(blocks) => *input = AgentInput::new(blocks),
                            Err(e) => {
                                caller.record(event, format!("invalid `content` value: {e}"));
                            }
                        }
                    } else {
                        caller.record(
                            event,
                            "invalid transform_input return: modify table for block input must contain `content`",
                        );
                    }
                }
                Decision::Deny(_) | Decision::Ask(_) => unreachable!(),
            },
            None => match parse_content_blocks(Value::Table(table)) {
                Ok(blocks) => *input = AgentInput::new(blocks),
                Err(e) => caller.record(event, format!("invalid transform_input return: {e}")),
            },
        },
        other => caller.record(event, invalid_return(event, &other, "string or nil")),
    }
}

fn parse_content_blocks(value: Value) -> Result<Vec<ContentBlock>, String> {
    let json = lua_to_json(value)?;
    // An empty Lua table is the only way a script can spell an empty list.
    if let JsonValue::Object(map) = &json
        && map.is_empty()
    {
        return Ok(Vec::new());
    }
    serde_json::from_value(json).map_err(|e| e.to_string())
}

/// Lua's `#` length operator reports zero for hash tables, so emptiness must
/// be checked via key-value pairs; a non-empty map is not an empty content list.
fn lua_table_is_empty(table: &mlua::Table) -> bool {
    let table = table.clone();
    let mut pairs = table.pairs::<Value, Value>();
    pairs.next().is_none()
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
        Value::Table(content_table) if lua_table_is_empty(&content_table) => {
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
                error: is_error.then(|| LoomError::tool("tool returned an error")),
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
