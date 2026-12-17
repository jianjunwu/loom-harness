//! Blocking bridge from synchronous Lua callbacks to the async extension UI
//! broker on `loom_ext::ExtensionContext`.
//!
//! The Lua actor owns a current-thread Tokio runtime and `LocalSet`; callbacks
//! run synchronously on that thread inside `LocalSet::block_on`. Calling
//! `block_on` on that same runtime from a callback would deadlock or panic, so
//! each UI call runs the async `ExtensionContext` method on a scoped helper OS
//! thread with its own current-thread runtime and joins it. The actor thread is
//! blocked while the broker call is in flight (expected for interactive UI);
//! broker wait timeouts bound that block, and the Lua instruction timeout hook
//! cannot preempt a callback that is blocked inside a Rust UI call.

use std::future::Future;

use loom_core::{ErrorKind, LoomError};
use loom_ext::{ExtensionContext, ExtensionUiHandle, ExtensionUiResponse, UiDocument};
use mlua::{Lua, Result as LuaResult, Table, Value};

use crate::convert::{json_to_lua, lua_to_json};

fn ui_error(what: &str, message: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{what}: {message}"))
}

/// Lua has one empty table for both `{}` and `[]`; the converter maps it to a
/// JSON object, so normalize empty tables in document list positions to arrays
/// before deserializing into `UiDocument`.
fn normalize_document_json(json: &mut serde_json::Value) {
    fn empty_table_to_array(value: &mut serde_json::Value) {
        if matches!(value, serde_json::Value::Object(map) if map.is_empty()) {
            *value = serde_json::Value::Array(Vec::new());
        }
    }

    fn normalize_node(value: &mut serde_json::Value) {
        let Some(map) = value.as_object_mut() else {
            return;
        };
        match map.get("type").and_then(serde_json::Value::as_str) {
            Some("row") => {
                if let Some(children) = map.get_mut("children") {
                    empty_table_to_array(children);
                    if let Some(items) = children.as_array_mut() {
                        for item in items {
                            normalize_node(item);
                        }
                    }
                }
            }
            Some("select") => {
                if let Some(options) = map.get_mut("options") {
                    empty_table_to_array(options);
                }
            }
            Some("form") => {
                if let Some(fields) = map.get_mut("fields") {
                    empty_table_to_array(fields);
                    if let Some(items) = fields.as_array_mut() {
                        for item in items {
                            normalize_node(item);
                        }
                    }
                }
            }
            Some("list") => {
                if let Some(items) = map.get_mut("items") {
                    empty_table_to_array(items);
                }
            }
            _ => {}
        }
    }

    let Some(map) = json.as_object_mut() else {
        return;
    };
    if let Some(body) = map.get_mut("body") {
        empty_table_to_array(body);
        if let Some(items) = body.as_array_mut() {
            for item in items {
                normalize_node(item);
            }
        }
    }
}

fn parse_document(what: &str, value: Value) -> LuaResult<UiDocument> {
    let mut json = lua_to_json(value)
        .map_err(|error| ui_error(what, format!("invalid UI document: {error}")))?;
    normalize_document_json(&mut json);
    serde_json::from_value(json)
        .map_err(|error| ui_error(what, format!("invalid UI document: {error}")))
}

fn parse_handle(what: &str, value: Value) -> LuaResult<ExtensionUiHandle> {
    let json = lua_to_json(value)
        .map_err(|error| ui_error(what, format!("invalid UI handle: {error}")))?;
    serde_json::from_value(json)
        .map_err(|error| ui_error(what, format!("invalid UI handle: {error}")))
}

fn serialize_handle(lua: &Lua, what: &str, handle: &ExtensionUiHandle) -> LuaResult<Value> {
    let json = serde_json::to_value(handle).map_err(|error| ui_error(what, error))?;
    json_to_lua(lua, &json).map_err(|error| ui_error(what, error))
}

fn serialize_response(lua: &Lua, what: &str, response: &ExtensionUiResponse) -> LuaResult<Value> {
    let json = serde_json::to_value(response).map_err(|error| ui_error(what, error))?;
    json_to_lua(lua, &json).map_err(|error| ui_error(what, error))
}

/// Runs one broker future on a scoped helper thread with its own Tokio
/// runtime, so blocking the actor thread on `join` never re-enters the actor's
/// current-thread runtime.
fn block_on_broker<T, F>(what: &str, future: F) -> LuaResult<T>
where
    T: Send,
    F: Future<Output = Result<T, LoomError>> + Send,
{
    let joined = std::thread::scope(|scope| {
        scope
            .spawn(move || -> Result<T, LoomError> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| {
                        LoomError::new(
                            ErrorKind::Internal,
                            format!("failed to start extension UI bridge runtime: {error}"),
                        )
                    })?;
                runtime.block_on(future)
            })
            .join()
    });
    match joined {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(ui_error(what, error)),
        Err(_) => Err(ui_error(what, "extension UI bridge thread panicked")),
    }
}

/// Adds `show_ui`, `update_ui`, `close_ui`, `wait_ui`, and `request_ui` to a
/// Lua context table. Table shapes follow the `UiDocument` JSON schema; handles
/// and responses round-trip as Lua tables.
pub(crate) fn attach_ui_functions(
    lua: &Lua,
    ctx: &Table,
    context: &ExtensionContext,
) -> LuaResult<()> {
    let show_context = context.clone();
    ctx.set(
        "show_ui",
        lua.create_function(move |lua, document: Value| -> LuaResult<Value> {
            let document = parse_document("show_ui", document)?;
            let context = show_context.clone();
            let handle =
                block_on_broker("show_ui", async move { context.show_ui(document).await })?;
            serialize_handle(lua, "show_ui", &handle)
        })?,
    )?;

    let update_context = context.clone();
    ctx.set(
        "update_ui",
        lua.create_function(
            move |_, (handle, document): (Value, Value)| -> LuaResult<()> {
                let handle = parse_handle("update_ui", handle)?;
                let document = parse_document("update_ui", document)?;
                let context = update_context.clone();
                block_on_broker("update_ui", async move {
                    context.update_ui(&handle, document).await
                })?;
                Ok(())
            },
        )?,
    )?;

    let close_context = context.clone();
    ctx.set(
        "close_ui",
        lua.create_function(
            move |_, (handle, reason): (Value, Option<Value>)| -> LuaResult<()> {
                let handle = parse_handle("close_ui", handle)?;
                let reason = match reason {
                    None | Some(Value::Nil) => None,
                    Some(Value::String(reason)) => Some(reason.to_string_lossy()),
                    Some(other) => {
                        return Err(ui_error(
                            "close_ui",
                            format!("reason must be a string or nil, got {}", other.type_name()),
                        ));
                    }
                };
                let context = close_context.clone();
                block_on_broker("close_ui", async move {
                    context.close_ui(&handle, reason).await
                })?;
                Ok(())
            },
        )?,
    )?;

    let wait_context = context.clone();
    ctx.set(
        "wait_ui",
        lua.create_function(move |lua, handle: Value| -> LuaResult<Value> {
            let handle = parse_handle("wait_ui", handle)?;
            let context = wait_context.clone();
            let response =
                block_on_broker("wait_ui", async move { context.wait_ui(&handle).await })?;
            serialize_response(lua, "wait_ui", &response)
        })?,
    )?;

    let request_context = context.clone();
    ctx.set(
        "request_ui",
        lua.create_function(move |lua, document: Value| -> LuaResult<Value> {
            let document = parse_document("request_ui", document)?;
            let context = request_context.clone();
            let response =
                block_on_broker(
                    "request_ui",
                    async move { context.request_ui(document).await },
                )?;
            serialize_response(lua, "request_ui", &response)
        })?,
    )?;

    Ok(())
}
