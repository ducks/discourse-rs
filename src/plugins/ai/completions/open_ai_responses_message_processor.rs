//! `DiscourseAi::Completions::OpenAiResponsesMessageProcessor`
//! (open_ai_responses_message_processor.rb): a Responses API answer, whole
//! (its `output` items) or streamed event by event, as text, function
//! calls and, when the caller asks for it, thinking (the reasoning's
//! summary with what a later turn replays of it, and the web searches),
//! with its usage and stop reason.

use std::sync::{Arc, OnceLock};

use serde_json::{Map, Value, json};

use super::endpoints::OutputOptions;
use super::json_streaming_tracker::StreamedToolCall;
use super::open_ai_message_processor::rb_to_i;
use super::partials::{Partial, Thinking, ToolCall};
use super::tool_arguments;
use crate::AppError;

/// `PROVIDER_KEY`
pub const PROVIDER_KEY: &str = "open_ai_responses";

#[derive(Default)]
pub struct OpenAiResponsesMessageProcessor {
    output: OutputOptions,
    /// The function call streaming (`@tool`) and its arguments.
    tool: Option<StreamedToolCall>,
    /// `@reasoning_contexts`: each reasoning's summary so far, by its id.
    reasoning_contexts: Vec<(Value, String)>,
    /// `@pending_reasonings`: those still to learn their message's id.
    pending_reasonings: Vec<Arc<OnceLock<String>>>,
    has_first_summary_part: bool,
    /// `@response_output_items`
    output_items: Vec<Value>,
    emitted_output_items: bool,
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

/// The response an event carries, else the payload itself.
fn response_of(json: &Value) -> &Value {
    json.get("response")
        .filter(|r| !r.is_null())
        .unwrap_or(json)
}

impl OpenAiResponsesMessageProcessor {
    pub fn new(output: OutputOptions) -> Self {
        OpenAiResponsesMessageProcessor {
            output,
            ..Default::default()
        }
    }

    /// `output_limit_reached`
    pub fn output_limit_reached(&self) -> bool {
        self.stop_reason.as_deref() == Some("max_output_tokens")
    }

    /// `process_message(json)`: the response's output items in order.
    pub fn process_message(&mut self, json: &Value) -> Result<Vec<Partial>, AppError> {
        let mut result = Vec::new();
        let mut pending: Vec<Arc<OnceLock<String>>> = Vec::new();
        self.output_items = json["output"].as_array().cloned().unwrap_or_default();
        for item in json["output"].as_array().into_iter().flatten() {
            match item["type"].as_str() {
                Some("reasoning") if self.output.thinking => {
                    let summary: Vec<String> = item["summary"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|s| str_of(s.get("text")).unwrap_or_default())
                        .collect();
                    let (thinking, next) = reasoning_thinking(item, summary.join("\n\n"));
                    pending.push(next);
                    result.push(Partial::Thinking(thinking));
                }
                Some("function_call") => {
                    let mut tool = tool_from_item(item);
                    tool.parameters =
                        tool_arguments::parse(&str_of(item.get("arguments")).unwrap_or_default())?;
                    result.push(Partial::ToolCall(tool));
                }
                Some("web_search_call") if self.output.thinking => {
                    result.push(Partial::Thinking(Thinking::new(
                        Some(native_tool_summary(item)),
                        false,
                        self.output_items_info(),
                    )));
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
                    attach_message_id(&mut pending, &item["id"]);
                    result.push(Partial::Text(text));
                }
                _ => {}
            }
        }
        self.update_stop_reason(response_of(json));
        self.update_usage(json);
        Ok(result)
    }

    /// `process_streamed_message(json)`: one event's partial, when one is
    /// complete.
    pub fn process_streamed_message(&mut self, json: &Value) -> Option<Partial> {
        let mut rval = None;
        let item = &json["item"];
        match json["type"].as_str() {
            Some("response.output_text.delta") => {
                if let Some(delta) = str_of(json.get("delta")).filter(|d| !d.is_empty()) {
                    rval = Some(Partial::Text(delta));
                }
            }
            Some("response.reasoning_summary_part.added") if self.has_first_summary_part => {
                rval = self.partial_reasoning(json, "\n\n");
            }
            Some("response.reasoning_summary_text.delta") => {
                rval = self.partial_reasoning(json, "");
            }
            Some("response.reasoning_summary_part.done") => self.has_first_summary_part = true,
            Some("response.output_item.added") => {
                if item["type"] == "function_call" {
                    self.tool = Some(StreamedToolCall::new(
                        tool_from_item(item),
                        self.output.partial_tool_calls,
                    ));
                } else if item["type"] == "reasoning"
                    && self.output.thinking
                    && !self
                        .reasoning_contexts
                        .iter()
                        .any(|(id, _)| *id == item["id"])
                {
                    self.reasoning_contexts
                        .push((item["id"].clone(), String::new()));
                }
            }
            Some("response.function_call_arguments.delta") => {
                if let (Some(tool), Some(delta)) = (self.tool.as_mut(), str_of(json.get("delta"))) {
                    // Only told: the done event has them whole.
                    tool.track(&delta);
                    rval = tool.progress();
                }
            }
            Some("response.output_item.done") if item.is_object() => {
                self.output_items.push(item.clone());
                match item["type"].as_str() {
                    Some("function_call") => {
                        if let Some(tool) = self.tool.as_mut() {
                            tool.raw_json
                                .push_str(&str_of(item.get("arguments")).unwrap_or_default());
                        }
                        rval = self.finished_tool();
                    }
                    Some("reasoning") if self.output.thinking => {
                        return Some(self.finish_reasoning(item));
                    }
                    Some("web_search_call") if self.output.thinking => {
                        return Some(Partial::Thinking(Thinking::new(
                            Some(native_tool_summary(item)),
                            false,
                            Map::new(),
                        )));
                    }
                    Some("message") => attach_message_id(&mut self.pending_reasonings, &item["id"]),
                    _ => {}
                }
            }
            Some("response.completed") => {
                if let Some(output) = json["response"]["output"]
                    .as_array()
                    .filter(|o| !o.is_empty())
                {
                    self.output_items = output.clone();
                }
            }
            _ => {}
        }
        self.update_stop_reason(response_of(json));
        self.update_usage(json);
        rval
    }

    /// `finish`: a function call still open, completed, then the output
    /// items a later turn replays when a web search ran.
    pub fn finish(&mut self) -> Vec<Partial> {
        let mut result: Vec<Partial> = self.finished_tool().into_iter().collect();
        if self.output.thinking
            && !self.emitted_output_items
            && self
                .output_items
                .iter()
                .any(|i| i["type"] == "web_search_call")
        {
            self.emitted_output_items = true;
            result.push(Partial::Thinking(Thinking::new(
                None,
                false,
                self.output_items_info(),
            )));
        }
        result
    }

    /// `process_arguments`, then the call: arguments that do not parse
    /// leave it as it was.
    fn finished_tool(&mut self) -> Option<Partial> {
        let mut call = self.tool.take()?;
        if !call.raw_json.is_empty()
            && let Ok(parameters) = tool_arguments::parse(&call.raw_json)
        {
            call.tool.parameters = parameters;
            call.tool.partial = false;
        }
        Some(Partial::ToolCall(call.tool))
    }

    /// `build_partial_reasoning_delta(json, prefix:)`
    fn partial_reasoning(&mut self, json: &Value, prefix: &str) -> Option<Partial> {
        if !self.output.thinking {
            return None;
        }
        let mut delta = str_of(json.get("delta"));
        if let Some((_, summary)) = self
            .reasoning_contexts
            .iter_mut()
            .find(|(id, _)| *id == json["item_id"])
        {
            if !prefix.is_empty() {
                delta = Some(format!("{prefix}{}", delta.unwrap_or_default()));
            }
            summary.push_str(delta.as_deref().unwrap_or_default());
        }
        Some(Partial::Thinking(Thinking::new(delta, true, Map::new())))
    }

    /// `finalize_reasoning_context(item)`
    fn finish_reasoning(&mut self, item: &Value) -> Partial {
        let streamed = self
            .reasoning_contexts
            .iter()
            .position(|(id, _)| *id == item["id"])
            .map(|at| self.reasoning_contexts.remove(at).1)
            .filter(|s| !crate::ruby::is_blank(s));
        let summary =
            streamed.unwrap_or_else(|| str_of(item["summary"][0].get("text")).unwrap_or_default());
        let (thinking, next) = reasoning_thinking(item, summary);
        self.pending_reasonings.push(next);
        Partial::Thinking(thinking)
    }

    /// `response_output_items_provider_info`
    fn output_items_info(&self) -> Map<String, Value> {
        let mut info = Map::new();
        info.insert(
            PROVIDER_KEY.into(),
            json!({ "output_items": self.output_items }),
        );
        info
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

/// A function call item's ToolCall, its arguments still to read.
fn tool_from_item(item: &Value) -> ToolCall {
    ToolCall::new(str_of(item.get("call_id")), str_of(item.get("name"))).with_provider_data(
        PROVIDER_KEY,
        json!({ "id": item["id"], "call_id": item["call_id"] }),
    )
}

/// `build_thinking_from_reasoning(item)`, with where its message's id goes
/// once known.
fn reasoning_thinking(item: &Value, summary: String) -> (Thinking, Arc<OnceLock<String>>) {
    let mut data = Map::new();
    for (key, value) in [
        ("reasoning_id", &item["id"]),
        ("encrypted_content", &item["encrypted_content"]),
    ] {
        if !value.is_null() {
            data.insert(key.into(), value.clone());
        }
    }
    let mut info = Map::new();
    info.insert(PROVIDER_KEY.into(), Value::Object(data));
    let next = Arc::new(OnceLock::new());
    let mut thinking = Thinking::new(Some(summary), false, info);
    thinking.next_message_id = Some(next.clone());
    (thinking, next)
}

/// `attach_message_id_to_reasonings(queue, message_id)`
fn attach_message_id(pending: &mut Vec<Arc<OnceLock<String>>>, id: &Value) {
    let Some(id) = str_of(Some(id)).filter(|id| !crate::ruby::is_blank(id)) else {
        return;
    };
    for next in pending.drain(..) {
        // Each is queued once, so none is set yet.
        let _ = next.set(id.clone());
    }
}

/// `native_tool_summary(item)`
fn native_tool_summary(item: &Value) -> String {
    let action = &item["action"];
    let first = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| str_of(action.get(k)))
            .filter(|s| !crate::ruby::is_blank(s))
    };
    let with = |label: &str, target: Option<String>| match target {
        Some(t) => format!("{label}: {t}"),
        None => label.to_string(),
    };
    match action["type"].as_str() {
        Some("search") => {
            let list = |v: &Value| -> Vec<String> {
                match v {
                    Value::Array(a) => a
                        .iter()
                        .map(|q| str_of(Some(q)).unwrap_or_default())
                        .collect(),
                    v => str_of(Some(v)).into_iter().collect(),
                }
            };
            let mut queries = list(&action["queries"]);
            if queries.is_empty() {
                queries = list(&action["query"]);
            }
            with(
                "Web search",
                (!queries.is_empty()).then(|| queries.join(", ")),
            )
        }
        Some("open_page") => with("Web fetch", first(&["url", "page_url", "title"])),
        Some("find_in_page") => with("Web page search", first(&["pattern", "query"])),
        _ => "Used native web tool".into(),
    }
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
        })).unwrap();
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

    #[test]
    fn reasoning_and_web_searches_when_asked_for() {
        let mut p = OpenAiResponsesMessageProcessor::new(OutputOptions {
            thinking: true,
            partial_tool_calls: true,
        });
        let mut out = Vec::new();
        for event in [
            json!({"type": "response.output_item.added", "item": {"type": "reasoning", "id": "rs_1"}}),
            json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "delta": "one"}),
            json!({"type": "response.reasoning_summary_part.done", "item_id": "rs_1"}),
            json!({"type": "response.reasoning_summary_part.added", "item_id": "rs_1"}),
            json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "delta": "two"}),
            json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "enc"}}),
            json!({"type": "response.output_item.done", "item": {"type": "web_search_call", "id": "ws_1",
                "action": {"type": "search", "query": "ruby"}}}),
            json!({"type": "response.output_item.done", "item": {"type": "message", "id": "msg_1"}}),
            json!({"type": "response.output_item.added", "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "calc"}}),
            json!({"type": "response.function_call_arguments.delta", "delta": "{\"x\": \"a"}),
            json!({"type": "response.output_item.done", "item": {"type": "function_call", "arguments": "{\"x\": \"ab\"}"}}),
        ] {
            out.extend(p.process_streamed_message(&event));
        }
        out.extend(p.finish());
        let thinking = |i: usize| match &out[i] {
            Partial::Thinking(t) => t,
            other => panic!("a thinking: {other:?}"),
        };
        assert_eq!(out.len(), 8, "{out:?}");
        assert_eq!(thinking(3).message.as_deref(), Some("one\n\ntwo"));
        assert_eq!(
            json!(thinking(3).full_provider_info()),
            json!({"open_ai_responses": {"reasoning_id": "rs_1", "encrypted_content": "enc", "next_message_id": "msg_1"}})
        );
        assert_eq!(thinking(4).message.as_deref(), Some("Web search: ruby"));
        assert!(matches!(&out[5], Partial::ToolCall(t) if t.partial && t.parameters["x"] == "a"));
        assert!(matches!(&out[6], Partial::ToolCall(t) if !t.partial
            && t.parameters["x"] == "ab"
            && t.provider_data["open_ai_responses"]["id"] == "fc_1"));
        assert_eq!(
            thinking(7).provider_info["open_ai_responses"]["output_items"][1]["id"],
            "ws_1"
        );
    }
}
