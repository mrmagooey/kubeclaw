//! Small constructors for the JSON Schema (draft 2020-12, the dialect of OpenAPI 3.1) values the declarations are written in.
//!
//! The rules the helpers enforce: [`obj`] is CLOSED (`additionalProperties: false`) and requires every key it lists, so a response
//! that grows an undeclared key, or drops a key convention 8 says is always present, fails the traffic test; [`obj_opt`] lists optional
//! keys separately; [`open_obj`] is the one open object (a document of the caller's or the tool's own: arguments, results, schemas).

use serde_json::{json, Map, Value};

/// `{"$ref": "#/components/schemas/<name>"}`.
pub fn r(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

pub fn string() -> Value {
    json!({ "type": "string" })
}

/// A string restricted to the given values.
pub fn enum_of(values: &[&str]) -> Value {
    json!({ "type": "string", "enum": values })
}

pub fn constant(value: &str) -> Value {
    json!({ "const": value })
}

pub fn integer() -> Value {
    json!({ "type": "integer" })
}

pub fn int_range(min: i64, max: i64) -> Value {
    json!({ "type": "integer", "minimum": min, "maximum": max })
}

/// Any JSON number.
pub fn number() -> Value {
    json!({ "type": "number" })
}

pub fn boolean() -> Value {
    json!({ "type": "boolean" })
}

/// Any JSON value (a document that is the caller's or the tool's own).
pub fn any() -> Value {
    json!({})
}

pub fn array(items: Value) -> Value {
    json!({ "type": "array", "items": items })
}

/// `schema` or `null`.
pub fn nullable(schema: Value) -> Value {
    json!({ "oneOf": [schema, { "type": "null" }] })
}

/// A string that is a UUID.
pub fn uuid() -> Value {
    json!({ "type": "string", "format": "uuid" })
}

/// A timestamp (convention 9), by reference to the component.
pub fn ts() -> Value {
    r("Timestamp")
}

pub fn ts_or_null() -> Value {
    nullable(ts())
}

/// A closed object whose every listed key is required.
pub fn obj(props: Vec<(&str, Value)>) -> Value {
    obj_opt(props, Vec::new())
}

/// A closed object: `required` keys are always present, `optional` ones may be absent.
pub fn obj_opt(required: Vec<(&str, Value)>, optional: Vec<(&str, Value)>) -> Value {
    let names: Vec<&str> = required.iter().map(|(k, _)| *k).collect();
    let mut props = Map::new();
    for (k, v) in required.into_iter().chain(optional) {
        props.insert(k.to_string(), v);
    }
    json!({ "type": "object", "properties": props, "required": names, "additionalProperties": false })
}

/// An open object: the listed keys are described, others are allowed (documented open values only).
pub fn open_obj(required: Vec<(&str, Value)>) -> Value {
    let mut v = obj_opt(required, Vec::new());
    v["additionalProperties"] = Value::Bool(true);
    v
}

/// An object whose values all match `values` (a map with caller-chosen keys, or `features`).
pub fn map_of(values: Value) -> Value {
    json!({ "type": "object", "additionalProperties": values })
}

/// `base` with `extra` required keys added (both closed: the result is closed over the union).
pub fn extend(base: &Value, extra: Vec<(&str, Value)>) -> Value {
    let mut out = base.clone();
    for (k, v) in extra {
        out["properties"][k] = v;
        if let Some(Value::Array(req)) = out.get_mut("required") {
            req.push(Value::String(k.to_string()));
        }
    }
    out
}

/// `base` without the keys in `drop` (a restricted view: a different projection, never a skipped key).
pub fn without(base: &Value, drop: &[&str]) -> Value {
    let mut out = base.clone();
    for k in drop {
        if let Some(Value::Object(p)) = out.get_mut("properties") {
            p.remove(*k);
        }
        if let Some(Value::Array(req)) = out.get_mut("required") {
            req.retain(|r| r.as_str() != Some(k));
        }
    }
    out
}

/// `{items, next_cursor}` (convention 6), with `extra` required keys beside them (the activity list's `epoch`).
pub fn page(item: Value) -> Value {
    page_with(item, Vec::new())
}

pub fn page_with(item: Value, extra: Vec<(&str, Value)>) -> Value {
    let mut props = vec![("items", array(item)), ("next_cursor", nullable(string()))];
    props.extend(extra);
    obj(props)
}

/// One of the listed variants.
pub fn one_of(variants: Vec<Value>) -> Value {
    json!({ "oneOf": variants })
}

/// A key (or any schema) marked deprecated: `deprecated: true` and the note (`"since 0.x: use ..."`) as its description. Keeps accepting
/// and emitting the old form (docs/API-COMPATIBILITY.md: a removal needs one minor release of deprecation).
pub fn deprecated(schema: Value, note: &str) -> Value {
    let mut out = schema;
    if let Value::Object(m) = &mut out {
        m.insert("deprecated".to_string(), Value::Bool(true));
        m.insert(
            "description".to_string(),
            Value::String(format!("Deprecated {note}")),
        );
    }
    out
}
