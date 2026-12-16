//! `Tool` adapter for Lua-registered tools.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{Tool, ToolContext, ToolResult};
use mlua::{Lua, Value};
use serde_json::Value as JsonValue;

use crate::convert::{field, json_to_lua, lua_to_json, lua_value_to_text};
use crate::runtime::{LuaRuntime, callback, tool_ctx_table};

pub(crate) struct LuaTool {
    pub(crate) runtime: Arc<LuaRuntime>,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) parameters: JsonValue,
    pub(crate) callback_key: String,
    pub(crate) workspace: PathBuf,
    pub(crate) config_dir: Option<PathBuf>,
}

impl LuaTool {
    fn failure(&self, message: &str, detail: impl Into<String>) -> ToolResult {
        let detail = detail.into();
        self.runtime
            .record_error(format!("tool:{}", self.name), detail.clone());
        ToolResult::error(format!(
            "extension tool `{}` {message}: {detail}",
            self.name
        ))
    }

    async fn execute_inner(&self, lua: &Lua, args: JsonValue, ctx: ToolContext) -> ToolResult {
        let args_lua = match json_to_lua(lua, &args) {
            Ok(value) => value,
            Err(e) => return self.failure("failed to convert arguments", e.to_string()),
        };
        let ctx_table = match tool_ctx_table(
            lua,
            &ctx.call_id,
            &ctx.tool_name,
            &self.workspace,
            self.config_dir.as_deref(),
            ctx.cancel.clone(),
        ) {
            Ok(table) => table,
            Err(e) => return self.failure("failed to build context", e.to_string()),
        };
        let func = match callback(lua, &self.callback_key) {
            Ok(func) => func,
            Err(e) => return self.failure("failed to locate callback", e.to_string()),
        };
        let raw = match func.call_async::<Value>((args_lua, ctx_table)).await {
            Ok(value) => value,
            Err(e) => return self.failure("failed", e.to_string()),
        };
        match convert_tool_result(raw) {
            Ok(result) => result,
            Err(message) => self.failure("returned an invalid result", message),
        }
    }
}

#[async_trait]
impl Tool for LuaTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> JsonValue {
        self.parameters.clone()
    }

    async fn execute(&self, args: JsonValue, ctx: ToolContext) -> ToolResult {
        let guard = self.runtime.lua.lock().await;
        self.execute_inner(&guard, args, ctx).await
    }
}

fn content_to_text(content: Value) -> Result<String, String> {
    match content {
        Value::Integer(i) => Ok(i.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Boolean(b) => Ok(b.to_string()),
        other => {
            let json = lua_to_json(other)?;
            serde_json::to_string(&json).map_err(|e| e.to_string())
        }
    }
}

pub(crate) fn convert_tool_result(value: Value) -> Result<ToolResult, String> {
    match value {
        Value::Nil => Ok(ToolResult::text("")),
        Value::String(s) => Ok(ToolResult::text(s.to_string_lossy())),
        Value::Table(table) => {
            match field(&table, "error") {
                Value::Nil => {}
                Value::String(s) => return Ok(ToolResult::error(s.to_string_lossy())),
                other => {
                    return Err(format!(
                        "`error` must be a string, got {}",
                        lua_value_to_text(&other)
                    ));
                }
            }
            let content = field(&table, "content");
            if matches!(content, Value::Nil) {
                let json = lua_to_json(Value::Table(table))?;
                let text = serde_json::to_string(&json).map_err(|e| e.to_string())?;
                return Ok(ToolResult::text(text));
            }
            let text = match content {
                Value::String(s) => s.to_string_lossy(),
                other => content_to_text(other)?,
            };
            let is_error = match field(&table, "is_error") {
                Value::Nil => false,
                Value::Boolean(b) => b,
                other => {
                    return Err(format!(
                        "`is_error` must be a boolean, got {}",
                        other.type_name()
                    ));
                }
            };
            if is_error {
                Ok(ToolResult::error(text))
            } else {
                Ok(ToolResult::text(text))
            }
        }
        other => {
            let json = lua_to_json(other)?;
            let text = serde_json::to_string(&json).map_err(|e| e.to_string())?;
            Ok(ToolResult::text(text))
        }
    }
}
