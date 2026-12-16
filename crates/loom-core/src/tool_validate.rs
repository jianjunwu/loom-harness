//! Preflight tool-argument validation shared by the agent loop.
//!
//! Models occasionally emit numeric or boolean arguments as strings even when
//! the tool schema declares a non-string primitive. A small schema-guided
//! coercion pass runs first, restricted to cases where the schema does not
//! allow a string, so legitimate string arguments are never reinterpreted.
//! Validation then runs against the tool's declared JSON Schema. Invalid
//! arguments become structured tool errors instead of reaching a tool body.

use std::panic::AssertUnwindSafe;

use serde_json::{Map, Number, Value};

use crate::error::{ErrorKind, LoomError};

const MAX_COERCION_DEPTH: usize = 32;

/// Coerce primitive string arguments toward the schema's declared types and
/// recurse through `properties`, `items`, `prefixItems`, and object-shaped
/// `additionalProperties` (plus local `$ref` and `allOf` schemas).
///
/// A string is only converted when the target schema type set does not include
/// `string`. `integer` accepts base-10 integers, `number` accepts any finite
/// JSON number, and `boolean` accepts case-insensitive `true`/`false`.
/// Malformed or unresolved schemas leave the value untouched so validation can
/// report the problem.
pub fn coerce_tool_arguments(schema: &Value, arguments: Value) -> Value {
    coerce_value(schema, arguments, schema, MAX_COERCION_DEPTH)
}

/// Coerce and validate `arguments` against a tool schema.
///
/// Returns the coerced arguments on success. Schema compilation errors and
/// validation failures become `InvalidRequest` errors with the tool name in
/// the message; malformed schemas never panic.
pub fn validate_tool_arguments(
    tool_name: &str,
    schema: &Value,
    arguments: Value,
) -> Result<Value, LoomError> {
    let arguments = coerce_tool_arguments(schema, arguments);
    validate_coerced(tool_name, schema, &arguments)?;
    Ok(arguments)
}

fn invalid_arguments(tool_name: &str, detail: impl AsRef<str>) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!(
            "invalid arguments for tool `{tool_name}`: {}",
            detail.as_ref()
        ),
    )
}

fn validate_coerced(tool_name: &str, schema: &Value, arguments: &Value) -> Result<(), LoomError> {
    if let Some(reference) = external_ref(schema) {
        return Err(invalid_arguments(
            tool_name,
            format!("invalid tool schema: external $ref `{reference}` is not supported"),
        ));
    }
    let compiled = std::panic::catch_unwind(AssertUnwindSafe(|| jsonschema::validator_for(schema)));
    let validator = match compiled {
        Ok(Ok(validator)) => validator,
        Ok(Err(error)) => {
            return Err(invalid_arguments(
                tool_name,
                format!("invalid tool schema: {error}"),
            ));
        }
        Err(_) => {
            return Err(invalid_arguments(
                tool_name,
                "invalid tool schema: validator panicked",
            ));
        }
    };
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| validator.validate(arguments)));
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(invalid_arguments(tool_name, error.to_string())),
        Err(_) => Err(invalid_arguments(tool_name, "validation panicked")),
    }
}

fn coerce_value(schema: &Value, value: Value, root: &Value, depth: usize) -> Value {
    if depth == 0 {
        return value;
    }
    let Some(object) = schema.as_object() else {
        return value;
    };
    let mut value = value;
    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        let Some(target) = resolve_local_ref(root, reference) else {
            return value;
        };
        // Sibling keywords next to `$ref` are also part of the schema, so
        // apply the referenced schema and then continue with the siblings.
        value = coerce_value(target, value, root, depth - 1);
    }
    if let Some(all_of) = object.get("allOf").and_then(Value::as_array) {
        for sub_schema in all_of {
            value = coerce_value(sub_schema, value, root, depth - 1);
        }
    }
    let types = declared_types(object.get("type"));
    if let Value::String(text) = &value
        && !types.is_empty()
        && let Some(coerced) = coerce_string(text, &types)
    {
        value = coerced;
    }
    match &value {
        Value::Object(map) => coerce_object(object, map, root, depth),
        Value::Array(items) => coerce_array(object, items, root, depth),
        _ => value,
    }
}

fn declared_types(schema_type: Option<&Value>) -> Vec<&str> {
    match schema_type {
        Some(Value::String(kind)) => vec![kind.as_str()],
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn coerce_string(text: &str, types: &[&str]) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if types.contains(&"string") {
        return None;
    }
    if types.contains(&"integer") {
        if let Ok(integer) = trimmed.parse::<i64>() {
            return Some(Value::Number(Number::from(integer)));
        }
        if let Ok(integer) = trimmed.parse::<u64>() {
            return Some(Value::Number(Number::from(integer)));
        }
    }
    if types.contains(&"number") {
        let parsed = serde_json::from_str::<Value>(trimmed).ok()?;
        if parsed.is_number() {
            return Some(parsed);
        }
    }
    if types.contains(&"boolean") {
        if trimmed.eq_ignore_ascii_case("true") {
            return Some(Value::Bool(true));
        }
        if trimmed.eq_ignore_ascii_case("false") {
            return Some(Value::Bool(false));
        }
    }
    None
}

fn coerce_object(
    schema: &Map<String, Value>,
    value: &Map<String, Value>,
    root: &Value,
    depth: usize,
) -> Value {
    let properties = schema.get("properties").and_then(Value::as_object);
    let additional = schema
        .get("additionalProperties")
        .filter(|schema| schema.is_object());
    let mut out = Map::with_capacity(value.len());
    for (key, item) in value {
        let coerced = match properties.and_then(|properties| properties.get(key)) {
            Some(property_schema) => coerce_value(property_schema, item.clone(), root, depth - 1),
            None => match additional {
                Some(additional_schema) => {
                    coerce_value(additional_schema, item.clone(), root, depth - 1)
                }
                None => item.clone(),
            },
        };
        out.insert(key.clone(), coerced);
    }
    Value::Object(out)
}

fn coerce_array(schema: &Map<String, Value>, items: &[Value], root: &Value, depth: usize) -> Value {
    let prefix_items = schema.get("prefixItems").and_then(Value::as_array);
    let item_schema = schema.get("items");
    let coerced = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let schema_for_item =
                prefix_items
                    .and_then(|prefix| prefix.get(index))
                    .or(match item_schema {
                        Some(Value::Array(schemas)) => schemas.get(index),
                        Some(schema) if schema.is_object() => Some(schema),
                        _ => None,
                    });
            match schema_for_item {
                Some(schema_for_item) => {
                    coerce_value(schema_for_item, item.clone(), root, depth - 1)
                }
                None => item.clone(),
            }
        })
        .collect();
    Value::Array(coerced)
}

fn resolve_local_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    if reference == "#" {
        return Some(root);
    }
    let pointer = reference.strip_prefix("#")?;
    root.pointer(pointer)
}

/// Core is I/O-free, so external schema references are rejected before the
/// validator can attempt any resolution. Only local `#...` references are
/// allowed.
fn external_ref(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) => {
            for key in ["$ref", "$dynamicRef"] {
                if let Some(reference) = map.get(key).and_then(Value::as_str)
                    && !reference.starts_with('#')
                {
                    return Some(reference);
                }
            }
            for (key, child) in map {
                match key.as_str() {
                    // These keywords hold literal instance data, not schemas;
                    // a `$ref`-shaped object inside them is not a reference.
                    "default" | "const" | "enum" | "examples" => continue,
                    "properties" | "$defs" | "definitions" | "patternProperties"
                    | "dependentSchemas" | "dependencies" => {
                        if let Some(found) = external_ref_schema_map(child) {
                            return Some(found);
                        }
                    }
                    _ => {
                        if let Some(found) = external_ref(child) {
                            return Some(found);
                        }
                    }
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(external_ref),
        _ => None,
    }
}

fn external_ref_schema_map(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) => map.values().find_map(external_ref),
        _ => external_ref(value),
    }
}
