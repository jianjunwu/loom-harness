//! Reliable conversions between Lua values and `serde_json::Value`.
//!
//! mlua's serde bridge treats empty tables ambiguously and attaches metatables to
//! arrays; these helpers keep the extension boundary predictable:
//! - Lua tables whose keys are exactly `1..=n` become JSON arrays.
//! - Every other Lua table (including `{}`) becomes a JSON object.
//! - Unsupported Lua values (functions, userdata, cycles) report a string error.

use mlua::{Lua, Table, Value};
use serde_json::{Map, Number};

const MAX_DEPTH: usize = 64;

/// Converts a Lua value into JSON.
pub(crate) fn lua_to_json(value: Value) -> Result<serde_json::Value, String> {
    lua_to_json_at(value, 0)
}

fn lua_to_json_at(value: Value, depth: usize) -> Result<serde_json::Value, String> {
    if depth > MAX_DEPTH {
        return Err("table nesting is too deep (possibly cyclic)".to_string());
    }
    match value {
        Value::Nil => Ok(serde_json::Value::Null),
        Value::Boolean(b) => Ok(serde_json::Value::Bool(b)),
        Value::Integer(i) => Ok(serde_json::Value::Number(Number::from(i))),
        Value::Number(n) => number_to_json(n),
        Value::String(s) => Ok(serde_json::Value::String(s.to_string_lossy())),
        Value::Table(table) => table_to_json(table, depth + 1),
        other => Err(format!("cannot convert Lua {} to JSON", other.type_name())),
    }
}

fn number_to_json(n: f64) -> Result<serde_json::Value, String> {
    if !n.is_finite() {
        return Err(format!(
            "non-finite number {n} cannot be represented in JSON"
        ));
    }
    if n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 {
        return Ok(serde_json::Value::Number(Number::from(n as i64)));
    }
    Number::from_f64(n)
        .map(serde_json::Value::Number)
        .ok_or_else(|| format!("number {n} cannot be represented in JSON"))
}

fn table_to_json(table: Table, depth: usize) -> Result<serde_json::Value, String> {
    let mut entries: Vec<(Value, Value)> = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|e| format!("failed to iterate table: {e}"))?;
        entries.push((key, value));
    }
    if entries.is_empty() {
        return Ok(serde_json::Value::Object(Map::new()));
    }

    let len = entries.len();
    let mut indexed: Vec<Option<Value>> = vec![None; len];
    let mut is_array = true;
    for (key, value) in &entries {
        let index = match key {
            Value::Integer(i) if *i >= 1 && (*i as usize) <= len => Some(*i as usize),
            Value::Number(n)
                if n.is_finite()
                    && n.fract() == 0.0
                    && *n >= 1.0
                    && (*n as usize) <= len
                    && (*n as usize) as f64 == *n =>
            {
                Some(*n as usize)
            }
            _ => None,
        };
        match index {
            Some(i) if indexed[i - 1].is_none() => indexed[i - 1] = Some(value.clone()),
            _ => {
                is_array = false;
                break;
            }
        }
    }

    if is_array && indexed.iter().all(Option::is_some) {
        let mut arr = Vec::with_capacity(len);
        for value in indexed {
            let Some(value) = value else {
                return Err("table array conversion failed".to_string());
            };
            arr.push(lua_to_json_at(value, depth + 1)?);
        }
        return Ok(serde_json::Value::Array(arr));
    }

    let mut map = Map::new();
    for (key, value) in entries {
        let key = match key {
            Value::String(s) => s.to_string_lossy(),
            Value::Integer(i) => i.to_string(),
            Value::Number(n) => n.to_string(),
            Value::Boolean(b) => b.to_string(),
            other => {
                return Err(format!(
                    "unsupported Lua {} as JSON object key",
                    other.type_name()
                ));
            }
        };
        map.insert(key, lua_to_json_at(value, depth)?);
    }
    Ok(serde_json::Value::Object(map))
}

/// Converts JSON into a plain Lua value (no metatables).
pub(crate) fn json_to_lua(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    match value {
        serde_json::Value::Null => Ok(Value::Nil),
        serde_json::Value::Bool(b) => Ok(Value::Boolean(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(Value::Number(f))
            } else {
                Ok(Value::Nil)
            }
        }
        serde_json::Value::String(s) => Ok(Value::String(lua.create_string(s)?)),
        serde_json::Value::Array(items) => {
            let table = lua.create_table_with_capacity(items.len(), 0)?;
            for (i, item) in items.iter().enumerate() {
                let value = json_to_lua(lua, item)?;
                if !matches!(value, Value::Nil) {
                    table.set(i + 1, value)?;
                }
            }
            Ok(Value::Table(table))
        }
        serde_json::Value::Object(map) => {
            let table = lua.create_table_with_capacity(0, map.len())?;
            for (key, item) in map {
                let value = json_to_lua(lua, item)?;
                if !matches!(value, Value::Nil) {
                    table.set(key.as_str(), value)?;
                }
            }
            Ok(Value::Table(table))
        }
    }
}

/// Renders any Lua value as text for logging, diagnostics, and scalar results.
pub(crate) fn lua_value_to_text(value: &Value) -> String {
    match value {
        Value::Nil => "nil".to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.to_string_lossy(),
        other => other.type_name().to_string(),
    }
}

/// Reads a table field, treating a missing field as `nil`.
pub(crate) fn field(table: &Table, key: &str) -> Value {
    table.get::<Value>(key).unwrap_or(Value::Nil)
}
