//! Per-generation runtime error record and Lua helper tables.
//!
//! All Lua state lives inside the generation actor thread; these helpers are
//! called from within that thread only. The error record is shared with Rust
//! adapters so callbacks can record failures from either side.

use std::path::Path;
use std::sync::Mutex;

use loom_core::{CancellationToken, ToolUpdateSender};
use loom_ext::ExtensionContext;
use mlua::{Function, Lua, Result as LuaResult, Table, Value, Variadic};

use crate::ExtensionError;
use crate::convert::{lua_to_json, lua_value_to_text};
use crate::ui::attach_ui_functions;

pub(crate) const CALLBACKS_KEY: &str = "__loom_callbacks";

/// Runtime errors recorded against one extension generation.
#[derive(Default)]
pub(crate) struct RuntimeErrors {
    errors: Mutex<Vec<ExtensionError>>,
}

impl RuntimeErrors {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record(&self, source: impl Into<String>, message: impl Into<String>) {
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        errors.push(ExtensionError {
            source: source.into(),
            message: message.into(),
        });
    }

    pub(crate) fn take(&self) -> Vec<ExtensionError> {
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *errors)
    }
}

/// Looks up a callback function stored in the hidden callbacks table.
pub(crate) fn callback(lua: &Lua, key: &str) -> LuaResult<Function> {
    let callbacks: Table = lua.named_registry_value(CALLBACKS_KEY)?;
    match callbacks.get::<Value>(key)? {
        Value::Function(func) => Ok(func),
        Value::Nil => Err(mlua::Error::RuntimeError(format!(
            "extension callback `{key}` is not registered"
        ))),
        other => Err(mlua::Error::RuntimeError(format!(
            "extension callback `{key}` is not a function (got {})",
            other.type_name()
        ))),
    }
}

pub(crate) fn log_function(lua: &Lua) -> LuaResult<Function> {
    lua.create_function(|_, args: Variadic<Value>| -> LuaResult<()> {
        let parts: Vec<String> = args.iter().map(lua_value_to_text).collect();
        match parts.as_slice() {
            [] => {}
            [message] => eprintln!("[extension] {message}"),
            many => {
                if let Some((message, levels)) = many.split_last() {
                    eprintln!("[extension] {}: {message}", levels.join(" "));
                }
            }
        }
        Ok(())
    })
}

fn set_path_fields(table: &Table, workspace: &Path, config_dir: Option<&Path>) -> LuaResult<()> {
    table.set("workspace", workspace.to_string_lossy().into_owned())?;
    match config_dir {
        Some(dir) => table.set("config_dir", dir.to_string_lossy().into_owned())?,
        None => table.set("config_dir", Value::Nil)?,
    }
    Ok(())
}

fn base_ctx_table(
    lua: &Lua,
    workspace: &Path,
    config_dir: Option<&Path>,
    append_entry: Option<Function>,
    context: &ExtensionContext,
) -> LuaResult<Table> {
    let ctx = lua.create_table()?;
    set_path_fields(&ctx, workspace, config_dir)?;
    ctx.set("log", log_function(lua)?)?;
    if let Some(append_entry) = append_entry {
        ctx.set("append_entry", append_entry)?;
    }
    attach_ui_functions(lua, &ctx, context)?;
    Ok(ctx)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn tool_ctx_table(
    lua: &Lua,
    call_id: &str,
    tool_name: &str,
    workspace: &Path,
    config_dir: Option<&Path>,
    cancel: CancellationToken,
    updates: Option<ToolUpdateSender>,
    append_entry: Option<Function>,
    context: &ExtensionContext,
) -> LuaResult<Table> {
    let ctx = lua.create_table()?;
    ctx.set("tool_call_id", call_id)?;
    ctx.set("tool_name", tool_name)?;
    set_path_fields(&ctx, workspace, config_dir)?;
    ctx.set(
        "is_cancelled",
        lua.create_function(move |_, ()| Ok(cancel.is_cancelled()))?,
    )?;
    ctx.set(
        "emit_update",
        lua.create_function(move |_, value: Value| -> LuaResult<bool> {
            let Some(updates) = updates.as_ref() else {
                return Ok(false);
            };
            let json = lua_to_json(value)
                .map_err(|e| mlua::Error::RuntimeError(format!("emit_update: {e}")))?;
            Ok(updates.send(json))
        })?,
    )?;
    ctx.set("log", log_function(lua)?)?;
    if let Some(append_entry) = append_entry {
        ctx.set("append_entry", append_entry)?;
    }
    attach_ui_functions(lua, &ctx, context)?;
    Ok(ctx)
}

pub(crate) fn command_ctx_table(
    lua: &Lua,
    workspace: &Path,
    config_dir: Option<&Path>,
    append_entry: Option<Function>,
    context: &ExtensionContext,
) -> LuaResult<Table> {
    base_ctx_table(lua, workspace, config_dir, append_entry, context)
}

pub(crate) fn callback_ctx_table(
    lua: &Lua,
    workspace: &Path,
    config_dir: Option<&Path>,
    append_entry: Option<Function>,
    context: &ExtensionContext,
) -> LuaResult<Table> {
    base_ctx_table(lua, workspace, config_dir, append_entry, context)
}
