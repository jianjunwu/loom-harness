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
const JSON_NULL_METAFIELD: &str = "__loom_json_null";

/// Lua tables cannot hold `nil` values, so JSON `null` crosses the boundary as
/// a marked table that converts back to `null` instead of vanishing from
/// arrays/objects.
fn json_null_sentinel(lua: &Lua) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set(JSON_NULL_METAFIELD, true)?;
    table.set_metatable(Some(meta));
    Ok(table)
}

fn is_json_null_sentinel(table: &Table) -> bool {
    table
        .metatable()
        .and_then(|meta| meta.get::<Option<bool>>(JSON_NULL_METAFIELD).ok().flatten())
        .unwrap_or(false)
}

/// Owned, JSON-safe representation of a Lua callback reply.
///
/// Lua values never leave the actor thread; callbacks convert their return value
/// into `LuaReply` before sending it over the reply channel.
#[derive(Debug, Clone)]
pub(crate) enum LuaReply {
    Nil,
    Bool(bool),
    Number(Number),
    String(String),
    /// A Lua table converted into a JSON object or array.
    Table(serde_json::Value),
}

impl LuaReply {
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::Nil => "nil",
            Self::Bool(_) => "boolean",
            Self::Number(_) => "number",
            Self::String(_) => "string",
            Self::Table(_) => "table",
        }
    }

    /// `nil` and `false` are the pass-through convention for hooks.
    pub(crate) fn is_pass(&self) -> bool {
        matches!(self, Self::Nil | Self::Bool(false))
    }
}

/// Converts a Lua callback return value into an owned [`LuaReply`].
pub(crate) fn reply_from_value(value: Value) -> Result<LuaReply, String> {
    match value {
        Value::Nil => Ok(LuaReply::Nil),
        Value::Boolean(b) => Ok(LuaReply::Bool(b)),
        Value::Integer(i) => Ok(LuaReply::Number(Number::from(i))),
        Value::Number(n) => match number_to_json(n)? {
            serde_json::Value::Number(number) => Ok(LuaReply::Number(number)),
            _ => Err(format!("number {n} cannot be represented as a reply")),
        },
        Value::String(s) => Ok(LuaReply::String(s.to_string_lossy())),
        Value::Table(table) => {
            if is_json_null_sentinel(&table) {
                return Ok(LuaReply::Nil);
            }
            match lua_table_to_json(table)? {
                value @ (serde_json::Value::Array(_) | serde_json::Value::Object(_)) => {
                    Ok(LuaReply::Table(value))
                }
                other => Err(format!(
                    "cannot convert Lua table to a JSON object or array (got {other})"
                )),
            }
        }
        other => Err(format!("cannot convert Lua {} to JSON", other.type_name())),
    }
}

/// Converts a Lua value into JSON.
pub(crate) fn lua_to_json(value: Value) -> Result<serde_json::Value, String> {
    lua_to_json_at(value, 0)
}

fn lua_table_to_json(table: Table) -> Result<serde_json::Value, String> {
    if is_json_null_sentinel(&table) {
        return Ok(serde_json::Value::Null);
    }
    table_to_json(table, 1)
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
        Value::Table(table) => {
            if is_json_null_sentinel(&table) {
                Ok(serde_json::Value::Null)
            } else {
                table_to_json(table, depth + 1)
            }
        }
        other => Err(format!("cannot convert Lua {} to JSON", other.type_name())),
    }
}

fn number_to_json(n: f64) -> Result<serde_json::Value, String> {
    if !n.is_finite() {
        return Err(format!(
            "non-finite number {n} cannot be represented in JSON"
        ));
    }
    // `i64::MAX as f64` rounds up to 2^63, so an inclusive upper bound would
    // accept 2^63 and saturate it to i64::MAX; keep the upper bound exclusive.
    if n.fract() == 0.0 && n >= i64::MIN as f64 && n < 9_223_372_036_854_775_808.0 {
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
            arr.push(lua_to_json_at(value, depth)?);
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
        if map.contains_key(&key) {
            return Err(format!("Lua table keys collide on JSON object key `{key}`"));
        }
        map.insert(key, lua_to_json_at(value, depth)?);
    }
    Ok(serde_json::Value::Object(map))
}

/// Converts JSON into Lua values; JSON `null` becomes a marked sentinel table
/// (Lua tables cannot store `nil`) that host field readers treat as absent.
pub(crate) fn json_to_lua(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    match value {
        serde_json::Value::Null => Ok(Value::Table(json_null_sentinel(lua)?)),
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
                table.set(i + 1, value)?;
            }
            Ok(Value::Table(table))
        }
        serde_json::Value::Object(map) => {
            let table = lua.create_table_with_capacity(0, map.len())?;
            for (key, item) in map {
                let value = json_to_lua(lua, item)?;
                table.set(key.as_str(), value)?;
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

/// Reads a table field, treating a missing field or a JSON-null sentinel as
/// `nil`.
pub(crate) fn field(table: &Table, key: &str) -> Value {
    match table.get::<Value>(key).unwrap_or(Value::Nil) {
        Value::Table(inner) if is_json_null_sentinel(&inner) => Value::Nil,
        value => value,
    }
}

/// Lua-style type name for a JSON value, used in error messages returned to
/// scripts and tests.
pub(crate) fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "nil",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => "table",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_null_fields_read_as_nil_in_host_helpers() {
        let lua = Lua::new();
        let table = lua.create_table().unwrap();
        table
            .set(
                "field",
                json_to_lua(&lua, &serde_json::json!(null)).unwrap(),
            )
            .unwrap();
        assert!(matches!(field(&table, "field"), Value::Nil));
    }

    #[test]
    fn json_null_round_trips_in_arrays_and_objects() {
        let lua = Lua::new();
        for json in [
            serde_json::json!([null, "a", null]),
            serde_json::json!({"a": null, "b": 1, "c": [null, true]}),
            serde_json::json!(null),
        ] {
            let value = json_to_lua(&lua, &json).unwrap();
            let back = lua_to_json(value).unwrap();
            assert_eq!(back, json);
        }
    }

    #[test]
    fn two_to_the_63_is_not_saturated_to_i64_max() {
        let converted = number_to_json(9_223_372_036_854_775_808.0).unwrap();
        assert_eq!(converted.as_i64(), None, "{converted}");
        assert_eq!(converted.as_f64(), Some(9_223_372_036_854_775_808.0));
        let min = number_to_json(i64::MIN as f64).unwrap();
        assert_eq!(min.as_i64(), Some(i64::MIN));
        let exact = number_to_json(9_223_372_036_854_774_784.0).unwrap();
        assert_eq!(exact.as_i64(), Some(9_223_372_036_854_774_784));
    }

    fn nested_arrays(lua: &Lua, depth: usize) -> Value {
        let mut value = Value::Integer(7);
        for _ in 0..depth {
            let table = lua.create_table().unwrap();
            table.set(1, value).unwrap();
            value = Value::Table(table);
        }
        value
    }

    #[test]
    fn nested_arrays_count_one_level_per_table() {
        let lua = Lua::new();
        let converted = lua_to_json(nested_arrays(&lua, 40)).unwrap();
        let mut value = &converted;
        for _ in 0..40 {
            let serde_json::Value::Array(items) = value else {
                panic!("expected nested array, got {value}");
            };
            assert_eq!(items.len(), 1);
            value = &items[0];
        }
        assert_eq!(value, &serde_json::json!(7));
    }

    #[test]
    fn nested_arrays_beyond_max_depth_are_rejected() {
        let lua = Lua::new();
        let error = lua_to_json(nested_arrays(&lua, 80)).unwrap_err();
        assert!(error.contains("too deep"), "{error}");
        assert!(error.contains("cyclic"), "{error}");
    }

    #[test]
    fn colliding_table_keys_are_reported_instead_of_overwritten() {
        let lua = Lua::new();
        let table = lua.create_table().unwrap();
        table.set(1, "integer key").unwrap();
        table.set("1", "string key").unwrap();
        let error = lua_to_json(Value::Table(table)).unwrap_err();
        assert!(error.contains("collide"), "{error}");
    }
}
