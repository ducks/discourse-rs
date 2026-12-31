//! `JSONSchemer.schema(schema).validate(arguments)`, over the keywords the
//! ported tools' schemas have: the errors in its order and its words.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::Unsupported;

/// The `error` of each problem found, in order.
pub fn errors(schema: &Value, instance: &Value) -> Result<Vec<String>, Unsupported> {
    let mut found = Vec::new();
    validate(schema, instance, "", &mut found)?;
    Ok(found)
}

fn validate(
    schema: &Value,
    instance: &Value,
    at: &str,
    found: &mut Vec<String>,
) -> Result<(), Unsupported> {
    let Some(rules) = schema.as_object() else {
        return Err(Unsupported("a tool argument schema that is not an object"));
    };
    let place = if at.is_empty() {
        "root".to_string()
    } else {
        format!("`{at}`")
    };
    let known = [
        "type",
        "enum",
        "minimum",
        "maximum",
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
        "uniqueItems",
        "pattern",
        "required",
        "properties",
        "additionalProperties",
        "items",
        "format",
        "description",
        "default",
    ];
    if rules.keys().any(|k| !known.contains(&k.as_str())) {
        return Err(Unsupported("a tool argument schema's keyword"));
    }

    // The applicators come before the validations.
    if let (Some(items), Some(list)) = (rules.get("items"), instance.as_array()) {
        for (i, item) in list.iter().enumerate() {
            validate(items, item, &format!("{at}/{i}"), found)?;
        }
    }
    let properties = rules.get("properties").and_then(Value::as_object);
    if let Some(given) = instance.as_object() {
        for (name, schema) in properties.into_iter().flatten() {
            if let Some(value) = given.get(name) {
                validate(schema, value, &format!("{at}/{}", pointer(name)), found)?;
            }
        }
        match rules.get("additionalProperties") {
            None | Some(Value::Bool(true)) => {}
            Some(Value::Bool(false)) => {
                for name in given.keys() {
                    if properties.is_none_or(|p| !p.contains_key(name)) {
                        let name = pointer(name);
                        found.push(format!(
                            "object property at `{at}/{name}` is a disallowed additional property"
                        ));
                    }
                }
            }
            Some(_) => return Err(Unsupported("a schema for additional properties")),
        }
    }

    if let Some(kind) = rules.get("type") {
        let (valid, article) = match kind.as_str() {
            Some("boolean") => (instance.is_boolean(), "a"),
            Some("integer") => (is_integer(instance), "an"),
            Some("string") => (instance.is_string(), "a"),
            Some("array") => (instance.is_array(), "an"),
            Some("object") => (instance.is_object(), "an"),
            _ => return Err(Unsupported("a tool argument schema's type")),
        };
        if !valid {
            let kind = kind.as_str().unwrap_or_default();
            found.push(format!("value at {place} is not {article} {kind}"));
        }
    }
    if let Some(list) = rules.get("enum")
        && !list.as_array().is_some_and(|l| l.contains(instance))
    {
        let list = crate::plugins::ai::ruby_inspect(list);
        found.push(format!("value at {place} is not one of: {list}"));
    }
    let sizes = [
        ("maximum", "number", "greater", instance.as_f64()),
        ("minimum", "number", "less", instance.as_f64()),
        (
            "maxLength",
            "string length",
            "greater",
            instance.as_str().map(|s| s.chars().count() as f64),
        ),
        (
            "minLength",
            "string length",
            "less",
            instance.as_str().map(|s| s.chars().count() as f64),
        ),
        (
            "maxItems",
            "array size",
            "greater",
            instance.as_array().map(|a| a.len() as f64),
        ),
        (
            "minItems",
            "array size",
            "less",
            instance.as_array().map(|a| a.len() as f64),
        ),
    ];
    for (keyword, what, compared, size) in sizes {
        let (Some(limit), Some(size)) = (rules.get(keyword), size) else {
            continue;
        };
        let bound = limit.as_f64().unwrap_or_default();
        let wrong = match compared {
            "greater" => size > bound,
            _ => size < bound,
        };
        if wrong {
            found.push(format!("{what} at {place} is {compared} than: {limit}"));
        }
    }
    if let (Some(pattern), Some(value)) = (rules.get("pattern"), instance.as_str()) {
        let pattern = pattern.as_str().unwrap_or_default();
        let regex =
            Regex::new(pattern).map_err(|_| Unsupported("a tool argument schema's pattern"))?;
        if !regex.is_match(value) {
            found.push(format!(
                "string at {place} does not match pattern: {pattern}"
            ));
        }
    }
    if let (Some(Value::Bool(true)), Some(list)) = (rules.get("uniqueItems"), instance.as_array())
        && (1..list.len()).any(|i| list[..i].contains(&list[i]))
    {
        found.push(format!("array items at {place} are not unique"));
    }
    if let (Some(required), Some(given)) = (rules.get("required"), instance.as_object()) {
        let required = required.as_array().into_iter().flatten();
        let missing: Vec<&str> = required
            .filter_map(Value::as_str)
            .filter(|name| !given.contains_key(*name))
            .collect();
        if !missing.is_empty() {
            let missing = missing.join(", ");
            found.push(format!(
                "object at {place} is missing required properties: {missing}"
            ));
        }
    }
    match rules.get("format").and_then(Value::as_str) {
        None => {}
        Some("date-time") => {
            if instance.as_str().is_some_and(|s| !is_date_time(s)) {
                found.push(format!("value at {place} does not match format: date-time"));
            }
        }
        Some(_) => return Err(Unsupported("a tool argument schema's format")),
    }
    Ok(())
}

/// A name in a JSON pointer.
fn pointer(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

/// `Type.valid_integer?`: 5.0 is one.
fn is_integer(value: &Value) -> bool {
    value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|f| f.fract() == 0.0)
}

/// `Format#valid_date_time?`
fn is_date_time(text: &str) -> bool {
    static SHAPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\A\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]([01]\d|2[0-3]):[0-5]\d)\z",
        )
        .unwrap()
    });
    SHAPE.is_match(text) && date_time(text).is_some()
}

/// `text.to_datetime`, of a valid one, in UTC.
pub(super) fn date_time(text: &str) -> Option<chrono::NaiveDateTime> {
    let text = text.to_ascii_uppercase().replacen(' ', "T", 1);
    chrono::DateTime::parse_from_rfc3339(&text)
        .ok()
        .map(|at| at.naive_utc())
}
