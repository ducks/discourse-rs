//! `DiscourseAi::Completions::ConverseMessageProcessor`
//! (converse_message_processor.rb): a Bedrock Converse answer as the AWS
//! SDK hands it over (snake_case members), whole (`resp.to_h`) or event by
//! event (the stream handler's `{type:, ...}` hashes), as text and tool
//! calls, with its usage and stop reason.
//!
//! Thinking (reasoning content, its signatures and redactions) is output
//! when the caller asks for it.

use serde_json::{Map, Value, json};

use super::endpoints::OutputOptions;
use super::json_streaming_tracker::StreamedToolCall;
use super::open_ai_message_processor::{parse_tool_arguments, truthy};
use super::partials::{Partial, Thinking, ToolCall};

/// `PROVIDER_KEY`
pub const PROVIDER_KEY: &str = "bedrock_converse";

fn to_tool_call(call: &StreamedToolCall) -> Partial {
    Partial::ToolCall(call.complete(parse_tool_arguments(&call.raw_json)))
}

/// A thinking with Converse's `provider_info`.
fn thinking(message: Option<String>, partial: bool, info: Value) -> Thinking {
    let mut provider_info = Map::new();
    provider_info.insert(PROVIDER_KEY.into(), info);
    Thinking::new(message, partial, provider_info)
}

fn redacted(content: &Value) -> Partial {
    Partial::Thinking(thinking(
        None,
        false,
        json!({ "redacted": true, "redacted_content": content }),
    ))
}

#[derive(Default)]
pub struct ConverseMessageProcessor {
    output: OutputOptions,
    current_tool_call: Option<StreamedToolCall>,
    /// The reasoning streaming (`@thinking`), and its signature so far.
    thinking: Option<(String, String)>,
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
    pub fn new(output: OutputOptions) -> Self {
        ConverseMessageProcessor {
            output,
            ..Default::default()
        }
    }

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
                    result = self.current_tool_call.as_ref().map(to_tool_call);
                    self.current_tool_call = Some(StreamedToolCall::new(
                        ToolCall::new(str_of(tool.get("tool_use_id")), str_of(tool.get("name"))),
                        self.output.partial_tool_calls,
                    ));
                }
            }
            Some("content_block_delta") => {
                let delta = &parsed["delta"];
                if let Some(tool_use) = delta.get("tool_use") {
                    if let Some(call) = self.current_tool_call.as_mut() {
                        call.append(&str_of(tool_use.get("input")).unwrap_or_default());
                        result = call.progress();
                    }
                } else if let Some(reasoning) = delta.get("reasoning_content") {
                    if self.output.thinking {
                        result = self.reasoning_delta(reasoning);
                    }
                } else if let Some(text) = delta.get("text") {
                    let text = str_of(Some(text)).unwrap_or_default();
                    if !text.is_empty() {
                        result = Some(Partial::Text(text));
                    }
                }
            }
            Some("content_block_stop") => {
                if let Some((text, signature)) = self.thinking.take() {
                    result = Some(Partial::Thinking(thinking(
                        Some(text),
                        false,
                        json!({ "signature": signature, "redacted": false }),
                    )));
                } else if let Some(call) = self.current_tool_call.take() {
                    result = Some(to_tool_call(&call));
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

    /// A reasoning delta: redacted content, a piece of the signature or of
    /// the text.
    fn reasoning_delta(&mut self, reasoning: &Value) -> Option<Partial> {
        if let Some(content) = reasoning
            .get("redacted_content")
            .filter(|c| truthy(Some(c)))
        {
            return Some(redacted(content));
        }
        if let Some(signature) = str_of(reasoning.get("signature")) {
            if let Some((_, so_far)) = self.thinking.as_mut() {
                so_far.push_str(&signature);
            }
            return None;
        }
        let text = str_of(reasoning.get("text"))?;
        Some(Partial::Thinking(match self.thinking.as_mut() {
            Some((so_far, _)) => {
                so_far.push_str(&text);
                Thinking::new(Some(text), true, Map::new())
            }
            None => {
                self.thinking = Some((text.clone(), String::new()));
                thinking(
                    Some(text),
                    true,
                    json!({ "signature": "", "redacted": false }),
                )
            }
        }))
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
                let mut call =
                    ToolCall::new(str_of(tool.get("tool_use_id")), str_of(tool.get("name")));
                if let Some(input) = tool.get("input").filter(|i| !i.is_null()) {
                    call.parameters = parse_tool_arguments(&input.to_string());
                }
                result.push(Partial::ToolCall(call));
            } else if let Some(reasoning) = block
                .get("reasoning_content")
                .filter(|_| self.output.thinking)
            {
                let text = &reasoning["reasoning_text"];
                if truthy(reasoning.get("redacted_content")) {
                    result.push(redacted(&reasoning["redacted_content"]));
                } else if truthy(Some(text)) {
                    result.push(Partial::Thinking(thinking(
                        str_of(text.get("text")),
                        false,
                        json!({ "signature": text["signature"], "redacted": false }),
                    )));
                }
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
    fn reasoning_when_asked_for() {
        let delta =
            |rc: Value| json!({"type": "content_block_delta", "delta": {"reasoning_content": rc}});
        let events = [
            delta(json!({"text": "hm"})),
            delta(json!({"text": "m"})),
            delta(json!({"signature": "sig"})),
            json!({"type": "content_block_stop"}),
        ];
        let mut silent = ConverseMessageProcessor::default();
        assert!(
            events
                .iter()
                .all(|e| silent.process_streamed_message(e).is_none())
        );
        let mut p = ConverseMessageProcessor::new(OutputOptions {
            thinking: true,
            ..Default::default()
        });
        let out: Vec<Partial> = events
            .iter()
            .filter_map(|e| p.process_streamed_message(e))
            .collect();
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[2],
            Partial::Thinking(thinking(
                Some("hmm".into()),
                false,
                json!({"signature": "sig", "redacted": false})
            ))
        );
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
