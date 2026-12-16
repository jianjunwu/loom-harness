//! Shared Lua runtime state and helpers for calling extension callbacks.

use std::path::Path;
use std::sync::Mutex;

use loom_core::CancellationToken;
use mlua::{Function, Lua, Result as LuaResult, Table, Value, Variadic};

use crate::ExtensionError;
use crate::convert::lua_value_to_text;

pub(crate) const CALLBACKS_KEY: &str = "__loom_callbacks";

pub(crate) struct LuaRuntime {
    /// mlua with the `send` feature is `Send` but not `Sync`; serialize every
    /// access (including across `.await` points in `call_async`) with an async mutex.
    pub(crate) lua: tokio::sync::Mutex<Lua>,
    runtime_errors: Mutex<Vec<ExtensionError>>,
}

impl LuaRuntime {
    pub(crate) fn new(lua: Lua) -> Self {
        Self {
            lua: tokio::sync::Mutex::new(lua),
            runtime_errors: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn record_error(&self, source: impl Into<String>, message: impl Into<String>) {
        let mut errors = self
            .runtime_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        errors.push(ExtensionError {
            source: source.into(),
            message: message.into(),
        });
    }

    pub(crate) fn take_errors(&self) -> Vec<ExtensionError> {
        let mut errors = self
            .runtime_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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

pub(crate) fn tool_ctx_table(
    lua: &Lua,
    call_id: &str,
    tool_name: &str,
    workspace: &Path,
    config_dir: Option<&Path>,
    cancel: CancellationToken,
) -> LuaResult<Table> {
    let ctx = lua.create_table()?;
    ctx.set("tool_call_id", call_id)?;
    ctx.set("tool_name", tool_name)?;
    set_path_fields(&ctx, workspace, config_dir)?;
    ctx.set(
        "is_cancelled",
        lua.create_function(move |_, ()| Ok(cancel.is_cancelled()))?,
    )?;
    ctx.set("log", log_function(lua)?)?;
    Ok(ctx)
}

pub(crate) fn command_ctx_table(
    lua: &Lua,
    workspace: &Path,
    config_dir: Option<&Path>,
) -> LuaResult<Table> {
    let ctx = lua.create_table()?;
    set_path_fields(&ctx, workspace, config_dir)?;
    ctx.set("log", log_function(lua)?)?;
    Ok(ctx)
}
