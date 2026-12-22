//! `DiscourseAi::Completions::OpenAiResponsesMessageProcessor`
//! (open_ai_responses_message_processor.rb): a Responses API answer, whole
//! (its `output` items) or streamed event by event, as text and function
//! calls, with its usage and stop reason.
//!
//! Thinking output (reasoning summaries, the encrypted reasoning a later
//! turn replays, web search steps) is only asked for by the AI bot
//! (`output_thinking:`), and comes with it (ROADMAP 202b4): with it off, as
//! every caller has it here, Rails emits none of it. Partial tool calls
//! likewise.

use serde_json::Value;

use super::open_ai_message_processor::{parse_tool_arguments, rb_to_i};
use super::partials::{Partial, ToolCall};

#[derive(Default)]
pub struct OpenAiResponsesMessageProcessor {
    /// The function call streaming (`@tool`) and its arguments so far.
    tool: Option<ToolCall>,
    tool_arguments: Option<String>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub stop_reason: Option<String>,
    pub reasoning_tokens: Option<i64>,
}

/// A JSON value as Ruby's `to_s` gives it (nil is none).
fn str_of(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    }
}

impl OpenAiResponsesMessageProcessor {
    /// `output_limit_reached`
    pub fn output_limit_reached(&self) -> bool {
        self.stop_reason.as_deref() == Some("max_output_tokens")
    }

    /// `process_message(json)`: the response's output items in order.
    pub fn process_message(&mut self, json: &Value) -> Vec<Partial> {
        let mut result = Vec::new();
        for item in json["output"].as_array().into_iter().flatten() {
            match item["type"].as_str() {
                Some("function_call") => {
                    result.push(Partial::ToolCall(build_tool_call_from_item(item)));
                }
                Some("message") => {
                    // `extract_text`: the output_text parts joined (an
                    // empty string when there are none, still yielded).
                    let text: String = item["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|c| c["type"] == "output_text")
                        .filter_map(|c| str_of(c.get("text")))
                        .collect();
                    result.push(Partial::Text(text));
                }
                // reasoning and web_search_call: thinking output, off.
                _ => {}
            }
        }
        let response = if json.get("response").is_some_and(|r| !r.is_null()) {
            &json["response"]
        } else {
            json
        };
        self.update_stop_reason(response);
        self.update_usage(json);
        result
    }

    /// `process_streamed_message(json)`: one event's partial, when one is
    /// complete.
    pub fn process_streamed_message(&mut self, json: &Value) -> Option<Partial> {
        let mut rval = None;
        match json["type"].as_str() {
            Some("response.output_text.delta") => {
                if let Some(delta) = str_of(json.get("delta")).filter(|d| !d.is_empty()) {
                    rval = Some(Partial::Text(delta));
                }
            }
            Some("response.output_item.added") => {
                if json["item"]["type"] == "function_call" {
                    // `start_tool_stream`
                    let item = &json["item"];
                    self.tool_arguments = Some(String::new());
                    self.tool = Some(ToolCall::new(
                        str_of(item.get("call_id")),
                        str_of(item.get("name")),
                    ));
                }
            }
            // `handle_tool_stream(:progress)`: partial tool calls are off,
            // nothing to yield.
            Some("response.function_call_arguments.delta") => {}
            Some("response.output_item.done") if json["item"]["type"] == "function_call" => {
                let arguments = str_of(json["item"].get("arguments")).unwrap_or_default();
                if let Some(args) = self.tool_arguments.as_mut() {
                    args.push_str(&arguments);
                } else {
                    // `nil << str` raises in Rails; a done without its
                    // added has no tool to finish either way.
                    self.tool_arguments = Some(arguments);
                }
                self.process_arguments();
                rval = self.tool.take().map(Partial::ToolCall);
            }
            _ => {}
        }
        let response = if json.get("response").is_some_and(|r| !r.is_null()) {
            &json["response"]
        } else {
            json
        };
        self.update_stop_reason(response);
        self.update_usage(json);
        rval
    }

    /// `finish`: a function call still open, completed.
    pub fn finish(&mut self) -> Vec<Partial> {
        if self.tool.is_some() {
            self.process_arguments();
            return self
                .tool
                .take()
                .map(Partial::ToolCall)
                .into_iter()
                .collect();
        }
        Vec::new()
    }

    /// `process_arguments`: the arguments parsed once complete.
    fn process_arguments(&mut self) {
        let Some(arguments) = self.tool_arguments.as_ref().filter(|a| !a.is_empty()) else {
            return;
        };
        if let Some(tool) = self.tool.as_mut() {
            tool.parameters = parse_tool_arguments(arguments);
            tool.partial = false;
        }
        self.tool_arguments = None;
    }

    /// `update_stop_reason(response)`
    fn update_stop_reason(&mut self, response: &Value) {
        match response["status"].as_str() {
            Some("incomplete") => {
                self.stop_reason = str_of(response["incomplete_details"].get("reason"));
            }
            Some("completed") => self.stop_reason = Some("completed".into()),
            _ => {}
        }
    }

    /// `update_usage(json)`: the input less what was cached or written to
    /// the cache.
    fn update_usage(&mut self, json: &Value) {
        let usage = match json["response"].get("usage") {
            Some(u) if !u.is_null() => u,
            _ => match json.get("usage") {
                Some(u) if !u.is_null() && u != &Value::Bool(false) => u,
                _ => return,
            },
        };
        if let Some(details) = usage["output_tokens_details"].as_object()
            && details.contains_key("reasoning_tokens")
        {
            self.reasoning_tokens = details["reasoning_tokens"].as_i64();
        }
        let details = &usage["input_tokens_details"];
        let cached = rb_to_i(details.get("cached_tokens"));
        let cache_write = rb_to_i(details.get("cache_write_tokens"));
        self.prompt_tokens = Some(rb_to_i(usage.get("input_tokens")) - cached - cache_write);
        self.completion_tokens = usage
            .get("output_tokens")
            .filter(|v| !v.is_null())
            .map(|v| rb_to_i(Some(v)));
        self.cache_read_tokens = Some(cached);
        self.cache_write_tokens = Some(cache_write);
    }
}

/// `build_tool_call_from_item`
fn build_tool_call_from_item(item: &Value) -> ToolCall {
    let mut tool = ToolCall::new(str_of(item.get("call_id")), str_of(item.get("name")));
    tool.parameters = parse_tool_arguments(&str_of(item.get("arguments")).unwrap_or_default());
    tool
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_whole_response_with_its_usage() {
        let mut p = OpenAiResponsesMessageProcessor::default();
        let out = p.process_message(&json!({
            "status": "completed",
            "output": [
                {"type": "reasoning", "id": "rs_1", "summary": []},
                {"type": "message", "id": "msg_1", "content": [
                    {"type": "output_text", "text": "1 + 1 "},
                    {"type": "output_text", "text": "= 2"}
                ]},
                {"type": "function_call", "call_id": "call_1", "name": "calc", "arguments": "{\"x\":1}"}
            ],
            "usage": {"input_tokens": 20, "output_tokens": 9,
                      "input_tokens_details": {"cached_tokens": 5},
                      "output_tokens_details": {"reasoning_tokens": 4}}
        }));
        assert_eq!(out[0], Partial::Text("1 + 1 = 2".into()));
        let Partial::ToolCall(t) = &out[1] else {
            panic!("a tool call: {out:?}")
        };
        assert_eq!(t.id.as_deref(), Some("call_1"));
        assert_eq!(t.parameters["x"], json!(1));
        assert_eq!(p.prompt_tokens, Some(15));
        assert_eq!(p.cache_read_tokens, Some(5));
        assert_eq!(p.completion_tokens, Some(9));
        assert_eq!(p.reasoning_tokens, Some(4));
        assert_eq!(p.stop_reason.as_deref(), Some("completed"));
    }

    #[test]
    fn a_stream_of_events() {
        let mut p = OpenAiResponsesMessageProcessor::default();
        let delta = |d: &str| json!({"type": "response.output_text.delta", "delta": d});
        assert_eq!(
            p.process_streamed_message(&delta("1 + 1")),
            Some(Partial::Text("1 + 1".into()))
        );
        assert_eq!(p.process_streamed_message(&delta("")), None);
        p.process_streamed_message(&json!({"type": "response.output_item.added",
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "calc"}}));
        let done = p.process_streamed_message(&json!({"type": "response.output_item.done",
            "item": {"type": "function_call", "call_id": "call_1", "arguments": "{\"x\":2}"}}));
        let Some(Partial::ToolCall(t)) = done else {
            panic!("a tool call")
        };
        assert_eq!(t.parameters["x"], json!(2));
        p.process_streamed_message(&json!({"type": "response.completed", "response": {
            "status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"},
            "usage": {"input_tokens": 10, "output_tokens": 3}}}));
        assert!(p.output_limit_reached());
        assert_eq!(p.prompt_tokens, Some(10));
        assert_eq!(p.completion_tokens, Some(3));
    }
}
