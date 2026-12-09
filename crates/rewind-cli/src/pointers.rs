use anyhow::Result;
use rewind_cli_common::commands::write_line_ignoring_broken_pipe;
use serde_json::{Map, Value};
use std::io::Write;
use std::path::Path;

pub fn shell_quote_arg(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '#'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

pub fn store_flag(store: Option<&Path>) -> String {
    match store {
        Some(p) => format!(" --store {}", shell_quote_arg(&p.to_string_lossy())),
        None => String::new(),
    }
}

pub fn print_next_pointers(out: &mut impl Write, next: &[String]) -> Result<()> {
    for cmd in next {
        if !write_line_ignoring_broken_pipe(out, format_args!("next: {cmd}"))? {
            break;
        }
    }
    Ok(())
}

pub fn attach_next_json(val: Value, next: Vec<String>) -> Value {
    match val {
        Value::Object(mut map) => {
            map.insert(
                "next".to_string(),
                Value::Array(next.into_iter().map(Value::String).collect()),
            );
            Value::Object(map)
        }
        other => {
            let mut map = Map::new();
            map.insert("data".to_string(), other);
            map.insert(
                "next".to_string(),
                Value::Array(next.into_iter().map(Value::String).collect()),
            );
            Value::Object(map)
        }
    }
}
