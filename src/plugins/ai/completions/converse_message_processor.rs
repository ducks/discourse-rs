//! `DiscourseAi::Completions::ConverseMessageProcessor`
//! (converse_message_processor.rb): a Bedrock Converse answer as the AWS
//! SDK hands it over (snake_case members), whole (`resp.to_h`) or event by
//! event (the stream handler's `{type:, ...}` hashes), as text and tool
//! calls, with its usage and stop reason.
//!
//! Thinking output (reasoning content, its signatures and redactions) is
//! only asked for by the AI bot (`output_thinking:`, ROADMAP 202b4): with
//! it off, as every caller has it here, Rails yields none of it.

use serde_json::Value;

use super::open_ai_message_processor::parse_tool_arguments;
use super::partials::{Partial, ToolCall};

/// `ConverseToolCall`: a tool call whose input streams as JSON text.
struct ConverseToolCall {
    tool: ToolCall,
    raw_json: String,
}

impl ConverseToolCall {
    fn new(name: Option<String>, id: Option<String>) -> Self {
        ConverseToolCall {
            tool: ToolCall::new(id, name),
            raw_json: String::new(),
        }
    }

    /// `to_tool_call`: a copy with the arguments parsed.
    fn to_tool_call(&self) -> ToolCall {
        let mut tool = self.tool.clone();
        tool.partial = false;
        tool.parameters = parse_tool_arguments(&self.raw_json);
        tool
    }
}

#[derive(Default)]
pub struct ConverseMessageProcessor {
    current_tool_call: Option<ConverseToolCall>,
    pub input_tokens: Option<Value>,
    pub output_tokens: Option<Value>,
    pub cache_read_input_tokens: Option<Value>,
    pub cache_write_input_tokens: Option<Value>,
    pub stop_reason: Option<String>,
}

fn str_of(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    }
}

impl ConverseMessageProcessor {
    /// `output_limit_reached`
    pub fn output_limit_reached(&self) -> bool {
        self.stop_reason.as_deref() == Some("max_tokens")
    }

    fn take_usage(&mut self, usage: &Value) {
        self.input_tokens = usage.get("input_tokens").cloned();
        self.output_tokens = usage.get("output_tokens").cloned();
        self.cache_read_input_tokens = usage.get("cache_read_input_tokens").cloned();
        self.cache_write_input_tokens = usage.get("cache_write_input_tokens").cloned();
    }

    /// `process_streamed_message(parsed)`: one stream event's partial.
    pub fn process_streamed_message(&mut self, parsed: &Value) -> Option<Partial> {
        let mut result = None;
        match parsed["type"].as_str() {
            Some("content_block_start") => {
                let tool = &parsed["start"]["tool_use"];
                if !tool.is_null() {
                    result = self
                        .current_tool_call
                        .as_ref()
                        .map(|c| Partial::ToolCall(c.to_tool_call()));
                    self.current_tool_call = Some(ConverseToolCall::new(
                        str_of(tool.get("name")),
                        str_of(tool.get("tool_use_id")),
                    ));
                }
            }
            Some("content_block_delta") => {
                let delta = &parsed["delta"];
                if let Some(tool_use) = delta.get("tool_use") {
                    if let Some(call) = self.current_tool_call.as_mut() {
                        call.raw_json
                            .push_str(&str_of(tool_use.get("input")).unwrap_or_default());
                    }
                } else if delta.get("reasoning_content").is_some() {
                    // Thinking output, off.
                } else if let Some(text) = delta.get("text") {
                    let text = str_of(Some(text)).unwrap_or_default();
                    if !text.is_empty() {
                        result = Some(Partial::Text(text));
                    }
                }
            }
            Some("content_block_stop") => {
                if let Some(call) = self.current_tool_call.take() {
                    result = Some(Partial::ToolCall(call.to_tool_call()));
                }
            }
            Some("message_stop") => {
                self.stop_reason = str_of(parsed.get("stop_reason"));
            }
            Some("metadata") => {
                if let Some(usage) = parsed.get("usage").filter(|u| !u.is_null()) {
                    self.take_usage(usage);
                }
            }
            _ => {}
        }
        result
    }

    /// `process_message(payload)`: the whole answer's blocks.
    pub fn process_message(&mut self, parsed: &Value) -> Vec<Partial> {
        let mut result = Vec::new();
        self.stop_reason = str_of(parsed.get("stop_reason"));
        for block in parsed["output"]["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(text) = block.get("text") {
                // `result << block[:text]`, nil included, which Base drops
                // with the blank strings.
                if let Some(t) = str_of(Some(text)) {
                    result.push(Partial::Text(t));
                }
            } else if let Some(tool) = block.get("tool_use") {
                let mut call = ConverseToolCall::new(
                    str_of(tool.get("name")),
                    str_of(tool.get("tool_use_id")),
                );
                if let Some(input) = tool.get("input").filter(|i| !i.is_null()) {
                    call.raw_json = input.to_string();
                }
                result.push(Partial::ToolCall(call.to_tool_call()));
            }
        }
        if let Some(usage) = parsed.get("usage").filter(|u| !u.is_null()) {
            self.take_usage(usage);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_whole_answer() {
        let mut p = ConverseMessageProcessor::default();
        let out = p.process_message(&json!({
            "output": {"message": {"role": "assistant", "content": [
                {"text": "1 + 1 = 2"},
                {"tool_use": {"tool_use_id": "t1", "name": "calc", "input": {"x": 1}}}
            ]}},
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 12, "output_tokens": 7, "total_tokens": 19}
        }));
        assert_eq!(out[0], Partial::Text("1 + 1 = 2".into()));
        let Partial::ToolCall(t) = &out[1] else {
            panic!("a tool call")
        };
        assert_eq!(t.parameters["x"], json!(1));
        assert_eq!(p.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(p.input_tokens, Some(json!(12)));
    }

    #[test]
    fn streamed_events() {
        let mut p = ConverseMessageProcessor::default();
        assert_eq!(
            p.process_streamed_message(
                &json!({"type": "content_block_delta", "delta": {"text": "2"}})
            ),
            Some(Partial::Text("2".into()))
        );
        p.process_streamed_message(&json!({"type": "message_stop", "stop_reason": "max_tokens"}));
        assert!(p.output_limit_reached());
        p.process_streamed_message(
            &json!({"type": "metadata", "usage": {"input_tokens": 3, "output_tokens": 1}}),
        );
        assert_eq!(p.output_tokens, Some(json!(1)));
    }
}
