//! `DiscourseAi::Completions::JsonStreamingTracker`
//! (json_streaming_tracker.rb): a tool call's arguments as they stream,
//! told key by key as each grows (`partial_tool_calls:`).

use serde_json::{Map, Value};

use super::json_completer::{ControlCharacterEscaper, JsonCompleter};
use super::partials::{Partial, ToolCall};

#[derive(Default)]
pub struct JsonStreamingTracker {
    completer: JsonCompleter,
    escaper: ControlCharacterEscaper,
    broken: bool,
    last_notified: Map<String, Value>,
}

impl JsonStreamingTracker {
    /// One, when the caller asked for partial tool calls.
    pub fn when(partial_tool_calls: bool) -> Option<JsonStreamingTracker> {
        partial_tool_calls.then(JsonStreamingTracker::default)
    }

    /// `<<` and the `notify_progress` it calls back: the arguments that
    /// changed go into `tool`, now partial. True when any did.
    pub fn push(&mut self, raw: &str, tool: &mut ToolCall) -> bool {
        if self.broken {
            return false;
        }
        let escaped = self.escaper.escape(raw);
        if self.completer.push(&escaped).is_err() {
            self.broken = true;
            return false;
        }
        let Value::Object(parsed) = self.completer.value() else {
            return false;
        };
        let mut changed = false;
        for (key, value) in parsed {
            if value.is_null() || self.last_notified.get(&key) == Some(&value) {
                continue;
            }
            self.last_notified.insert(key.clone(), value.clone());
            tool.partial = true;
            tool.parameters.insert(key, value);
            changed = true;
        }
        changed
    }
}

/// `AnthropicToolCall`, `ConverseToolCall`, `NovaToolCall` and OpenAI's
/// `ToolState`: a call whose arguments stream as JSON text.
pub struct StreamedToolCall {
    pub tool: ToolCall,
    pub raw_json: String,
    tracker: Option<JsonStreamingTracker>,
    has_new_data: bool,
}

impl StreamedToolCall {
    pub fn new(tool: ToolCall, partial_tool_calls: bool) -> StreamedToolCall {
        StreamedToolCall {
            tool,
            raw_json: String::new(),
            tracker: JsonStreamingTracker::when(partial_tool_calls),
            has_new_data: false,
        }
    }

    /// `append(json)`
    pub fn append(&mut self, json: &str) {
        self.raw_json.push_str(json);
        self.track(json);
    }

    /// The arguments told as they grow, `raw_json` left alone.
    pub fn track(&mut self, json: &str) {
        if let Some(tracker) = self.tracker.as_mut().filter(|_| !json.is_empty()) {
            self.has_new_data |= tracker.push(json, &mut self.tool);
        }
    }

    /// `partial_tool_call`, when its arguments grew since the last.
    pub fn progress(&mut self) -> Option<Partial> {
        std::mem::take(&mut self.has_new_data).then(|| Partial::ToolCall(self.tool.clone()))
    }

    /// `to_tool_call`: a copy, complete with `parameters`.
    pub fn complete(&self, parameters: Map<String, Value>) -> ToolCall {
        let mut tool = self.tool.clone();
        tool.partial = false;
        tool.parameters = parameters;
        tool
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn arguments_are_told_as_they_grow() {
        let mut tracker = JsonStreamingTracker::default();
        let mut tool = ToolCall::new(None, None);
        assert!(!tracker.push("{\"a", &mut tool));
        assert!(tracker.push("\": \"on", &mut tool));
        assert!(tool.partial);
        assert_eq!(tool.parameters["a"], json!("on"));
        assert!(tracker.push("e\", ", &mut tool));
        assert!(!tracker.push(" ", &mut tool));
        assert!(tracker.push("\"n\": 1}", &mut tool));
        assert_eq!(json!(tool.parameters), json!({"a": "one", "n": 1}));
        assert!(!tracker.push("}", &mut tool));
        assert!(!tracker.push("{", &mut tool));
    }
}
