//! `DiscourseAi::Completions::OpenAiMessageProcessor`
//! (open_ai_message_processor.rb): a Chat Completions response, whole or
//! streamed delta by delta, as text and tool calls, with its usage.

use serde_json::{Map, Value};

use super::json_streaming_tracker::StreamedToolCall;
use super::partials::{Partial, ToolCall};
use super::tool_arguments;

/// Where a streamed tool call's deltas are filed.
#[derive(Debug, Clone, PartialEq)]
enum Key {
    Index(Value),
    Id(String),
}

struct ToolState {
    id: Option<String>,
    index: Option<Value>,
    call: StreamedToolCall,
}

impl ToolState {
    /// `finish`: the arguments parsed (`{}` when they do not parse).
    fn finish(&mut self) -> ToolCall {
        let tool = &mut self.call.tool;
        if !crate::ruby::is_blank(&self.call.raw_json) {
            tool.parameters = parse_tool_arguments(&self.call.raw_json);
        }
        tool.partial = false;
        tool.clone()
    }
}

/// `parse_tool_arguments`: unparseable arguments degrade to `{}`.
pub fn parse_tool_arguments(arguments: &str) -> Map<String, Value> {
    tool_arguments::parse(arguments).unwrap_or_default()
}

#[derive(Default)]
pub struct OpenAiMessageProcessor {
    partial_tool_calls: bool,
    states: Vec<ToolState>,
    /// `@tools`: keys in insertion order, to a state.
    tools: Vec<(Key, usize)>,
    current_tool_key: Option<Key>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub stop_reason: Option<String>,
    pub reasoning_tokens: Option<i64>,
}

/// Ruby's `to_i` of a JSON value: numbers truncated, a string's leading
/// integer, anything else 0.
pub fn rb_to_i(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => crate::ruby::to_i(s),
        _ => 0,
    }
}

/// Ruby's truthiness of a JSON value.
pub fn truthy(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null) | Some(Value::Bool(false)))
}

/// A JSON value as `to_s` gives it for a string (nil is "").
fn str_of(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        Some(other) => Some(other.to_string()),
    }
}

impl OpenAiMessageProcessor {
    pub fn new(partial_tool_calls: bool) -> Self {
        OpenAiMessageProcessor {
            partial_tool_calls,
            ..Default::default()
        }
    }

    /// `output_limit_reached`
    pub fn output_limit_reached(&self) -> bool {
        self.stop_reason.as_deref() == Some("length")
    }

    /// `process_message(json)`: a whole response.
    pub fn process_message(&mut self, json: &Value) -> Vec<Partial> {
        let mut result = Vec::new();
        let message = &json["choices"][0]["message"];
        if let Some(content) = message["content"].as_str()
            && !crate::ruby::is_blank(content)
        {
            result.push(Partial::Text(content.to_string()));
        }
        if let Some(calls) = message["tool_calls"].as_array() {
            for call in calls {
                let mut tool =
                    ToolCall::new(str_of(call.get("id")), str_of(call["function"].get("name")));
                let arguments = str_of(call["function"].get("arguments")).unwrap_or_default();
                tool.parameters = parse_tool_arguments(&arguments);
                result.push(Partial::ToolCall(tool));
            }
        }
        if let Some(reason) = str_of(json["choices"][0].get("finish_reason")) {
            self.stop_reason = Some(reason);
        }
        self.update_usage(json);
        result
    }

    fn state_for(&self, key: &Key) -> Option<usize> {
        self.tools.iter().find(|(k, _)| k == key).map(|(_, s)| *s)
    }

    fn find_state(&self, pred: impl Fn(&ToolState) -> bool) -> Option<usize> {
        self.tools
            .iter()
            .map(|(_, s)| *s)
            .find(|s| pred(&self.states[*s]))
    }

    /// `process_streamed_message(json)`: one delta's partials.
    pub fn process_streamed_message(&mut self, json: &Value) -> Vec<Partial> {
        let mut result = Vec::new();
        let choice = &json["choices"][0];
        let tool_calls = choice["delta"].get("tool_calls");
        let content = str_of(choice["delta"].get("content"));
        let finished_tools = truthy(choice.get("finish_reason"))
            || tool_calls
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty);

        for call in tool_calls.and_then(Value::as_array).into_iter().flatten() {
            let index = call.get("index").filter(|v| !v.is_null()).cloned();
            let id = str_of(call.get("id")).filter(|s| !crate::ruby::is_blank(s));
            let name = str_of(call["function"].get("name")).filter(|s| !crate::ruby::is_blank(s));
            let mut key = match (&index, &id) {
                (Some(i), _) => Some(Key::Index(i.clone())),
                (None, Some(id)) => Some(Key::Id(id.clone())),
                _ => self.current_tool_key.clone(),
            };
            let mut state = key.as_ref().and_then(|k| self.state_for(k));
            // A continuation's explicit ID is more reliable than a
            // conflicting index.
            if let Some(id) = &id
                && name.is_none()
                && state.is_none_or(|s| self.states[s].id.as_ref() != Some(id))
            {
                let indexed_state = state;
                state = self.find_state(|c| c.id.as_ref() == Some(id));
                if let Some(s) = state
                    && (self.states[s].index.is_some() || indexed_state.is_some())
                {
                    key = Some(Key::Id(id.clone()));
                }
            }
            // Some compatible servers reuse an index for successive calls.
            if let (Some(s), Some(id), Some(_)) = (state, &id, &name)
                && self.states[s].id.as_ref() != Some(id)
            {
                result.push(Partial::ToolCall(self.states[s].finish()));
                self.tools.retain(|(_, c)| *c != s);
                state = None;
            }
            if state.is_none() && id.is_some() {
                let id = id.clone();
                state = self.find_state(|c| {
                    c.id == id && (index.is_none() || c.index.is_none() || c.index == index)
                });
            } else if state.is_none()
                && id.is_none()
                && let Some(current) = &self.current_tool_key
                && let Some(s) = self.state_for(current)
                && self.states[s].index.is_none()
            {
                state = Some(s);
            }
            if state.is_none() && id.is_some() && name.is_some() {
                self.states.push(ToolState {
                    id: id.clone(),
                    index: index.clone(),
                    call: StreamedToolCall::new(
                        ToolCall::new(id.clone(), name.clone()),
                        self.partial_tool_calls,
                    ),
                });
                state = Some(self.states.len() - 1);
            }
            let Some(s) = state else {
                continue;
            };
            if self.states[s].index.is_none() {
                self.states[s].index = index.clone();
            }
            let Some(key) = key else {
                // `@tools[nil] = state`
                continue;
            };
            match self.tools.iter_mut().find(|(k, _)| *k == key) {
                Some(entry) => entry.1 = s,
                None => self.tools.push((key.clone(), s)),
            }
            self.current_tool_key = Some(key);
            let arguments = str_of(call["function"].get("arguments")).unwrap_or_default();
            self.states[s].call.append(&arguments);
            if let Some(progress) = self.states[s].call.progress().filter(|_| !finished_tools) {
                result.push(progress);
            }
        }

        if finished_tools {
            result.extend(self.finish());
        }
        // Content and tool calls may share a delta; whitespace-only text
        // is kept.
        if let Some(content) = content.filter(|c| !c.is_empty()) {
            result.insert(0, Partial::Text(content));
        }
        if let Some(reason) = str_of(choice.get("finish_reason")) {
            self.stop_reason = Some(reason);
        }
        self.update_usage(json);
        result
    }

    /// `finish`: every open tool call, completed.
    pub fn finish(&mut self) -> Vec<Partial> {
        let mut seen: Vec<usize> = Vec::new();
        for (_, s) in &self.tools {
            if !seen.contains(s) {
                seen.push(*s);
            }
        }
        let out = seen
            .into_iter()
            .map(|s| Partial::ToolCall(self.states[s].finish()))
            .collect();
        self.tools.clear();
        self.current_tool_key = None;
        out
    }

    fn update_usage(&mut self, json: &Value) {
        let Some(usage) = json.get("usage").filter(|u| truthy(Some(u))) else {
            return;
        };
        if let Some(details) = usage
            .get("completion_tokens_details")
            .and_then(Value::as_object)
            && details.contains_key("reasoning_tokens")
        {
            self.reasoning_tokens = details["reasoning_tokens"].as_i64();
        }
        let empty = Value::Object(Map::new());
        let token_details = usage
            .get("prompt_tokens_details")
            .filter(|d| truthy(Some(d)))
            .unwrap_or(&empty);
        let cached = match token_details
            .get("cached_tokens")
            .filter(|v| truthy(Some(v)))
        {
            Some(v) => rb_to_i(Some(v)),
            None => rb_to_i(usage.get("prompt_cache_hit_tokens")),
        };
        let cache_write = rb_to_i(token_details.get("cache_write_tokens"));
        let prompt = rb_to_i(usage.get("prompt_tokens"));
        let completion = rb_to_i(usage.get("completion_tokens"));
        self.prompt_tokens = Some(prompt - cached - cache_write);
        if completion > 0 {
            self.completion_tokens = Some(completion);
        }
        self.cache_read_tokens = Some(cached);
        self.cache_write_tokens = Some(cache_write);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_whole_response_with_usage() {
        let mut p = OpenAiMessageProcessor::default();
        let out = p.process_message(&json!({
            "choices": [{"message": {"content": "2", "tool_calls": [
                {"id": "c1", "function": {"name": "calc", "arguments": "{\"x\":1}"}}
            ]}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 20, "completion_tokens": 3,
                      "prompt_tokens_details": {"cached_tokens": 5}}
        }));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], Partial::Text("2".into()));
        let Partial::ToolCall(t) = &out[1] else {
            panic!("a tool call")
        };
        assert_eq!(t.parameters["x"], json!(1));
        assert_eq!(p.prompt_tokens, Some(15));
        assert_eq!(p.cache_read_tokens, Some(5));
        assert_eq!(p.completion_tokens, Some(3));
        assert_eq!(p.stop_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn streamed_tool_calls_complete_on_finish_reason() {
        let mut p = OpenAiMessageProcessor::default();
        let start = json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "c1", "function": {"name": "calc", "arguments": "{\"x\""}}
        ]}}]});
        assert!(p.process_streamed_message(&start).is_empty());
        let more = json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "function": {"arguments": ":2}"}}
        ]}}]});
        assert!(p.process_streamed_message(&more).is_empty());
        let done = json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]});
        let out = p.process_streamed_message(&done);
        let [Partial::ToolCall(t)] = out.as_slice() else {
            panic!("one tool call: {out:?}")
        };
        assert_eq!(t.id.as_deref(), Some("c1"));
        assert_eq!(t.parameters["x"], json!(2));
    }

    #[test]
    fn partial_tool_calls_when_asked_for() {
        let mut p = OpenAiMessageProcessor::new(true);
        let out = p.process_streamed_message(&json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "c1", "function": {"name": "calc", "arguments": "{\"x\": \"ab"}}
        ]}}]}));
        assert!(
            matches!(out.as_slice(), [Partial::ToolCall(t)] if t.partial && t.parameters["x"] == "ab"),
            "{out:?}"
        );
        let out = p.process_streamed_message(&json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "function": {"arguments": "c\"}"}}
        ]}, "finish_reason": "tool_calls"}]}));
        assert!(
            matches!(out.as_slice(), [Partial::ToolCall(t)] if !t.partial && t.parameters["x"] == "abc"),
            "{out:?}"
        );
    }

    #[test]
    fn streamed_text_keeps_whitespace() {
        let mut p = OpenAiMessageProcessor::default();
        let out = p.process_streamed_message(&json!({"choices": [{"delta": {"content": " "}}]}));
        assert_eq!(out, vec![Partial::Text(" ".into())]);
    }
}
