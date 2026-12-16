//! Load-time registration metadata and the `loom` global table.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use mlua::{Function, Lua, Result as LuaResult, Table, Value};
use serde_json::json;

use crate::convert::{field, lua_to_json};
use crate::host::EntrySink;
use crate::runtime::CALLBACKS_KEY;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookEvent {
    BeforeModelCall,
    AfterModelCall,
    BeforeToolCall,
    AfterToolCall,
    TransformContext,
    TransformInput,
    OnSystemPrompt,
    AgentStart,
    TurnStart,
    TurnEnd,
    AgentEnd,
    ModelCallStart,
    ModelCallEnd,
    ToolCallStart,
    ToolCallEnd,
    SystemPromptAssembled,
    Custom,
}

impl HookEvent {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "before_model_call" => Some(Self::BeforeModelCall),
            "after_model_call" => Some(Self::AfterModelCall),
            "before_tool_call" => Some(Self::BeforeToolCall),
            "after_tool_call" => Some(Self::AfterToolCall),
            "transform_context" => Some(Self::TransformContext),
            "transform_input" => Some(Self::TransformInput),
            "on_system_prompt" => Some(Self::OnSystemPrompt),
            "agent_start" => Some(Self::AgentStart),
            "turn_start" => Some(Self::TurnStart),
            "turn_end" => Some(Self::TurnEnd),
            "agent_end" => Some(Self::AgentEnd),
            "model_call_start" => Some(Self::ModelCallStart),
            "model_call_end" => Some(Self::ModelCallEnd),
            "tool_call_start" => Some(Self::ToolCallStart),
            "tool_call_end" => Some(Self::ToolCallEnd),
            "system_prompt_assembled" => Some(Self::SystemPromptAssembled),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::BeforeModelCall => "before_model_call",
            Self::AfterModelCall => "after_model_call",
            Self::BeforeToolCall => "before_tool_call",
            Self::AfterToolCall => "after_tool_call",
            Self::TransformContext => "transform_context",
            Self::TransformInput => "transform_input",
            Self::OnSystemPrompt => "on_system_prompt",
            Self::AgentStart => "agent_start",
            Self::TurnStart => "turn_start",
            Self::TurnEnd => "turn_end",
            Self::AgentEnd => "agent_end",
            Self::ModelCallStart => "model_call_start",
            Self::ModelCallEnd => "model_call_end",
            Self::ToolCallStart => "tool_call_start",
            Self::ToolCallEnd => "tool_call_end",
            Self::SystemPromptAssembled => "system_prompt_assembled",
            Self::Custom => "custom",
        }
    }

    pub(crate) fn error_source(self) -> String {
        format!("hook:{}", self.as_str())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ToolRegistration {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) parameters: serde_json::Value,
    pub(crate) callback_key: String,
}

#[derive(Debug, Clone)]
pub(crate) struct HookRegistration {
    pub(crate) event: HookEvent,
    pub(crate) callback_key: String,
}

#[derive(Debug, Clone)]
pub(crate) struct CommandRegistration {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) callback_key: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ProviderRegistration {
    pub(crate) name: String,
    pub(crate) callback_key: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Registrations {
    pub(crate) tools: Vec<ToolRegistration>,
    pub(crate) hooks: Vec<HookRegistration>,
    pub(crate) commands: Vec<CommandRegistration>,
    pub(crate) providers: Vec<ProviderRegistration>,
    pub(crate) next_seq: usize,
}

fn lock_regs(regs: &Arc<Mutex<Registrations>>) -> MutexGuard<'_, Registrations> {
    regs.lock().unwrap_or_else(|e| e.into_inner())
}

fn reg_err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

fn ensure_accepting(accepting: &AtomicBool, what: &str) -> LuaResult<()> {
    if accepting.load(Ordering::SeqCst) {
        Ok(())
    } else {
        Err(reg_err(format!(
            "{what} can only be called while extension scripts are loading"
        )))
    }
}

fn expect_table(value: Value, context: &str) -> LuaResult<Table> {
    match value {
        Value::Table(table) => Ok(table),
        other => Err(reg_err(format!(
            "{context}: expected a table argument, got {}",
            other.type_name()
        ))),
    }
}

fn required_string(table: &Table, key: &str, context: &str) -> LuaResult<String> {
    match field(table, key) {
        Value::String(s) => Ok(s.to_string_lossy()),
        Value::Nil => Err(reg_err(format!(
            "{context}: `{key}` is required and must be a string"
        ))),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn optional_string(table: &Table, key: &str, context: &str) -> LuaResult<String> {
    match field(table, key) {
        Value::Nil => Ok(String::new()),
        Value::String(s) => Ok(s.to_string_lossy()),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn required_function(table: &Table, key: &str, context: &str) -> LuaResult<Function> {
    match field(table, key) {
        Value::Function(func) => Ok(func),
        Value::Nil => Err(reg_err(format!(
            "{context}: `{key}` is required and must be a function"
        ))),
        other => Err(reg_err(format!(
            "{context}: `{key}` must be a function, got {}",
            other.type_name()
        ))),
    }
}

fn callbacks_table(lua: &Lua) -> LuaResult<Table> {
    lua.named_registry_value(CALLBACKS_KEY)
}

fn default_schema() -> serde_json::Value {
    json!({ "type": "object", "properties": {} })
}

/// Installs the `loom` global table and the hidden callback table.
pub(crate) fn setup_lua(
    lua: &Lua,
    registrations: &Arc<Mutex<Registrations>>,
    accepting: &Arc<AtomicBool>,
    entry_sink: Option<Arc<dyn EntrySink>>,
    generation: u64,
    current_generation: &Arc<AtomicU64>,
) -> LuaResult<()> {
    let callbacks = lua.create_table()?;
    lua.set_named_registry_value(CALLBACKS_KEY, callbacks)?;

    let loom = lua.create_table()?;

    let regs = Arc::clone(registrations);
    let accepting_flag = Arc::clone(accepting);
    let register_tool = lua.create_function(move |lua: &Lua, arg: Value| -> LuaResult<()> {
        ensure_accepting(&accepting_flag, "loom.register_tool")?;
        let spec = expect_table(arg, "loom.register_tool")?;
        let name = required_string(&spec, "name", "loom.register_tool")?;
        if name.is_empty() {
            return Err(reg_err("loom.register_tool: `name` must not be empty"));
        }
        let context = format!("loom.register_tool `{name}`");
        let description = optional_string(&spec, "description", &context)?;
        let parameters = match field(&spec, "schema") {
            Value::Nil => default_schema(),
            value @ Value::Table(_) => lua_to_json(value)
                .map_err(|e| reg_err(format!("{context}: invalid `schema`: {e}")))?,
            other => {
                return Err(reg_err(format!(
                    "{context}: `schema` must be a table, got {}",
                    other.type_name()
                )));
            }
        };
        let execute = required_function(&spec, "execute", &context)?;
        let callbacks = callbacks_table(lua)?;
        let mut regs = lock_regs(&regs);
        regs.next_seq += 1;
        let callback_key = format!("tool:{name}:{}", regs.next_seq);
        callbacks.set(callback_key.as_str(), execute)?;
        let registration = ToolRegistration {
            name: name.clone(),
            description,
            parameters,
            callback_key,
        };
        if let Some(existing) = regs.tools.iter_mut().find(|t| t.name == name) {
            *existing = registration;
        } else {
            regs.tools.push(registration);
        }
        Ok(())
    })?;
    loom.set("register_tool", register_tool)?;

    let regs = Arc::clone(registrations);
    let accepting_flag = Arc::clone(accepting);
    let on = lua.create_function(
        move |lua: &Lua, (event_name, callback): (Value, Value)| -> LuaResult<()> {
            ensure_accepting(&accepting_flag, "loom.on")?;
            let event_name = match event_name {
                Value::String(s) => s.to_string_lossy(),
                other => {
                    return Err(reg_err(format!(
                        "loom.on: event name must be a string, got {}",
                        other.type_name()
                    )));
                }
            };
            let Some(event) = HookEvent::parse(&event_name) else {
                return Err(reg_err(format!(
                    "loom.on: unknown hook event `{event_name}` (expected a hook point, life cycle event, or on_system_prompt)"
                )));
            };
            let callback = match callback {
                Value::Function(func) => func,
                other => {
                    return Err(reg_err(format!(
                        "loom.on `{event_name}`: callback must be a function, got {}",
                        other.type_name()
                    )));
                }
            };
            let callbacks = callbacks_table(lua)?;
            let mut regs = lock_regs(&regs);
            regs.next_seq += 1;
            let callback_key = format!("hook:{}:{}", event.as_str(), regs.next_seq);
            callbacks.set(callback_key.as_str(), callback)?;
            regs.hooks.push(HookRegistration {
                event,
                callback_key,
            });
            Ok(())
        },
    )?;
    loom.set("on", on)?;

    let regs = Arc::clone(registrations);
    let accepting_flag = Arc::clone(accepting);
    let register_command = lua.create_function(move |lua: &Lua, arg: Value| -> LuaResult<()> {
        ensure_accepting(&accepting_flag, "loom.register_command")?;
        let spec = expect_table(arg, "loom.register_command")?;
        let name = required_string(&spec, "name", "loom.register_command")?;
        if name.is_empty() {
            return Err(reg_err("loom.register_command: `name` must not be empty"));
        }
        if name.starts_with('/') {
            return Err(reg_err(format!(
                "loom.register_command `{name}`: `name` must not start with '/'"
            )));
        }
        let context = format!("loom.register_command `{name}`");
        let description = optional_string(&spec, "description", &context)?;
        let execute = required_function(&spec, "execute", &context)?;
        let callbacks = callbacks_table(lua)?;
        let mut regs = lock_regs(&regs);
        regs.next_seq += 1;
        let callback_key = format!("command:{name}:{}", regs.next_seq);
        callbacks.set(callback_key.as_str(), execute)?;
        let registration = CommandRegistration {
            name: name.clone(),
            description,
            callback_key,
        };
        if let Some(existing) = regs.commands.iter_mut().find(|c| c.name == name) {
            *existing = registration;
        } else {
            regs.commands.push(registration);
        }
        Ok(())
    })?;
    loom.set("register_command", register_command)?;

    let regs = Arc::clone(registrations);
    let accepting_flag = Arc::clone(accepting);
    let register_provider = lua.create_function(move |lua: &Lua, arg: Value| -> LuaResult<()> {
        ensure_accepting(&accepting_flag, "loom.register_provider")?;
        let spec = expect_table(arg, "loom.register_provider")?;
        let name = required_string(&spec, "name", "loom.register_provider")?;
        if name.is_empty() {
            return Err(reg_err("loom.register_provider: `name` must not be empty"));
        }
        let context = format!("loom.register_provider `{name}`");
        let stream = required_function(&spec, "stream", &context)?;
        let callbacks = callbacks_table(lua)?;
        let mut regs = lock_regs(&regs);
        regs.next_seq += 1;
        let callback_key = format!("provider:{name}:{}", regs.next_seq);
        callbacks.set(callback_key.as_str(), stream)?;
        let registration = ProviderRegistration {
            name: name.clone(),
            callback_key,
        };
        if let Some(existing) = regs.providers.iter_mut().find(|p| p.name == name) {
            *existing = registration;
        } else {
            regs.providers.push(registration);
        }
        Ok(())
    })?;
    loom.set("register_provider", register_provider)?;

    let sink = entry_sink;
    let current_generation = Arc::clone(current_generation);
    let append_entry = lua.create_function(move |_, arg: Value| -> LuaResult<String> {
        let options = expect_table(arg, "loom.append_entry")?;
        let namespace = match field(&options, "namespace") {
            Value::Nil => "extension".to_string(),
            Value::String(s) => {
                let namespace = s.to_string_lossy();
                if namespace.is_empty() {
                    return Err(reg_err("loom.append_entry: `namespace` must not be empty"));
                }
                namespace
            }
            other => {
                return Err(reg_err(format!(
                    "loom.append_entry: `namespace` must be a string, got {}",
                    other.type_name()
                )));
            }
        };
        let data = field(&options, "data");
        if matches!(data, Value::Nil) {
            return Err(reg_err("loom.append_entry: `data` is required"));
        }
        let data = lua_to_json(data)
            .map_err(|e| reg_err(format!("loom.append_entry: invalid `data`: {e}")))?;
        let current = current_generation.load(Ordering::SeqCst);
        if generation != current {
            return Err(reg_err(format!(
                "stale extension generation {generation} (current {current})"
            )));
        }
        let Some(sink) = sink.as_ref() else {
            return Err(reg_err(
                "append_entry is not available (no entry sink configured)",
            ));
        };
        sink.append_entry(&namespace, data)
            .map_err(|e| reg_err(format!("loom.append_entry failed: {e}")))
    })?;
    loom.set("append_entry", append_entry)?;

    lua.globals().set("loom", loom)?;
    Ok(())
}
