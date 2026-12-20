//! `DiscourseAi::Completions::ToolArgumentsParser`
//! (tool_arguments_parser.rb): a tool call's JSON arguments, with the
//! repairs for a missing opening brace or missing closing ones that some
//! models need.

use std::sync::LazyLock;

use serde_json::{Map, Value};

/// `JSON::ParserError` after every repair failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParserError(pub String);

impl std::fmt::Display for ParserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParserError {}

/// `parse(arguments)`: an object, `{}` for blank arguments. A JSON value
/// that is no object is refused as `ToolCall#parameters=` refuses it.
pub fn parse(arguments: &str) -> Result<Map<String, Value>, ParserError> {
    let normalized = crate::ruby::strip(arguments);
    if crate::ruby::is_blank(normalized) {
        return Ok(Map::new());
    }
    let value = match serde_json::from_str::<Value>(normalized) {
        Ok(v) => v,
        Err(error) => {
            let mut repaired = None;
            for candidate in repaired_arguments(normalized) {
                if candidate == normalized {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(&candidate) {
                    repaired = Some(v);
                    break;
                }
            }
            repaired.ok_or_else(|| ParserError(error.to_string()))?
        }
    };
    match value {
        Value::Object(m) => Ok(m),
        _ => Err(ParserError("parameters must be a hash".into())),
    }
}

fn repaired_arguments(arguments: &str) -> Vec<String> {
    let opening = repair_missing_opening_brace(arguments);
    let mut candidates = vec![opening.clone(), repair_missing_closing_braces(arguments)];
    if opening != arguments {
        candidates.push(repair_missing_closing_braces(&opening));
    }
    let mut unique: Vec<String> = Vec::new();
    for c in candidates {
        if !unique.contains(&c) {
            unique.push(c);
        }
    }
    unique
}

fn repair_missing_opening_brace(arguments: &str) -> String {
    static KEY: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#"\A[a-zA-Z_][a-zA-Z0-9_]*"\s*:"#).expect("key"));
    if arguments.starts_with('{') || !arguments.contains(':') {
        return arguments.to_string();
    }
    if arguments.starts_with('"') {
        format!("{{{arguments}")
    } else if KEY.is_match(arguments) {
        format!("{{\"{arguments}")
    } else {
        arguments.to_string()
    }
}

fn repair_missing_closing_braces(arguments: &str) -> String {
    if !arguments.starts_with('{') {
        return arguments.to_string();
    }
    let mut unclosed: i64 = 0;
    let mut escaped = false;
    let mut in_string = false;
    for c in arguments.chars() {
        if escaped {
            escaped = false;
        } else if c == '\\' && in_string {
            escaped = true;
        } else if c == '"' {
            in_string = !in_string;
        } else if !in_string && c == '{' {
            unclosed += 1;
        } else if !in_string && c == '}' {
            unclosed -= 1;
        }
    }
    if unclosed <= 0 {
        return arguments.to_string();
    }
    format!("{arguments}{}", "}".repeat(unclosed as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_repairs() {
        assert_eq!(parse("  ").unwrap(), Map::new());
        assert_eq!(Value::Object(parse(r#"{"a":1}"#).unwrap()), json!({"a": 1}));
        assert_eq!(Value::Object(parse(r#""a":1}"#).unwrap()), json!({"a": 1}));
        assert_eq!(
            Value::Object(parse(r#"a":{"b":"}"}"#).unwrap()),
            json!({"a": {"b": "}"}})
        );
        assert_eq!(
            Value::Object(parse(r#"{"a":{"b":2"#).unwrap()),
            json!({"a": {"b": 2}})
        );
        assert!(parse("nope").is_err());
    }
}
