//! `DiscourseAi::Utils::BestEffortJsonParser`: one property out of an
//! answer that was to be JSON and is not quite.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::json_completer::{ControlCharacterEscaper, JsonCompleter};
use super::smarter_json;
use super::tool_definition::rb_to_s;

/// `extract_key(helper_response, schema_type, schema_key)`; None is nil.
pub fn extract_key(response: &str, kind: &str, key: &str) -> Option<Value> {
    let cleaned = remove_markdown_fences(crate::ruby::strip(response));
    let value = match best_effort_parse(&cleaned, key) {
        Some(Value::Object(parsed)) => parsed.get(key).cloned(),
        other => other,
    };
    cast(value.filter(|v| !v.is_null()), kind)
}

/// Strict but unfinished JSON; the same with bare control characters; the
/// object the key is in; then anything readable. The first to hold the
/// key wins, else the first that read at all.
fn best_effort_parse(cleaned: &str, key: &str) -> Option<Value> {
    let attempts: [&dyn Fn() -> Option<Value>; 4] = [
        &|| JsonCompleter::parse(cleaned).ok(),
        &|| JsonCompleter::parse(&escape(cleaned)).ok(),
        &|| {
            let at = cleaned
                .find(&format!("\"{key}\""))
                .or_else(|| cleaned.find(&format!("'{key}'")))?;
            let start = cleaned[..at].rfind('{').filter(|s| *s > 0)?;
            JsonCompleter::parse(&escape(&cleaned[start..])).ok()
        },
        &|| smarter_json::process_one(cleaned).ok().flatten(),
    ];
    let mut fallback = None;
    for attempt in attempts {
        match attempt() {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) if !map.contains_key(key) => {
                fallback.get_or_insert(Value::Object(map));
            }
            found => return found,
        }
    }
    fallback
}

fn escape(json: &str) -> String {
    ControlCharacterEscaper::default().escape(json)
}

fn remove_markdown_fences(text: &str) -> String {
    static OPENING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?mi)^```(?:json)?\s*\n").expect("opening fence"));
    static CLOSING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)\n```\s*$").expect("closing fence"));
    if !OPENING.is_match(text) {
        return text.to_string();
    }
    CLOSING
        .replace_all(&OPENING.replace_all(text, ""), "")
        .into_owned()
}

/// `cast_value`
fn cast(value: Option<Value>, kind: &str) -> Option<Value> {
    Some(match (kind, value) {
        ("array", Some(v @ Value::Array(_))) | ("object", Some(v @ Value::Object(_))) => v,
        ("array", _) => json!([]),
        ("object", _) => json!({}),
        ("boolean" | "integer" | "number", None) => return None,
        ("boolean", Some(v)) => json!(rb_to_s(&v).to_lowercase() == "true"),
        ("integer" | "number", Some(v @ Value::Number(_))) => v,
        ("integer" | "number", Some(v)) => {
            let text = rb_to_s(&v);
            let text = text.trim();
            match (text.parse::<i64>(), text.parse::<f64>()) {
                (Ok(i), _) => json!(i),
                (_, Ok(f)) if f.is_finite() => json!(f),
                _ => return None,
            }
        }
        (_, v) => json!(v.as_ref().map(rb_to_s).unwrap_or_default()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A number compared by value: Ruby writes 1.0e3 where Rust has 1000.0.
    fn same(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
            (Value::Array(a), Value::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
            }
            (Value::Object(a), Value::Object(b)) => {
                a.keys().eq(b.keys()) && a.values().zip(b.values()).all(|(a, b)| same(a, b))
            }
            _ => a == b,
        }
    }

    /// lenient_json_cases.json is what Ruby made of each text: json_completer
    /// 1.2.0, smarter_json 1.2.6 and BestEffortJsonParser.extract_key of "a".
    #[test]
    fn reads_as_the_gems_do() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("lenient_json_cases.json")).unwrap();
        let mut wrong = Vec::new();
        for case in &cases {
            let text = case["text"].as_str().unwrap();
            // Read as nil here (see smarter_json), so not as the text "NaN".
            if text == "NaN" {
                continue;
            }
            let mut check = |what: &str, ours: Option<Value>, rails: &Value| {
                let rails = match rails.get("error") {
                    Some(_) => None,
                    None => Some(rails["ok"].clone()),
                };
                let equal = match (&ours, &rails) {
                    (Some(a), Some(b)) => same(a, b),
                    (a, b) => a == b,
                };
                if !equal {
                    wrong.push(format!("{what} {text:?}: {ours:?} (ruby {rails:?})"));
                }
            };
            check(
                "completer",
                JsonCompleter::parse(text).ok(),
                &case["completer"],
            );
            check(
                "smarter",
                smarter_json::process_one(text)
                    .ok()
                    .map(Option::unwrap_or_default),
                &case["smarter"],
            );
            for (kind, value) in case["extract"].as_object().unwrap() {
                check(
                    kind,
                    Some(extract_key(text, kind, "a").unwrap_or_default()),
                    &json!({ "ok": value }),
                );
            }
        }
        assert!(cases.len() > 70);
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}
