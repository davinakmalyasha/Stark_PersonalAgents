//! Tool input repair — a port of upstream
//! `vendor/opencode/packages/core/src/plugin/tool-input-repair.ts`
//! (`opencode.tool.input.repair`).
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/plugin/tool-input-repair.ts): core-branched
//! tools handled in the Stark run loop (`call_subagent`, `delegate`,
//! group tools, `schedule`, `structured_output`, `agent`, …) bypass
//! input repair — only tools-layer dispatch repairs (see
//! `stark-core/src/lib.rs` dispatch cascade).
//! Repairs apply only when the input
//! schema unambiguously supports them: stringified objects/arrays,
//! numeric/boolean strings, nullable fields, optional null and
//! empty-object placeholder drops, closed-object extra-key drops
//! (only when all required keys are present), tuple/dictionary item
//! repair, and `$ref`/`anyOf`/`oneOf` narrowing (max depth 6).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

const MAX_DEPTH: usize = 6;

/// Tool names models carry over from other harnesses, used only when
/// no tool has that name (upstream `aliases`).
pub const TOOL_ALIASES: &[(&str, &str)] = &[("bash", "shell"), ("Bash", "shell")];

enum Node {
    None,
    Ref {
        defs: String,
        name: String,
    },
    Types {
        types: BTreeSet<String>,
        narrowed: Value,
    },
    Union {
        types: BTreeSet<String>,
        candidate: Value,
    },
    Number {
        integer: bool,
    },
    Boolean,
    Object {
        fields: BTreeMap<String, Field>,
        required: Vec<String>,
        closed: bool,
        extra: Option<Value>,
    },
    Array {
        tuple: Option<Vec<Option<Value>>>,
        rest: Option<Value>,
        wrap: Option<Value>,
    },
}

struct Field {
    schema: Option<Value>,
    drops_null: bool,
    drops_empty: bool,
}

/// Entry point mirroring the upstream hook: repair only runs when the
/// tool's input schema is an object schema.
pub fn repair_tool_input(value: &Value, schema: &Value) -> Value {
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return value.clone();
    }
    repair(value, schema, schema, 0)
}

fn js_type(value: &Value) -> &'static str {
    match value {
        Value::Null | Value::Array(_) | Value::Object(_) => "object",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
    }
}

fn decode_json_string(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

fn repair(value: &Value, schema: &Value, root: &Value, depth: usize) -> Value {
    if depth > MAX_DEPTH {
        return value.clone();
    }
    match compile(schema) {
        Node::None => value.clone(),
        Node::Ref { defs, name } => {
            let target = root
                .get(&defs)
                .and_then(Value::as_object)
                .and_then(|definitions| definitions.get(&name));
            match target {
                Some(target) if target.is_object() => repair(value, target, root, depth + 1),
                _ => value.clone(),
            }
        }
        Node::Types { types, narrowed } => {
            if (value.is_null() && types.contains("null")) || types.contains(js_type(value)) {
                value.clone()
            } else {
                repair(value, &narrowed, root, depth + 1)
            }
        }
        Node::Union { types, candidate } => {
            if value.is_null() || types.contains(js_type(value)) {
                value.clone()
            } else {
                repair(value, &candidate, root, depth + 1)
            }
        }
        Node::Number { integer } => {
            let Some(text) = value.as_str() else {
                return value.clone();
            };
            if text.trim().is_empty() {
                return value.clone();
            }
            match parse_js_number(text.trim()) {
                Some(parsed)
                    if parsed.is_finite()
                        && (!integer
                            || (parsed.fract() == 0.0
                                && parsed >= i64::MIN as f64
                                && parsed <= i64::MAX as f64)) =>
                {
                    if integer && parsed.fract() == 0.0 {
                        json!(parsed as i64)
                    } else {
                        serde_json::Number::from_f64(parsed)
                            .map(Value::Number)
                            .unwrap_or_else(|| value.clone())
                    }
                }
                _ => value.clone(),
            }
        }
        Node::Boolean => match value.as_str() {
            Some("true") => Value::Bool(true),
            Some("false") => Value::Bool(false),
            _ => value.clone(),
        },
        Node::Object {
            fields,
            required,
            closed,
            extra,
        } => repair_object(value, &fields, &required, closed, &extra, root, depth),
        Node::Array { tuple, rest, wrap } => repair_array(value, &tuple, &rest, &wrap, root, depth),
    }
}

fn parse_js_number(text: &str) -> Option<f64> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16).ok().map(|v| v as f64);
    }
    text.parse::<f64>().ok()
}

fn repair_object(
    value: &Value,
    fields: &BTreeMap<String, Field>,
    required: &[String],
    closed: bool,
    extra: &Option<Value>,
    root: &Value,
    depth: usize,
) -> Value {
    let decoded = matches!(value, Value::String(_));
    let parsed = match value {
        Value::String(text) => decode_json_string(text).unwrap_or_else(|| value.clone()),
        other => other.clone(),
    };
    let Some(object) = parsed.as_object() else {
        return value.clone();
    };
    let closed = closed && required.iter().all(|key| object.contains_key(key));
    let mut out: Map<String, Value> = object.clone();
    let mut changed = false;
    for (key, current) in object {
        let field = fields.get(key);
        let schema: Option<&Value> = match field {
            Some(field) => field.schema.as_ref(),
            None => {
                if closed {
                    None
                } else {
                    extra.as_ref()
                }
            }
        };
        let drop = match field {
            Some(field) => {
                if current.is_null() {
                    field.drops_null
                } else {
                    field.drops_empty && current.as_object().is_some_and(|inner| inner.is_empty())
                }
            }
            None => closed,
        };
        if drop {
            out.remove(key);
            changed = true;
            continue;
        }
        if let Some(schema) = schema {
            let next = repair(current, schema, root, depth + 1);
            if next != *current {
                out.insert(key.clone(), next);
                changed = true;
            }
        }
    }
    if changed || decoded {
        Value::Object(out)
    } else {
        value.clone()
    }
}

fn repair_array(
    value: &Value,
    tuple: &Option<Vec<Option<Value>>>,
    rest: &Option<Value>,
    wrap: &Option<Value>,
    root: &Value,
    depth: usize,
) -> Value {
    let decoded = matches!(value, Value::String(_));
    let parsed = match value {
        Value::String(text) => decode_json_string(text).unwrap_or_else(|| value.clone()),
        other => other.clone(),
    };
    if let Some(items) = parsed.as_array() {
        let mut out = items.clone();
        let mut changed = false;
        for (index, item) in items.iter().enumerate() {
            let member: Option<&Value> = match tuple {
                Some(tuple) if index < tuple.len() => tuple[index].as_ref(),
                _ => rest.as_ref(),
            };
            if let Some(member) = member {
                let next = repair(item, member, root, depth + 1);
                if next != *item {
                    out[index] = next;
                    changed = true;
                }
            }
        }
        return if changed || decoded {
            Value::Array(out)
        } else {
            value.clone()
        };
    }
    let Some(wrap) = wrap else {
        return value.clone();
    };
    let repaired = repair(value, wrap, root, depth + 1);
    let wrap_type = wrap.get("type").and_then(Value::as_str).unwrap_or("");
    let compatible = match wrap_type {
        "object" => repaired.is_object(),
        "array" => repaired.is_array(),
        "integer" => repaired.as_i64().is_some() || repaired.as_u64().is_some(),
        "number" => repaired.is_number(),
        "string" => repaired.is_string(),
        "boolean" => repaired.is_boolean(),
        _ => false,
    };
    if compatible {
        Value::Array(vec![repaired])
    } else {
        value.clone()
    }
}

fn compile(schema: &Value) -> Node {
    let Some(object) = schema.as_object() else {
        return Node::None;
    };
    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        let defs = if reference.starts_with("#/$defs/") && !reference[8..].contains('/') {
            Some("$defs")
        } else if reference.starts_with("#/definitions/") && !reference[14..].contains('/') {
            Some("definitions")
        } else {
            None
        };
        let Some(defs) = defs else {
            return Node::None;
        };
        let name = reference
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .replace("~1", "/")
            .replace("~0", "~");
        return Node::Ref {
            defs: defs.to_string(),
            name,
        };
    }
    match object.get("type") {
        Some(Value::Array(types)) => {
            let all: Vec<String> = types
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            let non_null: Vec<&String> = all.iter().filter(|t| t.as_str() != "null").collect();
            if non_null.len() == 1 {
                let mut narrowed = object.clone();
                narrowed.insert("type".to_string(), json!(non_null[0]));
                return Node::Types {
                    types: all.into_iter().collect(),
                    narrowed: Value::Object(narrowed),
                };
            }
            Node::None
        }
        Some(Value::String(kind)) => match kind.as_str() {
            "number" => Node::Number { integer: false },
            "integer" => Node::Number { integer: true },
            "boolean" => Node::Boolean,
            "object" => compile_object(object),
            "array" => compile_array(object),
            _ => Node::None,
        },
        _ => {
            let any_of = object.get("anyOf").and_then(Value::as_array);
            let one_of = object.get("oneOf").and_then(Value::as_array);
            if any_of.is_some() && one_of.is_some() {
                return Node::None;
            }
            let Some(branches) = any_of.or(one_of) else {
                return Node::None;
            };
            if !branches.iter().all(Value::is_object) {
                return Node::None;
            }
            let candidates: Vec<&Value> = branches
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) != Some("null"))
                .collect();
            if candidates.len() == 1 {
                let types: BTreeSet<String> = branches
                    .iter()
                    .filter_map(|b| b.get("type").and_then(Value::as_str).map(str::to_string))
                    .collect();
                Node::Union {
                    types,
                    candidate: candidates[0].clone(),
                }
            } else {
                Node::None
            }
        }
    }
}

fn compile_object(schema: &Map<String, Value>) -> Node {
    let required: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let patterned = schema
        .get("patternProperties")
        .is_some_and(Value::is_object);
    let composed = schema.contains_key("allOf")
        || schema.contains_key("anyOf")
        || schema.contains_key("oneOf");
    let mut fields: BTreeMap<String, Field> = BTreeMap::new();
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (key, property) in properties {
            if !property.is_object() {
                fields.insert(
                    key.clone(),
                    Field {
                        schema: None,
                        drops_null: false,
                        drops_empty: false,
                    },
                );
                continue;
            }
            let bare_single = matches!(
                property.get("type"),
                Some(Value::String(kind)) if kind != "null"
            ) && [
                "anyOf", "oneOf", "allOf", "enum", "const", "$ref", "nullable",
            ]
            .iter()
            .all(|keyword| {
                !property
                    .as_object()
                    .is_some_and(|o| o.contains_key(*keyword))
            });
            let drops_null = bare_single && !required.contains(key) && !composed;
            let property_type = property.get("type").and_then(Value::as_str).unwrap_or("");
            fields.insert(
                key.clone(),
                Field {
                    schema: Some(property.clone()),
                    drops_null,
                    drops_empty: drops_null && property_type != "object",
                },
            );
        }
    }
    let closed = schema.get("additionalProperties").and_then(Value::as_bool) == Some(false)
        && !patterned
        && !composed;
    let extra = if patterned {
        None
    } else {
        schema
            .get("additionalProperties")
            .filter(|value| value.is_object())
            .cloned()
    };
    Node::Object {
        fields,
        required,
        closed,
        extra,
    }
}

fn compile_array(schema: &Map<String, Value>) -> Node {
    let prefix_items = schema.get("prefixItems").and_then(Value::as_array);
    let items_array = schema.get("items").and_then(Value::as_array).cloned();
    let tuple_raw: Option<Vec<Value>> = match (&prefix_items, &items_array) {
        (Some(prefix), _) => Some((*prefix).clone()),
        (None, Some(items)) => Some(items.clone()),
        _ => None,
    };
    let rest: Option<Value> = if tuple_raw.is_some() {
        if prefix_items.is_some() {
            schema.get("items").filter(|v| v.is_object()).cloned()
        } else {
            schema
                .get("additionalItems")
                .filter(|v| v.is_object())
                .cloned()
        }
    } else {
        schema.get("items").filter(|v| v.is_object()).cloned()
    };
    let has_tuple = tuple_raw.is_some();
    let tuple = tuple_raw.map(|members| {
        members
            .iter()
            .map(|member| {
                if member.is_object() {
                    Some(member.clone())
                } else {
                    rest.clone()
                }
            })
            .collect::<Vec<_>>()
    });
    let wrap = if !has_tuple {
        schema.get("items").filter(|v| v.is_object()).cloned()
    } else {
        None
    };
    Node::Array { tuple, rest, wrap }
}

/// Models pass `cwd` for shell's `workdir`; rename unless `workdir`
/// was also passed (upstream `renameCwd`).
pub fn rename_shell_cwd(input: &Value) -> Value {
    let Some(object) = input.as_object() else {
        return input.clone();
    };
    if !object.contains_key("cwd") || object.contains_key("workdir") {
        return input.clone();
    }
    let mut out = object.clone();
    if let Some(cwd) = out.remove("cwd") {
        out.insert("workdir".to_string(), cwd);
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn repair(input: Value, schema: Value) -> Value {
        repair_tool_input(&input, &schema)
    }

    #[test]
    fn upstream_examples_repair() {
        // Stringified root object with numeric string.
        assert_eq!(
            repair(
                json!("{\"limit\":\"20\"}"),
                json!({"type": "object", "properties": {"limit": {"type": "integer"}}})
            ),
            json!({"limit": 20})
        );
        // Closed object drops extras when required present.
        assert_eq!(
            repair(
                json!({"limit": "20", "extra": true}),
                json!({"type": "object", "required": ["limit"], "additionalProperties": false,
                       "properties": {"limit": {"type": "integer"}}})
            ),
            json!({"limit": 20})
        );
        // Closed object keeps extras when required missing.
        assert_eq!(
            repair(
                json!({"extra": true}),
                json!({"type": "object", "required": ["limit"], "additionalProperties": false,
                       "properties": {"limit": {"type": "integer"}}})
            ),
            json!({"extra": true})
        );
        // Optional null and empty-object placeholders drop.
        assert_eq!(
            repair(
                json!({"limit": null, "filter": {}}),
                json!({"type": "object", "properties": {
                    "limit": {"type": "integer"}, "filter": {"type": "string"}}})
            ),
            json!({})
        );
        // Booleans from strings.
        assert_eq!(
            repair(
                json!({"enabled": "false"}),
                json!({"type": "object", "properties": {"enabled": {"type": "boolean"}}})
            ),
            json!({"enabled": false})
        );
        // Nullable type array.
        assert_eq!(
            repair(
                json!({"count": "2"}),
                json!({"type": "object", "properties": {"count": {"type": ["integer", "null"]}}})
            ),
            json!({"count": 2})
        );
        // Stringified array + scalar wrap.
        assert_eq!(
            repair(
                json!({"tags": "[\"a\"]", "count": "2"}),
                json!({"type": "object", "properties": {
                    "tags": {"type": "array", "items": {"type": "string"}},
                    "count": {"type": "array", "items": {"type": "integer"}}}})
            ),
            json!({"tags": ["a"], "count": [2]})
        );
        // Tuple.
        assert_eq!(
            repair(
                json!({"pair": ["2", "false"]}),
                json!({"type": "object", "properties": {"pair": {
                    "type": "array", "prefixItems": [{"type": "integer"}, {"type": "boolean"}]}}})
            ),
            json!({"pair": [2, false]})
        );
        // Dictionary additionalProperties schema.
        assert_eq!(
            repair(
                json!({"counts": {"first": "2"}}),
                json!({"type": "object", "properties": {"counts": {
                    "type": "object", "additionalProperties": {"type": "integer"}}}})
            ),
            json!({"counts": {"first": 2}})
        );
        // Nested + $ref.
        assert_eq!(
            repair(
                json!({"items": [{"count": "2"}]}),
                json!({"type": "object",
                       "properties": {"items": {"type": "array", "items": {"$ref": "#/$defs/Item"}}},
                       "$defs": {"Item": {"type": "object", "properties": {"count": {"type": "integer"}}}}})
            ),
            json!({"items": [{"count": 2}]})
        );
        // anyOf single non-null candidate.
        assert_eq!(
            repair(
                json!({"count": "3"}),
                json!({"type": "object", "properties": {"count": {
                    "anyOf": [{"type": "integer"}, {"type": "null"}]}}})
            ),
            json!({"count": 3})
        );
        // Required null is kept (provably not droppable).
        assert_eq!(
            repair(
                json!({"limit": null}),
                json!({"type": "object", "required": ["limit"],
                       "properties": {"limit": {"type": "integer"}}})
            ),
            json!({"limit": null})
        );
        // Non-object root schema: untouched.
        assert_eq!(repair(json!("20"), json!({"type": "integer"})), json!("20"));
    }

    #[tokio::test]
    async fn dispatch_alias_note_and_cwd_rename() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("subcwd");
        std::fs::create_dir_all(&sub).unwrap();
        let ctx = crate::ToolContext::new(
            dir.path(),
            "repair-test",
            std::sync::Arc::new(crate::QuestionBroker::new()),
        )
        .with_scope("developer");
        let outcome = crate::dispatch(
            "bash",
            &json!({"command": "pwd", "cwd": sub.to_string_lossy()}),
            &ctx,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome
                .content
                .starts_with("<tool-repair>\nThere is no \"bash\" tool"),
            "{}",
            outcome.content
        );
        assert!(
            outcome.content.contains("subcwd"),
            "cwd renamed to workdir: {}",
            outcome.content
        );
    }

    #[test]
    fn cwd_renames_to_workdir() {
        assert_eq!(
            rename_shell_cwd(&json!({"cwd": "/x", "command": "ls"})),
            json!({"command": "ls", "workdir": "/x"})
        );
        assert_eq!(
            rename_shell_cwd(&json!({"cwd": "/x", "workdir": "/y"})),
            json!({"cwd": "/x", "workdir": "/y"})
        );
    }
}
