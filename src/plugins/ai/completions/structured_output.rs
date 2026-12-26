//! `DiscourseAi::Completions::StructuredOutput` (structured_output.rb and
//! json_streaming_tracker.rb): an answer that is JSON of a known schema,
//! its properties readable while it arrives.

use serde_json::{Map, Value, json};

use super::best_effort_json::extract_key;
use super::json_completer::{ControlCharacterEscaper, JsonCompleter};

#[derive(Debug)]
struct Property {
    name: String,
    kind: String,
    /// The last value seen that was not nil.
    tracked: Option<Value>,
    /// How much of a string property was read, in bytes.
    cursor: usize,
}

#[derive(Debug)]
pub struct StructuredOutput {
    properties: Vec<Property>,
    raw: String,
    prefilled: bool,
    done: bool,
    /// `JsonStreamingTracker`
    completer: JsonCompleter,
    escaper: ControlCharacterEscaper,
    broken: bool,
    last_key: Option<String>,
}

impl StructuredOutput {
    /// `new(json_schema_properties)`
    pub fn new(properties: &Map<String, Value>) -> StructuredOutput {
        StructuredOutput {
            properties: properties
                .iter()
                .map(|(name, schema)| Property {
                    name: name.clone(),
                    kind: schema["type"].as_str().unwrap_or_default().to_string(),
                    tracked: None,
                    cursor: 0,
                })
                .collect(),
            raw: String::new(),
            prefilled: false,
            done: false,
            completer: JsonCompleter::default(),
            escaper: ControlCharacterEscaper::default(),
            broken: false,
            last_key: None,
        }
    }

    /// `content?`: the provider answered more than an empty object.
    pub fn has_content(&self) -> bool {
        let raw = crate::ruby::strip(&self.raw);
        let empty_object = raw
            .strip_prefix('{')
            .and_then(|r| r.strip_suffix('}'))
            .is_some_and(|r| r.chars().all(|c| c.is_ascii_whitespace()));
        if raw.is_empty() || empty_object {
            return false;
        }
        !(raw == "{" && (self.prefilled || !self.done))
    }

    /// `prefill`: the opening brace the request already gave the model.
    pub fn prefill(&mut self) {
        self.prefilled = true;
        self.push("{");
    }

    /// `to_s`: the answer as it came.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// `<<(raw)`. Nothing is added once finished (Rails raises).
    pub fn push(&mut self, raw: &str) {
        debug_assert!(!self.done, "Cannot append to a completed StructuredOutput");
        if self.done {
            return;
        }
        self.raw.push_str(raw);
        if self.broken {
            return;
        }
        let escaped = self.escaper.escape(raw);
        if self.completer.push(&escaped).is_err() {
            self.broken = true;
            return;
        }
        if let Value::Object(parsed) = self.completer.value() {
            self.last_key = parsed.keys().next_back().cloned();
            for property in &mut self.properties {
                if let Some(value) = parsed.get(&property.name).filter(|v| !v.is_null()) {
                    property.tracked = Some(value.clone());
                }
            }
        }
    }

    /// `finish`
    pub fn finish(&mut self) {
        self.done = true;
    }

    /// `finished?`
    pub fn finished(&self) -> bool {
        self.done
    }

    /// `broken?`: not JSON; its properties are guessed at the end.
    pub fn broken(&self) -> bool {
        self.broken
    }

    /// `read_buffered_property`: a string's unread part; anything else as
    /// it stands. None for a property not read yet, or not in the schema.
    pub fn read_buffered_property(&mut self, name: &str) -> Option<Value> {
        let property = self.properties.iter_mut().find(|p| p.name == name)?;
        if self.broken {
            if !self.done {
                return None;
            }
            tracing::warn!(
                "Discourse AI: structured output response was not valid JSON, falling back to best-effort parsing ({} bytes)",
                self.raw.len()
            );
            return extract_key(&self.raw, &property.kind, name);
        }
        let tracked = property.tracked.as_ref()?;
        match tracked {
            Value::String(s) if property.kind == "string" => {
                let unread = s.get(property.cursor..)?.to_string();
                property.cursor = s.len();
                Some(json!(unread))
            }
            other => Some(other.clone()),
        }
    }

    /// `property_complete?`: a later key started, or the answer ended.
    pub fn property_complete(&self, name: &str) -> bool {
        self.done || self.last_key.as_deref() != Some(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output() -> StructuredOutput {
        StructuredOutput::new(
            json!({
                "message": {"type": "string"}, "bool": {"type": "boolean"},
                "number": {"type": "integer"}, "status": {"type": "string"},
                "list": {"type": "array", "items": {"type": "string"}},
            })
            .as_object()
            .unwrap(),
        )
    }

    fn content(raw: &str) -> bool {
        let mut o = output();
        o.push(raw);
        o.has_content()
    }

    #[test]
    fn an_empty_object_is_no_content() {
        for raw in ["", " \n", "{  }", "{"] {
            assert!(!content(raw), "{raw}");
        }
        for raw in [r#"{"bool":false}"#, r#"{"number":0}"#, "{broken"] {
            assert!(content(raw), "{raw}");
        }
        let mut o = output();
        o.push("{");
        o.finish();
        assert!(o.has_content());
        let mut o = output();
        o.prefill();
        o.push(" ");
        o.finish();
        assert!(!o.has_content());
    }

    #[test]
    fn strings_are_read_as_they_grow() {
        let mut o = output();
        for (chunk, name, value) in [
            (r#"{"message": "Line 1\n"#, "message", json!("Line 1\n")),
            (r#"Line 2\n"#, "message", json!("Line 2\n")),
            (r#"Line 3", "#, "message", json!("Line 3")),
            (r#""bool": true,"#, "bool", json!(true)),
            (r#""number": 4"#, "number", json!(4)),
            ("2,", "number", json!(42)),
            (r#""status": "o"#, "status", json!("o")),
            (r#"\"k\""}"#, "status", json!("\"k\"")),
            ("", "status", json!("")),
        ] {
            o.push(chunk);
            assert_eq!(o.read_buffered_property(name), Some(value), "{chunk}");
        }
    }

    #[test]
    fn arrays_are_read_whole() {
        let mut o = output();
        for (chunk, value) in [
            ("{ \"", None),
            ("list\":", None),
            (" [\"", Some(json!([""]))),
            ("Hello!", Some(json!(["Hello!"]))),
            ("\",", Some(json!(["Hello!", null]))),
            ("\"There\"", Some(json!(["Hello!", "There"]))),
            ("]}", Some(json!(["Hello!", "There"]))),
        ] {
            o.push(chunk);
            assert_eq!(o.read_buffered_property("list"), value, "{chunk}");
        }
    }

    #[test]
    fn a_property_is_complete_once_a_later_one_starts() {
        let mut o = output();
        o.push(r#"{"list": ["a"],"#);
        assert!(!o.property_complete("list"));
        o.push(r#" "bo"#);
        assert!(o.property_complete("list"));
        o.push(r#"ol": tr"#);
        assert!(!o.property_complete("bool"));
        o.push("ue}");
        o.finish();
        assert!(o.property_complete("bool"));
    }

    #[test]
    fn bare_line_breaks_in_a_string_are_kept() {
        let text = "Erste Zeile.\n\nZweite mit \"Zitat\" und \u{1f60a}.";
        let raw = json!({ "message": text }).to_string().replace("\\n", "\n");
        let mut o = output();
        let mut streamed = String::new();
        for c in raw.chars() {
            o.push(&c.to_string());
            if let Some(Value::String(s)) = o.read_buffered_property("message") {
                streamed.push_str(&s);
            }
        }
        assert!(!o.broken());
        assert_eq!(streamed, text);
        // Fenced, it is only read at the end.
        let mut o = output();
        o.push(&format!("```json\n{raw}\n```"));
        assert_eq!(o.read_buffered_property("message"), None);
        o.finish();
        assert_eq!(o.read_buffered_property("message"), Some(json!(text)));
    }

    #[test]
    fn broken_json_is_guessed_at_the_end() {
        let mut o = output();
        o.push("```json\n{\n  \"message\": \"This is a broken JSON\",\n  bool: true\n}\n");
        o.finish();
        assert!(o.broken());
        assert_eq!(
            o.read_buffered_property("message"),
            Some(json!("This is a broken JSON"))
        );
        assert_eq!(o.read_buffered_property("bool"), Some(json!(true)));
        assert_eq!(o.read_buffered_property("bob"), None);
    }
}
