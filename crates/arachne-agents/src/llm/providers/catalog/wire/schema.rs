//! Tool schemas, adjusted for models that accept only part of JSON Schema.

use serde_json::{json, Map, Value};

use super::super::connect::Protocol;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Rules {
    Plain,
    Gemini,
    Moonshot,
}

/// Keywords whose value is a set of named schemas, and ones whose value is
/// plain data that must not be touched.
const MAPS: [&str; 5] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];
const DATA: [&str; 5] = ["const", "default", "enum", "examples", "dependentRequired"];

impl Rules {
    pub fn of(protocol: Protocol, model: &str) -> Self {
        let model = model.to_lowercase();
        if protocol == Protocol::Gemini || model.contains("gemini") {
            Self::Gemini
        } else if model.contains("kimi") {
            Self::Moonshot
        } else {
            Self::Plain
        }
    }

    pub fn clean(self, schema: &Value) -> Value {
        let mut root = schema.as_object().cloned().unwrap_or_default();
        root.entry("type").or_insert_with(|| json!("object"));
        if root["type"] == "object" {
            root.entry("properties").or_insert_with(|| json!({}));
        }
        match self {
            Self::Plain => Value::Object(root),
            _ => self.node(&Value::Object(root)),
        }
    }

    fn node(self, schema: &Value) -> Value {
        let Some(fields) = schema.as_object() else {
            return match schema {
                Value::Array(items) => items.iter().map(|item| self.node(item)).collect(),
                other => other.clone(),
            };
        };
        let mut clean = Map::new();
        for (key, value) in fields {
            if DATA.contains(&key.as_str()) {
                clean.insert(key.clone(), value.clone());
            } else if let (true, Some(named)) = (MAPS.contains(&key.as_str()), value.as_object()) {
                let named: Map<String, Value> = named
                    .iter()
                    .map(|(name, schema)| (name.clone(), self.node(schema)))
                    .collect();
                clean.insert(key.clone(), Value::Object(named));
            } else {
                clean.insert(key.clone(), self.node(value));
            }
        }
        match self {
            Self::Plain => {}
            Self::Gemini => gemini(&mut clean),
            Self::Moonshot => moonshot(&mut clean),
        }
        Value::Object(clean)
    }
}

fn gemini(schema: &mut Map<String, Value>) {
    // `required` may only name declared properties.
    if let Some(properties) = schema.get("properties").and_then(Value::as_object).cloned() {
        if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
            required.retain(|name| name.as_str().is_some_and(|name| properties.contains_key(name)));
        }
    }
    // An older draft wrote exclusive limits as a flag next to the limit.
    for (flag, limit) in [
        ("exclusiveMinimum", "minimum"),
        ("exclusiveMaximum", "maximum"),
    ] {
        match schema.get(flag).and_then(Value::as_bool) {
            Some(true) => {
                schema.remove(flag);
                if let Some(value) = schema.remove(limit) {
                    schema.insert(flag.to_string(), value);
                }
            }
            Some(false) => {
                schema.remove(flag);
            }
            None => {}
        }
    }
    if schema.get("items").is_some_and(Value::is_array) {
        if let Some(items) = schema.remove("items") {
            schema.insert("prefixItems".to_string(), items);
        }
        if let Some(rest) = schema.remove("additionalItems") {
            schema.insert("items".to_string(), rest);
        }
    }
}

fn moonshot(schema: &mut Map<String, Value>) {
    if let Some(reference) = schema.get("$ref").cloned() {
        schema.clear();
        schema.insert("$ref".to_string(), reference);
        return;
    }
    // An `enum` needs a `type` beside it.
    if let (None, Some(values)) = (schema.get("type"), schema.get("enum")) {
        let mut kinds: Vec<&str> = Vec::new();
        for value in values.as_array().into_iter().flatten() {
            let kind = match value {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        if let [kind] = kinds[..] {
            schema.insert("type".to_string(), json!(kind));
        }
    }
    // Lists have one kind of item.
    let tuple = schema
        .remove("prefixItems")
        .or_else(|| schema.get("items").filter(|items| items.is_array()).cloned());
    if let Some(Value::Array(mut items)) = tuple {
        if let Some(rest) = schema.remove("items").filter(Value::is_object) {
            items.push(rest);
        }
        let item = match items.len() {
            0 => json!({}),
            1 => items.remove(0),
            _ => json!({ "anyOf": items }),
        };
        schema.insert("items".to_string(), item);
    }
}
