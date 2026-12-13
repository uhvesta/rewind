//! Server-side enforcement of the published `inputSchema` of every tool.
//!
//! The validator covers exactly the JSON Schema subset this server publishes:
//! `type` (string, integer, boolean, array), `enum`, `minimum`, `maximum`,
//! `minItems`, `items`, `oneOf` (string or array of strings), `required` and
//! `additionalProperties: false`. A unit test walks every published schema and
//! fails if a keyword outside this subset appears, so the two cannot drift.
//!
//! Accepted spellings: each parameter is published once, in snake_case. A
//! camelCase spelling of a published name, or an entry of `ALIASES`, is
//! renamed to its canonical key before validation and dispatch.

use serde_json::{Map, Value};

/// Non-mechanical aliases (alias -> canonical). An alias only applies to a
/// tool that publishes the canonical key and does not publish the alias.
const ALIASES: &[(&str, &str)] = &[
    ("dir", "project_dir"),
    ("cp", "classpath"),
    ("symbols", "symbol"),
    ("errors", "error"),
    ("output_paths", "output_path"),
    ("class_dirs", "class_dir"),
    ("stack_frames", "stack_frame"),
    ("seeds", "order_seeds"),
    ("queue_delay_ms", "queue_delay_max_ms"),
];

/// Keywords the validator understands. Anything else in a published property
/// schema is a bug (the validator would silently ignore it).
pub const SUPPORTED_KEYWORDS: &[&str] = &[
    "type",
    "enum",
    "minimum",
    "maximum",
    "minItems",
    "items",
    "oneOf",
    "default",
    "description",
];

/// Inputs where the CLI needs at least one of several arguments.
/// A boolean counts as given only when `true`; a string only when non-blank;
/// an array only when non-empty. `mode=build` counts for `rewind_prove`.
const ONE_OF_REQUIRED: &[(&str, &[&str])] = &[
    ("rewind_triage", &["run_id", "log", "target"]),
    ("rewind_audit_bytecode", &["classpath", "project_dir", "gradle"]),
    ("rewind_slice_crash", &["stack_trace_file", "stack_trace"]),
    ("rewind_import_failure", &["input", "log"]),
    ("rewind_classify_diff", &["diff", "diff_text", "git_range"]),
    ("rewind_repro", &["capsule", "last"]),
    ("rewind_prove", &["run_id", "verify", "build", "mode=build"]),
];

fn camel_to_snake(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    for ch in key.chars() {
        if ch.is_ascii_uppercase() {
            out.push('_');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

fn closest<'a>(key: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let snake = camel_to_snake(key);
    let mut best: Option<(usize, &str)> = None;
    for &cand in candidates {
        let dist = levenshtein(&snake, cand);
        let limit = if cand.len() <= 4 { 1 } else { 2 };
        let close = dist <= limit
            || (snake.len() >= 4 && (cand.starts_with(&snake) || snake.starts_with(cand)));
        if close && best.map_or(true, |(d, _)| dist < d) {
            best = Some((dist, cand));
        }
    }
    best.map(|(_, c)| c)
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn check_value(path: &str, schema: &Value, v: &Value) -> Result<(), String> {
    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        if !branches.iter().any(|b| check_value(path, b, v).is_ok()) {
            return Err(format!(
                "'{path}' must be a string or an array of strings, got {}",
                type_name(v)
            ));
        }
    }
    if let Some(ty) = schema.get("type").and_then(Value::as_str) {
        let ok = match ty {
            "string" => v.is_string(),
            "boolean" => v.is_boolean(),
            "integer" => v.is_i64() || v.is_u64(),
            "array" => v.is_array(),
            "object" => v.is_object(),
            _ => true,
        };
        if !ok {
            return Err(format!("'{path}' must be {ty}, got {}", type_name(v)));
        }
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.contains(v) {
            let list: Vec<String> = allowed.iter().map(|a| a.to_string()).collect();
            return Err(format!(
                "'{path}' must be one of {}, got {v}",
                list.join(", ")
            ));
        }
    }
    if let Some(n) = v.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
            if n < min {
                return Err(format!("'{path}' must be >= {min}, got {v}"));
            }
        }
        if let Some(max) = schema.get("maximum").and_then(Value::as_f64) {
            if n > max {
                return Err(format!("'{path}' must be <= {max}, got {v}"));
            }
        }
    }
    if let Some(items) = v.as_array() {
        if let Some(min) = schema.get("minItems").and_then(Value::as_u64) {
            if (items.len() as u64) < min {
                return Err(format!("'{path}' needs at least {min} item(s)"));
            }
        }
        if let Some(item_schema) = schema.get("items") {
            for (i, item) in items.iter().enumerate() {
                check_value(&format!("{path}[{i}]"), item_schema, item)?;
            }
        }
    }
    Ok(())
}

fn is_given(args: &Map<String, Value>, key: &str) -> bool {
    if let Some((k, want)) = key.split_once('=') {
        return args.get(k).and_then(Value::as_str) == Some(want);
    }
    match args.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(_) => true,
    }
}

/// Validate `args` for `tool` against its published `input_schema` and return
/// the arguments with accepted aliases renamed to their canonical keys and
/// explicit `null`s dropped. Errors are human-readable `Invalid params` text.
pub fn validate_args(tool: &str, input_schema: &Value, args: Value) -> Result<Value, String> {
    let obj = match args {
        Value::Null => Map::new(),
        Value::Object(map) => map,
        other => {
            return Err(format!(
                "arguments for {tool} must be an object, got {}",
                type_name(&other)
            ))
        }
    };
    let empty = Map::new();
    let props = input_schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut valid: Vec<&str> = props.keys().map(String::as_str).collect();
    valid.sort_unstable();

    let mut out = Map::new();
    for (key, value) in obj {
        let canonical = if props.contains_key(&key) {
            key.clone()
        } else {
            let snake = camel_to_snake(&key);
            let mapped = ALIASES
                .iter()
                .find(|(alias, _)| *alias == snake)
                .map(|(_, canon)| canon.to_string())
                .unwrap_or(snake);
            if props.contains_key(&mapped) {
                mapped
            } else {
                let hint = closest(&key, &valid)
                    .map(|c| format!(" (did you mean '{c}'?)"))
                    .unwrap_or_default();
                return Err(format!(
                    "unknown argument '{key}' for {tool}{hint}; valid arguments: {}",
                    valid.join(", ")
                ));
            }
        };
        if value.is_null() {
            continue;
        }
        if out.contains_key(&canonical) {
            return Err(format!(
                "argument '{canonical}' given twice (as '{key}' and another spelling)"
            ));
        }
        check_value(&canonical, &props[&canonical], &value)?;
        out.insert(canonical, value);
    }

    if let Some(required) = input_schema.get("required").and_then(Value::as_array) {
        for req in required.iter().filter_map(Value::as_str) {
            if !out.contains_key(req) {
                return Err(format!("missing required argument '{req}' for {tool}"));
            }
        }
    }
    for (name, keys) in ONE_OF_REQUIRED {
        if *name == tool && !keys.iter().any(|k| is_given(&out, k)) {
            let list: Vec<String> = keys.iter().map(|k| format!("'{k}'")).collect();
            return Err(format!(
                "{tool} needs at least one of {}",
                list.join(", ")
            ));
        }
    }
    Ok(Value::Object(out))
}

/// The one-of groups, for tests and documentation checks.
#[cfg(test)]
pub fn one_of_required() -> &'static [(&'static str, &'static [&'static str])] {
    ONE_OF_REQUIRED
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "run_id": {"type": "string"},
                "step": {"type": "integer", "minimum": 0},
                "seeds": {"type": "integer", "minimum": 1, "maximum": 10},
                "mode": {"type": "string", "enum": ["a", "b"]},
                "tasks": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                "expected_signature": {"oneOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]},
                "project_dir": {"type": "string"},
                "working_dir": {"type": "string"}
            },
            "required": ["run_id"],
            "additionalProperties": false
        })
    }

    fn err(args: Value) -> String {
        validate_args("t", &schema(), args).unwrap_err()
    }

    #[test]
    fn rejects_unknown_keys_with_suggestion_and_valid_list() {
        let msg = err(json!({"run_id": "x", "stepp": 3}));
        assert!(msg.contains("unknown argument 'stepp'"), "{msg}");
        assert!(msg.contains("did you mean 'step'"), "{msg}");
        assert!(msg.contains("valid arguments: expected_signature, mode, project_dir, run_id"), "{msg}");
        let msg = err(json!({"run_id": "x", "zzz": 1}));
        assert!(!msg.contains("did you mean"), "{msg}");
    }

    #[test]
    fn enforces_types_enum_ranges_items_required_and_one_of() {
        assert!(err(json!({"step": 1})).contains("missing required argument 'run_id'"));
        assert!(err(json!({"run_id": 1})).contains("'run_id' must be string, got integer"));
        assert!(err(json!({"run_id": "x", "step": -1})).contains("'step' must be >= 0"));
        assert!(err(json!({"run_id": "x", "step": 1.5})).contains("must be integer"));
        assert!(err(json!({"run_id": "x", "seeds": 0})).contains("'seeds' must be >= 1"));
        assert!(err(json!({"run_id": "x", "seeds": 11})).contains("'seeds' must be <= 10"));
        assert!(err(json!({"run_id": "x", "mode": "c"})).contains("one of \"a\", \"b\""));
        assert!(err(json!({"run_id": "x", "tasks": []})).contains("at least 1 item"));
        assert!(err(json!({"run_id": "x", "tasks": [1]})).contains("'tasks[0]' must be string"));
        assert!(err(json!({"run_id": "x", "expected_signature": 5}))
            .contains("must be a string or an array of strings"));
        assert!(err(json!([1])).contains("must be an object"));
        for ok in [json!("a"), json!(["a", "b"])] {
            validate_args("t", &schema(), json!({"run_id": "x", "expected_signature": ok})).unwrap();
        }
    }

    #[test]
    fn accepts_camel_case_and_table_aliases_but_not_both_spellings() {
        let out = validate_args(
            "t",
            &schema(),
            json!({"runId": "x", "expectedSignature": ["a"], "dir": "p", "workingDir": "w", "step": null}),
        )
        .unwrap();
        assert_eq!(
            out,
            json!({"run_id": "x", "expected_signature": ["a"], "project_dir": "p", "working_dir": "w"})
        );
        let msg = err(json!({"run_id": "x", "runId": "y"}));
        assert!(msg.contains("given twice"), "{msg}");
    }

    #[test]
    fn one_of_required_counts_only_meaningful_values() {
        let s = json!({"type": "object", "properties": {
            "capsule": {"type": "string"}, "last": {"type": "boolean"}}});
        let msg = validate_args("rewind_repro", &s, json!({"last": false, "capsule": "  "})).unwrap_err();
        assert!(msg.contains("at least one of 'capsule', 'last'"), "{msg}");
        validate_args("rewind_repro", &s, json!({"last": true})).unwrap();
        let p = json!({"type": "object", "properties": {
            "run_id": {"type": "string"}, "mode": {"type": "string"}}});
        validate_args("rewind_prove", &p, json!({"mode": "build"})).unwrap();
        assert!(validate_args("rewind_prove", &p, json!({"mode": "schedule"})).is_err());
    }
}
