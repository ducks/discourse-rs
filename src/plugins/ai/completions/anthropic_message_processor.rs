//! `DiscourseAi::Completions::AnthropicMessageProcessor`
//! (anthropic_message_processor.rb): a Messages API response, whole or as
//! its stream of content block events, as text, tool calls and (when the
//! caller asks for it) thinking, with the usage and stop reason.
//!
//! As in Rails, the content blocks are kept as they arrive so a response
//! that used a server tool (web search, web fetch) can be replayed with
//! its blocks.

use serde_json::{Map, Value, json};

use super::endpoints::OutputOptions;
use super::json_streaming_tracker::StreamedToolCall;
use super::open_ai_message_processor::truthy;
use super::partials::{Partial, Thinking, ToolCall};
use super::tool_arguments;
use crate::AppError;

/// `PROVIDER_KEY`
pub const PROVIDER_KEY: &str = "anthropic";

/// `to_tool_call`: Rails does not rescue unparseable arguments here.
fn to_tool_call(call: &StreamedToolCall) -> Result<ToolCall, AppError> {
    Ok(call.complete(tool_arguments::parse(&call.raw_json)?))
}

/// A server tool use being streamed (`@current_server_tool_use`).
struct ServerToolUse {
    name: Option<String>,
    raw_json: String,
    /// Its block, in `blocks`.
    block: usize,
}

#[derive(Default)]
pub struct AnthropicMessageProcessor {
    output_thinking: bool,
    partial_tool_calls: bool,
    current_tool_call: Option<StreamedToolCall>,
    current_server_tool_use: Option<ServerToolUse>,
    /// `@anthropic_content_blocks`, and the ones being written.
    blocks: Vec<Value>,
    current_block: Option<usize>,
    current_thinking_block: Option<usize>,
    thinking: Option<Thinking>,
    emitted_content_blocks: bool,
    pub input_tokens: Option<Value>,
    pub output_tokens: Option<Value>,
    pub cache_creation_input_tokens: Option<Value>,
    pub cache_read_input_tokens: Option<Value>,
    pub stop_reason: Option<String>,
}

fn s(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => other.to_string(),
    }
}

fn info(pairs: Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(PROVIDER_KEY.into(), pairs);
    m
}

impl AnthropicMessageProcessor {
    pub fn new(output: OutputOptions) -> Self {
        AnthropicMessageProcessor {
            output_thinking: output.thinking,
            partial_tool_calls: output.partial_tool_calls,
            ..Default::default()
        }
    }

    /// `output_limit_reached`
    pub fn output_limit_reached(&self) -> bool {
        self.stop_reason.as_deref() == Some("max_tokens")
    }

    /// `finish`: the content blocks as thinking, when a server tool ran.
    pub fn finish(&mut self) -> Vec<Partial> {
        if !self.output_thinking {
            return Vec::new();
        }
        self.content_blocks_thinking()
            .map(Partial::Thinking)
            .into_iter()
            .collect()
    }

    /// `process_streamed_message(parsed)`: one event's partial, if any.
    pub fn process_streamed_message(
        &mut self,
        parsed: &Value,
    ) -> Result<Option<Partial>, AppError> {
        let kind = parsed["type"].as_str().unwrap_or("");
        let block_type = parsed["content_block"]["type"].as_str();
        let delta_type = parsed["delta"]["type"].as_str();
        let mut result = None;
        if kind == "content_block_start" && block_type == Some("tool_use") {
            let name = parsed["content_block"]["name"].as_str().map(str::to_string);
            let id = parsed["content_block"]["id"].as_str().map(str::to_string);
            if let Some(current) = &self.current_tool_call {
                result = Some(Partial::ToolCall(to_tool_call(current)?));
            }
            if name.is_some() {
                self.current_tool_call = Some(StreamedToolCall::new(
                    ToolCall::new(id, name),
                    self.partial_tool_calls,
                ));
            }
        } else if kind == "content_block_start" && block_type == Some("text") {
            self.start_text_block(&s(parsed["content_block"].get("text")));
        } else if kind == "content_block_start" && block_type == Some("server_tool_use") {
            let mut block = parsed["content_block"].clone();
            if !truthy(block.get("input")) {
                block["input"] = json!({});
            }
            // `block[:input].presence&.to_json.to_s`
            let raw_json = match &block["input"] {
                Value::Object(m) if m.is_empty() => String::new(),
                v => v.to_string(),
            };
            self.blocks.push(block);
            self.current_block = Some(self.blocks.len() - 1);
            self.current_server_tool_use = Some(ServerToolUse {
                name: parsed["content_block"]["name"].as_str().map(str::to_string),
                raw_json,
                block: self.blocks.len() - 1,
            });
        } else if kind == "content_block_start"
            && server_tool_result_block(&parsed["content_block"])
        {
            self.blocks.push(parsed["content_block"].clone());
            self.current_block = Some(self.blocks.len() - 1);
        } else if kind == "content_block_start" && block_type == Some("redacted_thinking") {
            let data = parsed["content_block"]["data"].clone();
            self.blocks
                .push(json!({ "type": "redacted_thinking", "data": data }));
            self.current_block = Some(self.blocks.len() - 1);
            if self.output_thinking {
                result = Some(Partial::Thinking(Thinking::new(
                    None,
                    false,
                    info(json!({ "redacted_signature": data, "redacted": true })),
                )));
            }
        } else if kind == "content_block_start" && block_type == Some("thinking") {
            let thinking = s(parsed["content_block"].get("thinking"));
            self.blocks
                .push(json!({ "type": "thinking", "thinking": thinking, "signature": "" }));
            self.current_thinking_block = Some(self.blocks.len() - 1);
            self.current_block = self.current_thinking_block;
            if self.output_thinking {
                let t = Thinking::new(
                    Some(thinking),
                    true,
                    info(json!({ "signature": "", "redacted": false })),
                );
                result = Some(Partial::Thinking(t.clone()));
                self.thinking = Some(t);
            }
        } else if kind == "content_block_delta" && delta_type == Some("thinking_delta") {
            let delta = s(parsed["delta"].get("thinking"));
            if let Some(i) = self.current_thinking_block {
                append_str(&mut self.blocks[i]["thinking"], &delta);
            }
            if self.output_thinking {
                if let Some(t) = &mut self.thinking {
                    t.message.get_or_insert_with(String::new).push_str(&delta);
                }
                result = Some(Partial::Thinking(Thinking::new(
                    Some(delta),
                    true,
                    Map::new(),
                )));
            }
        } else if kind == "content_block_delta" && delta_type == Some("signature_delta") {
            let signature = s(parsed["delta"].get("signature"));
            if let Some(i) = self.current_thinking_block {
                append_str(&mut self.blocks[i]["signature"], &signature);
            }
            if self.output_thinking
                && let Some(t) = &mut self.thinking
            {
                let entry = t
                    .provider_info
                    .entry(PROVIDER_KEY)
                    .or_insert_with(|| json!({ "signature": "", "redacted": false }));
                if !truthy(entry.get("signature")) {
                    entry["signature"] = json!("");
                }
                append_str(&mut entry["signature"], &signature);
            }
        } else if kind == "content_block_delta" && delta_type == Some("citations_delta") {
            self.append_citation(&parsed["delta"]["citation"]);
        } else if kind == "content_block_stop" && self.thinking.is_some() {
            let mut t = self.thinking.take().expect("thinking");
            t.partial = false;
            result = Some(Partial::Thinking(t));
            self.current_thinking_block = None;
        } else if kind == "content_block_start" || kind == "content_block_delta" {
            if let Some(server) = &mut self.current_server_tool_use {
                server
                    .raw_json
                    .push_str(&s(parsed["delta"].get("partial_json")));
            } else if let Some(call) = &mut self.current_tool_call {
                call.append(&s(parsed["delta"].get("partial_json")));
                result = call.progress();
            } else {
                let text = s(parsed["delta"].get("text"));
                self.append_text(&text);
                if !text.is_empty() {
                    result = Some(Partial::Text(text));
                }
            }
        } else if kind == "content_block_stop" {
            if let Some(server) = self.current_server_tool_use.take() {
                let input = parse_server_tool_input(&server.raw_json);
                self.blocks[server.block]["input"] = input.clone();
                if self.output_thinking {
                    result = Some(Partial::Thinking(Thinking::new(
                        Some(native_tool_summary(server.name.as_deref(), &input)),
                        false,
                        Map::new(),
                    )));
                }
            } else if let Some(call) = self.current_tool_call.take() {
                result = Some(Partial::ToolCall(to_tool_call(&call)?));
            } else if self.current_thinking_block.is_some() {
                self.current_thinking_block = None;
            }
        } else if kind == "message_start" {
            let usage = &parsed["message"]["usage"];
            self.input_tokens = usage.get("input_tokens").cloned();
            self.cache_creation_input_tokens = usage.get("cache_creation_input_tokens").cloned();
            self.cache_read_input_tokens = usage.get("cache_read_input_tokens").cloned();
        } else if kind == "message_delta" {
            if let Some(reason) = parsed["delta"]["stop_reason"].as_str() {
                self.stop_reason = Some(reason.to_string());
            }
            // `delta.usage.to_h.compact.merge(usage.to_h.compact)`
            let mut usage = Map::new();
            for source in [&parsed["delta"]["usage"], &parsed["usage"]] {
                for (k, v) in source.as_object().into_iter().flatten() {
                    if !v.is_null() {
                        usage.insert(k.clone(), v.clone());
                    }
                }
            }
            if let Some(v) = usage.get("input_tokens") {
                self.input_tokens = Some(v.clone());
            }
            if let Some(v) = usage.get("cache_creation_input_tokens") {
                self.cache_creation_input_tokens = Some(v.clone());
            }
            if let Some(v) = usage.get("cache_read_input_tokens") {
                self.cache_read_input_tokens = Some(v.clone());
            }
            if let Some(v) = usage.get("output_tokens") {
                self.output_tokens = Some(v.clone());
            }
        } else if kind == "message_stop" {
            if self.output_thinking {
                result = self.content_blocks_thinking().map(Partial::Thinking);
            }
            if let Some(stats) = parsed.get("amazon-bedrock-invocationMetrics") {
                if truthy(stats.get("inputTokenCount")) {
                    self.input_tokens = stats.get("inputTokenCount").cloned();
                }
                if truthy(stats.get("outputTokenCount")) {
                    self.output_tokens = stats.get("outputTokenCount").cloned();
                }
            }
        }
        Ok(result)
    }

    /// `process_message(payload)`: a whole response's partials.
    pub fn process_message(&mut self, parsed: &Value) -> Result<Vec<Partial>, AppError> {
        self.stop_reason = parsed["stop_reason"].as_str().map(str::to_string);
        let mut result = Vec::new();
        match parsed.get("content") {
            Some(Value::Array(content)) => {
                self.blocks = content.clone();
                for data in content {
                    match data["type"].as_str() {
                        Some("tool_use") => {
                            let mut tool = ToolCall::new(
                                data["id"].as_str().map(str::to_string),
                                data["name"].as_str().map(str::to_string),
                            );
                            tool.parameters = tool_arguments::parse(&data["input"].to_string())?;
                            result.push(Partial::ToolCall(tool));
                        }
                        Some("server_tool_use") => {
                            if self.output_thinking {
                                let input = match &data["input"] {
                                    Value::Object(_) => data["input"].clone(),
                                    _ => json!({}),
                                };
                                result.push(Partial::Thinking(Thinking::new(
                                    Some(native_tool_summary(data["name"].as_str(), &input)),
                                    false,
                                    self.content_blocks_info(),
                                )));
                            }
                        }
                        Some("thinking") => {
                            if self.output_thinking {
                                result.push(Partial::Thinking(Thinking::new(
                                    data["thinking"].as_str().map(str::to_string),
                                    false,
                                    info(json!({ "signature": data["signature"], "redacted": false })),
                                )));
                            }
                        }
                        Some("redacted_thinking") => {
                            if self.output_thinking {
                                result.push(Partial::Thinking(Thinking::new(
                                    None,
                                    false,
                                    info(json!({ "redacted_signature": data["data"], "redacted": true })),
                                )));
                            }
                        }
                        _ => {
                            if let Some(text) = data.get("text").filter(|t| !t.is_null()) {
                                result.push(Partial::Text(s(Some(text))));
                            }
                        }
                    }
                }
            }
            // Rails' result is then "" and the endpoint cannot iterate it.
            _ => {
                return Err(crate::Unsupported("an Anthropic response without content").into());
            }
        }
        if let Some(usage) = parsed.get("usage").filter(|u| truthy(Some(u))) {
            self.input_tokens = usage.get("input_tokens").cloned();
            self.output_tokens = usage.get("output_tokens").cloned();
            self.cache_creation_input_tokens = usage.get("cache_creation_input_tokens").cloned();
            self.cache_read_input_tokens = usage.get("cache_read_input_tokens").cloned();
        }
        Ok(result)
    }

    fn content_blocks_info(&self) -> Map<String, Value> {
        info(json!({ "content_blocks": self.blocks }))
    }

    /// `build_anthropic_content_blocks_thinking`: once, when a server
    /// tool's blocks are among them.
    fn content_blocks_thinking(&mut self) -> Option<Thinking> {
        if self.blocks.is_empty() || self.emitted_content_blocks {
            return None;
        }
        if !self.blocks.iter().any(server_tool_block) {
            return None;
        }
        self.emitted_content_blocks = true;
        Some(Thinking::new(None, false, self.content_blocks_info()))
    }

    fn start_text_block(&mut self, text: &str) {
        self.blocks.push(json!({ "type": "text", "text": text }));
        self.current_block = Some(self.blocks.len() - 1);
    }

    fn current_is_text(&self) -> bool {
        self.current_block
            .is_some_and(|i| self.blocks[i]["type"].as_str() == Some("text"))
    }

    fn append_text(&mut self, text: &str) {
        if crate::ruby::is_blank(text) {
            return;
        }
        if !self.current_is_text() {
            self.start_text_block("");
        }
        let i = self.current_block.expect("a text block");
        append_str(&mut self.blocks[i]["text"], text);
    }

    fn append_citation(&mut self, citation: &Value) {
        if !truthy(Some(citation)) || citation.as_object().is_some_and(Map::is_empty) {
            return;
        }
        if !self.current_is_text() {
            self.start_text_block("");
        }
        let i = self.current_block.expect("a text block");
        let block = &mut self.blocks[i];
        if !block["citations"].is_array() {
            block["citations"] = json!([]);
        }
        if let Some(list) = block["citations"].as_array_mut() {
            list.push(citation.clone());
        }
    }
}

fn append_str(target: &mut Value, more: &str) {
    let mut current = match target {
        Value::String(s) => std::mem::take(s),
        _ => String::new(),
    };
    current.push_str(more);
    *target = Value::String(current);
}

fn server_tool_result_block(block: &Value) -> bool {
    matches!(
        block["type"].as_str(),
        Some("web_search_tool_result" | "web_fetch_tool_result")
    )
}

fn server_tool_block(block: &Value) -> bool {
    block["type"].as_str() == Some("server_tool_use") || server_tool_result_block(block)
}

/// `parse_server_tool_input`: `{}` when blank or not JSON.
fn parse_server_tool_input(raw: &str) -> Value {
    if crate::ruby::is_blank(raw) {
        return json!({});
    }
    serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
}

/// `native_tool_summary`
fn native_tool_summary(name: Option<&str>, input: &Value) -> String {
    let present = |v: &Value| {
        v.as_str()
            .filter(|s| !crate::ruby::is_blank(s))
            .map(str::to_string)
    };
    match name.unwrap_or("") {
        "web_search" => match present(&input["query"]) {
            Some(q) => format!("Web search: {q}"),
            None => "Web search".into(),
        },
        "web_fetch" => match present(&input["url"]) {
            Some(u) => format!("Web fetch: {u}"),
            None => "Web fetch".into(),
        },
        "" => "Used native tool: unknown".into(),
        other => format!("Used native tool: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(p: &mut AnthropicMessageProcessor, events: &[Value]) -> Vec<Partial> {
        events
            .iter()
            .filter_map(|e| p.process_streamed_message(e).unwrap())
            .collect()
    }

    #[test]
    fn streamed_text_thinking_and_tool_calls() {
        let mut p = AnthropicMessageProcessor::new(OutputOptions {
            thinking: true,
            partial_tool_calls: true,
        });
        let out = stream(
            &mut p,
            &[
                json!({"type": "message_start", "message": {"usage": {"input_tokens": 12}}}),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hmm"}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "2"}}),
                json!({"type": "content_block_stop", "index": 1}),
                json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "t1", "name": "calc", "input": {}}}),
                json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"x\": 1}"}}),
                json!({"type": "content_block_stop", "index": 2}),
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 7}}),
                json!({"type": "message_stop"}),
            ],
        );
        assert_eq!(out.len(), 6, "{out:?}");
        let Partial::Thinking(done) = &out[2] else {
            panic!("thinking")
        };
        assert_eq!(done.message.as_deref(), Some("hmm"));
        assert_eq!(done.provider_info["anthropic"]["signature"], "sig");
        assert_eq!(out[3], Partial::Text("2".into()));
        assert!(matches!(&out[4], Partial::ToolCall(t) if t.partial && t.parameters["x"] == 1));
        let Partial::ToolCall(t) = &out[5] else {
            panic!("tool call")
        };
        assert_eq!(t.parameters["x"], 1);
        assert_eq!(p.input_tokens, Some(json!(12)));
        assert_eq!(p.output_tokens, Some(json!(7)));
        assert_eq!(p.stop_reason.as_deref(), Some("tool_use"));
    }

    #[test]
    fn thinking_is_dropped_unless_asked_for() {
        let mut p = AnthropicMessageProcessor::new(OutputOptions::default());
        let out = p
            .process_message(&json!({
                "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "s"},
                    {"type": "text", "text": "2"}
                ],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 2}
            }))
            .unwrap();
        assert_eq!(out, vec![Partial::Text("2".into())]);
        assert_eq!(p.output_tokens, Some(json!(2)));
    }
}
