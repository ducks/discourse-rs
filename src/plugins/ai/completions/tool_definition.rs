//! `DiscourseAi::Completions::ToolDefinition` (tool_definition.rb): a
//! tool as a prompt offers it to the model, its parameters checked, its
//! JSON schema, and a call's arguments coerced to the types it declares.

use serde_json::{Map, Value, json};

/// `ArgumentError`, with Rails' message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentError(pub String);

impl std::fmt::Display for ArgumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ArgumentError {}

fn argument_error<T>(message: impl Into<String>) -> Result<T, ArgumentError> {
    Err(ArgumentError(message.into()))
}

/// `ParameterDefinition::ALLOWED_TYPES`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterType {
    String,
    Boolean,
    Integer,
    Array,
    Number,
}

const ALLOWED_TYPES: &str = "string, boolean, integer, array, number";

impl ParameterType {
    pub fn parse(name: &str) -> Option<ParameterType> {
        Some(match name {
            "string" => ParameterType::String,
            "boolean" => ParameterType::Boolean,
            "integer" => ParameterType::Integer,
            "array" => ParameterType::Array,
            "number" => ParameterType::Number,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ParameterType::String => "string",
            ParameterType::Boolean => "boolean",
            ParameterType::Integer => "integer",
            ParameterType::Array => "array",
            ParameterType::Number => "number",
        }
    }

    /// The enum entries it takes, and how the refusal words them.
    fn check_enum(self, value: &Value) -> Result<(), ArgumentError> {
        let (ok, plural) = match self {
            ParameterType::String => (value.is_string(), "strings"),
            ParameterType::Boolean => (value.is_boolean(), "booleans"),
            ParameterType::Integer => (value.is_i64() || value.is_u64(), "integers"),
            ParameterType::Number => (value.is_number(), "numbers"),
            ParameterType::Array => (value.is_array(), "arrays"),
        };
        if ok {
            return Ok(());
        }
        argument_error(format!(
            "enum values must be {plural} for type '{}'",
            self.as_str()
        ))
    }
}

/// `ToolDefinition::ParameterDefinition`
#[derive(Debug, Clone, PartialEq)]
pub struct ParameterDefinition {
    pub name: String,
    pub description: String,
    pub kind: ParameterType,
    pub required: bool,
    pub options: Option<Vec<Value>>,
    pub item_type: Option<ParameterType>,
}

/// The value unless it is nil or false.
fn truthy<'a>(hash: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    hash.get(key)
        .filter(|v| !matches!(v, Value::Null | Value::Bool(false)))
}

fn text(hash: &Map<String, Value>, key: &str, message: &str) -> Result<String, ArgumentError> {
    match hash.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => argument_error(message),
    }
}

fn check_keys(
    hash: &Map<String, Value>,
    allowed: &[&str],
    what: &str,
) -> Result<(), ArgumentError> {
    let extra: Vec<String> = hash
        .keys()
        .filter(|k| !allowed.contains(&k.as_str()))
        .map(|k| format!(":{k}"))
        .collect();
    if extra.is_empty() {
        return Ok(());
    }
    argument_error(format!(
        "Unexpected keys in {what} definition: [{}]",
        extra.join(", ")
    ))
}

impl ParameterDefinition {
    /// `from_hash`
    pub fn from_hash(hash: &Map<String, Value>) -> Result<Self, ArgumentError> {
        check_keys(
            hash,
            &[
                "name",
                "description",
                "type",
                "required",
                "enum",
                "item_type",
            ],
            "parameter",
        )?;
        let name = text(hash, "name", "name must be a string")?;
        let description = text(hash, "description", "description must be a string")?;
        let Some(kind) = hash
            .get("type")
            .and_then(Value::as_str)
            .and_then(ParameterType::parse)
        else {
            return argument_error(format!("type must be one of: {ALLOWED_TYPES}"));
        };
        let options = match truthy(hash, "enum") {
            None => None,
            Some(Value::Array(values)) => {
                for value in values {
                    kind.check_enum(value)?;
                }
                Some(values.clone())
            }
            Some(_) => return argument_error("enum must be an array"),
        };
        let item_type = match truthy(hash, "item_type") {
            None => None,
            Some(_) if kind != ParameterType::Array => {
                return argument_error("item_type can only be specified for array type");
            }
            Some(v) => match v.as_str().and_then(ParameterType::parse) {
                Some(t) => Some(t),
                None => {
                    return argument_error(format!("item type must be one of: {ALLOWED_TYPES}"));
                }
            },
        };
        Ok(ParameterDefinition {
            name,
            description,
            kind,
            required: truthy(hash, "required").is_some(),
            options,
            item_type,
        })
    }

    /// `to_h`
    pub fn to_h(&self) -> Value {
        let mut out = json!({
            "name": self.name,
            "description": self.description,
            "type": self.kind.as_str(),
            "required": self.required,
        });
        if let Some(options) = &self.options {
            out["enum"] = json!(options);
        }
        if let Some(item_type) = self.item_type {
            out["item_type"] = json!(item_type.as_str());
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Vec<ParameterDefinition>,
    /// A schema given whole (an MCP tool's), which stands for the
    /// parameters.
    pub json_schema: Option<Value>,
}

impl ToolDefinition {
    /// `from_hash`
    pub fn from_hash(hash: &Map<String, Value>) -> Result<Self, ArgumentError> {
        check_keys(
            hash,
            &["name", "description", "parameters", "json_schema"],
            "tool",
        )?;
        let schema = truthy(hash, "json_schema").cloned();
        // Ruby builds the parameters before it checks the tool's name.
        let mut parameters = Vec::new();
        if schema.is_none() {
            match truthy(hash, "parameters") {
                None => {}
                Some(Value::Array(list)) => {
                    for parameter in list {
                        let Value::Object(parameter) = parameter else {
                            return argument_error("a tool parameter must be a hash");
                        };
                        parameters.push(ParameterDefinition::from_hash(parameter)?);
                    }
                }
                Some(_) => return argument_error("parameters must be an array"),
            }
        }
        let name = text(hash, "name", "name must be a string")?;
        let description = text(hash, "description", "description must be a string")?;
        let mut duplicates: Vec<&str> = Vec::new();
        for p in &parameters {
            let count = parameters.iter().filter(|o| o.name == p.name).count();
            if count > 1 && !duplicates.contains(&p.name.as_str()) {
                duplicates.push(&p.name);
            }
        }
        if !duplicates.is_empty() {
            return argument_error(format!(
                "Duplicate parameter names found: {}",
                duplicates.join(", ")
            ));
        }
        Ok(ToolDefinition {
            name,
            description,
            parameters,
            json_schema: schema,
        })
    }

    /// `to_h`
    pub fn to_h(&self) -> Value {
        if let Some(schema) = &self.json_schema {
            return json!({
                "name": self.name, "description": self.description, "json_schema": schema,
            });
        }
        let parameters: Vec<Value> = self
            .parameters
            .iter()
            .map(ParameterDefinition::to_h)
            .collect();
        json!({ "name": self.name, "description": self.description, "parameters": parameters })
    }

    /// `parameters_json_schema`
    pub fn parameters_json_schema(&self) -> Value {
        if let Some(schema) = &self.json_schema {
            return schema.clone();
        }
        let mut properties = Map::new();
        let mut required = Vec::new();
        for p in &self.parameters {
            if p.required {
                required.push(json!(p.name));
            }
            let mut property = json!({ "type": p.kind.as_str(), "description": p.description });
            if p.kind == ParameterType::Array {
                let item = p.item_type.unwrap_or(ParameterType::String);
                property["items"] = json!({ "type": item.as_str() });
            }
            if let Some(options) = &p.options {
                property["enum"] = json!(options);
            }
            properties.insert(p.name.clone(), property);
        }
        json!({ "type": "object", "properties": properties, "required": required })
    }

    /// `coerce_parameters(params)`: only the parameters declared, each in
    /// its type, nil when it cannot be. A tool with a schema of its own
    /// gets them as they came.
    pub fn coerce_parameters(&self, params: &Map<String, Value>) -> Map<String, Value> {
        if self.json_schema.is_some() {
            return params.clone();
        }
        let mut out = Map::new();
        for p in &self.parameters {
            let value = match params.get(&p.name) {
                None if !p.required => continue,
                None => Value::Null,
                Some(v) if p.kind == ParameterType::Array => coerce_array(v, p.item_type),
                Some(v) => coerce_single(v, p.kind),
            };
            out.insert(p.name.clone(), value);
        }
        out
    }
}

fn coerce_array(value: &Value, item_type: Option<ParameterType>) -> Value {
    let items = match value {
        Value::Array(items) => items.clone(),
        Value::String(s) => match serde_json::from_str(s) {
            Ok(Value::Array(items)) => items,
            _ => return Value::Null,
        },
        _ => return Value::Null,
    };
    match item_type {
        None => Value::Array(items),
        Some(t) => Value::Array(items.iter().map(|v| coerce_single(v, t)).collect()),
    }
}

fn coerce_single(value: &Value, kind: ParameterType) -> Value {
    match kind {
        ParameterType::String => json!(rb_to_s(value)),
        ParameterType::Integer => match value {
            Value::Number(n) if n.is_f64() => {
                json!(n.as_f64().unwrap_or_default().trunc() as i64)
            }
            Value::Number(_) => value.clone(),
            Value::String(s) if is_decimal(s, false) => s.parse::<i64>().map_or_else(
                // Ruby's integers have no ceiling; a JSON number here does.
                |_| Value::Null,
                |i| json!(i),
            ),
            _ => Value::Null,
        },
        ParameterType::Number => match value {
            Value::Number(n) => json!(n.as_f64()),
            Value::String(s) if is_decimal(s, true) => json!(s.parse::<f64>().ok()),
            _ => Value::Null,
        },
        ParameterType::Boolean => match value {
            Value::Bool(_) => value.clone(),
            Value::String(s) => match s.to_lowercase().as_str() {
                "true" => json!(true),
                "false" => json!(false),
                _ => Value::Null,
            },
            _ => Value::Null,
        },
        // An array of arrays: `coerce_single_value` has no case for it.
        ParameterType::Array => Value::Null,
    }
}

/// `/\A-?\d+\z/`, with `(\.\d+)?` when a fraction may follow.
fn is_decimal(s: &str, fraction: bool) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let s = s.strip_prefix('-').unwrap_or(s);
    match s.split_once('.') {
        Some((whole, rest)) => fraction && digits(whole) && digits(rest),
        None => digits(s),
    }
}

/// A JSON value's Ruby `to_s`.
pub fn rb_to_s(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(_) | Value::Number(_) => value.to_string(),
        other => crate::plugins::ai::ruby_inspect(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(value: Value) -> Result<ToolDefinition, ArgumentError> {
        ToolDefinition::from_hash(value.as_object().unwrap())
    }

    fn refusal(parameter: Value) -> String {
        tool(json!({"name": "t", "description": "d", "parameters": [parameter]}))
            .unwrap_err()
            .0
    }

    fn coerced(kind: &str, value: Value) -> Value {
        let t = tool(json!({"name": "t", "description": "d", "parameters": [
            {"name": "p", "description": "d", "type": kind}
        ]}))
        .unwrap();
        t.coerce_parameters(json!({"p": value, "other": 1}).as_object().unwrap())["p"].clone()
    }

    #[test]
    fn definitions_are_checked() {
        let p = |extra: Value| {
            let mut base = json!({"name": "p", "description": "d", "type": "string"});
            for (k, v) in extra.as_object().unwrap() {
                base[k] = v.clone();
            }
            base
        };
        assert_eq!(refusal(p(json!({"name": ""}))), "name must be a string");
        assert_eq!(
            refusal(p(json!({"type": "date"}))),
            "type must be one of: string, boolean, integer, array, number"
        );
        assert_eq!(
            refusal(p(json!({"enum": ["a", 1]}))),
            "enum values must be strings for type 'string'"
        );
        assert_eq!(
            refusal(p(json!({"item_type": "string"}))),
            "item_type can only be specified for array type"
        );
        assert_eq!(
            refusal(p(json!({"nope": 1}))),
            "Unexpected keys in parameter definition: [:nope]"
        );
        let twice = json!({"name": "p", "description": "d", "type": "string"});
        assert_eq!(
            tool(json!({"name": "t", "description": "d", "parameters": [twice, twice]}))
                .unwrap_err()
                .0,
            "Duplicate parameter names found: p"
        );
    }

    #[test]
    fn the_schema_lists_what_is_required() {
        let t = tool(json!({"name": "t", "description": "d", "parameters": [
            {"name": "q", "description": "query", "type": "string", "required": true},
            {"name": "tags", "description": "tags", "type": "array"},
            {"name": "unit", "description": "unit", "type": "string", "enum": ["c", "f"]},
        ]}))
        .unwrap();
        assert_eq!(
            t.parameters_json_schema().to_string(),
            r#"{"type":"object","properties":{"q":{"type":"string","description":"query"},"tags":{"type":"array","description":"tags","items":{"type":"string"}},"unit":{"type":"string","description":"unit","enum":["c","f"]}},"required":["q"]}"#
        );
    }

    #[test]
    fn arguments_take_their_declared_type() {
        assert_eq!(coerced("string", json!(12)), json!("12"));
        assert_eq!(coerced("integer", json!("-42")), json!(-42));
        assert_eq!(coerced("integer", json!(3.9)), json!(3));
        assert_eq!(coerced("integer", json!("4x")), Value::Null);
        assert_eq!(coerced("number", json!("1.5")), json!(1.5));
        assert_eq!(coerced("number", json!("1.")), Value::Null);
        assert_eq!(coerced("boolean", json!("TRUE")), json!(true));
        assert_eq!(coerced("boolean", json!("yes")), Value::Null);
        assert_eq!(coerced("array", json!("[1,2]")), json!([1, 2]));
        assert_eq!(coerced("array", json!("1,2")), Value::Null);
    }

    #[test]
    fn a_missing_required_argument_is_nil_and_an_unknown_one_dropped() {
        let t = tool(json!({"name": "t", "description": "d", "parameters": [
            {"name": "a", "description": "d", "type": "string", "required": true},
            {"name": "b", "description": "d", "type": "string"},
        ]}))
        .unwrap();
        let out = t.coerce_parameters(json!({"zzz": 1}).as_object().unwrap());
        assert_eq!(Value::Object(out), json!({"a": null}));
    }
}
