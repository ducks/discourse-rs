//! `DiscourseAi::Completions::GeminiInteractionsMessageProcessor`
//! (gemini_interactions_message_processor.rb): an Interactions API answer,
//! whole (its `steps`) or streamed (`step.start`, `step.delta`,
//! `step.stop` events), as text and function calls, with its usage.
//!
//! Steps that are not output (thoughts with their signatures, Google
//! Search and the other server-side tools) are kept and yielded as a
//! Thinking without a message whose provider info carries them, since a
//! later turn must replay them; Rails yields it whether or not thinking
//! output was asked for. Thought summaries and the server-side tools'
//! steps as text are thinking output, which only the AI bot asks for
//! (ROADMAP 202b4), as are partial tool calls. Images, audio, video and
//! documents in an answer are refused.

use serde_json::{Map, Value, json};

use super::open_ai_message_processor::{parse_tool_arguments, rb_to_i};
use super::partials::{Partial, Thinking, ToolCall};
use crate::{AppError, Unsupported};

/// `PROVIDER_KEY`
const PROVIDER_KEY: &str = "gemini_interactions";
/// `NATIVE_CALL_TYPES` and `NATIVE_RESULT_TYPES`
const NATIVE_TYPES: [&str; 10] = [
    "code_execution_call",
    "file_search_call",
    "google_maps_call",
    "google_search_call",
    "url_context_call",
    "code_execution_result",
    "file_search_result",
    "google_maps_result",
    "google_search_result",
    "url_context_result",
];

#[derive(Default)]
pub struct GeminiInteractionsMessageProcessor {
    pending_steps: Vec<Value>,
    current_step: Option<Map<String, Value>>,
    tool_arguments: String,
    /// `@emitted_google_maps_citations`
    citations: Vec<(String, String)>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
}

fn present(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !crate::ruby::is_blank(s),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

/// `Hash#deep_merge`: nested hashes merged, anything else replaced.
fn deep_merge(into: &mut Map<String, Value>, from: &Map<String, Value>) {
    for (k, v) in from {
        match (into.get_mut(k), v) {
            (Some(Value::Object(a)), Value::Object(b)) => deep_merge(a, b),
            _ => {
                into.insert(k.clone(), v.clone());
            }
        }
    }
}

impl GeminiInteractionsMessageProcessor {
    /// `process_message(payload)`: every step, the usage, then the steps
    /// kept for replay.
    pub fn process_message(&mut self, payload: &Value) -> Result<Vec<Partial>, AppError> {
        let mut result = Vec::new();
        for step in payload["steps"].as_array().into_iter().flatten() {
            result.extend(self.process_complete_step(step)?);
        }
        self.update_usage(&payload["usage"]);
        result.extend(self.flush_pending_steps());
        Ok(result)
    }

    /// `process_streamed_message(event)`
    pub fn process_streamed_message(&mut self, event: &Value) -> Result<Vec<Partial>, AppError> {
        let mut result = Vec::new();
        match event["event_type"].as_str() {
            Some("step.start") => self.start_step(&event["step"]),
            Some("step.delta") => result.extend(self.process_delta(&event["delta"])?),
            Some("step.stop") => result.extend(self.finish_current_step(Some(&event["step"]))),
            _ => {}
        }
        let usage = match &event["interaction"]["usage"] {
            Value::Null => &event["metadata"]["total_usage"],
            u => u,
        };
        self.update_usage(usage);
        Ok(result)
    }

    /// `finish`: the open step closed, then the steps kept for replay.
    pub fn finish(&mut self) -> Vec<Partial> {
        let mut result = self.finish_current_step(None);
        result.extend(self.flush_pending_steps());
        result
    }

    fn process_complete_step(&mut self, step: &Value) -> Result<Vec<Partial>, AppError> {
        let kind = step["type"].as_str().unwrap_or_default();
        Ok(match kind {
            "thought" => {
                self.pending_steps.push(step.clone());
                Vec::new()
            }
            "function_call" => {
                let mut steps = std::mem::take(&mut self.pending_steps);
                steps.push(step.clone());
                vec![tool_call_from_step(step, &step["arguments"])]
            }
            "model_output" => self.decode_model_output(&step["content"])?,
            k if NATIVE_TYPES.contains(&k) => {
                self.pending_steps.push(step.clone());
                Vec::new()
            }
            _ => {
                if present(&step["type"]) {
                    self.pending_steps.push(step.clone());
                }
                Vec::new()
            }
        })
    }

    /// `start_step(step)`
    fn start_step(&mut self, step: &Value) {
        let mut current = step.as_object().cloned().unwrap_or_default();
        if current.get("type").and_then(Value::as_str) == Some("model_output") {
            current.insert("content".into(), json!([]));
        }
        if current.get("type").and_then(Value::as_str) == Some("function_call") {
            self.tool_arguments = match current.get("arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(v) if present(v) => v.to_string(),
                _ => String::new(),
            };
        }
        self.current_step = Some(current);
    }

    /// `process_delta(delta)`
    fn process_delta(&mut self, delta: &Value) -> Result<Vec<Partial>, AppError> {
        let kind = delta["type"].as_str().unwrap_or_default();
        Ok(match kind {
            "text" => {
                self.append_content_delta(delta);
                let mut out = Vec::new();
                if let Some(text) = delta["text"].as_str().filter(|t| !crate::ruby::is_blank(t)) {
                    out.push(Partial::Text(text.to_string()));
                }
                out.extend(
                    self.google_maps_attribution(std::slice::from_ref(delta))
                        .map(Partial::Text),
                );
                out
            }
            "image" | "audio" | "video" | "document" => {
                return Err(Unsupported("media in a Gemini Interactions answer (uploads)").into());
            }
            "thought_signature" => {
                if let Some(step) = self.current_step.as_mut() {
                    step.insert("signature".into(), delta["signature"].clone());
                }
                Vec::new()
            }
            "thought_summary" => {
                self.append_thought_summary(&delta["content"]);
                Vec::new()
            }
            "arguments" | "arguments_delta" => {
                let arguments = match &delta["arguments"] {
                    Value::Null => &delta["partial_arguments"],
                    a => a,
                };
                match arguments {
                    Value::Null => {}
                    Value::String(s) => self.tool_arguments.push_str(s),
                    other => self.tool_arguments.push_str(&other.to_string()),
                }
                Vec::new()
            }
            k if NATIVE_TYPES.contains(&k) => {
                if let (Some(step), Some(d)) = (self.current_step.as_mut(), delta.as_object()) {
                    deep_merge(step, d);
                }
                Vec::new()
            }
            _ => Vec::new(),
        })
    }

    /// `append_content_delta`: consecutive text deltas joined.
    fn append_content_delta(&mut self, delta: &Value) {
        let Some(step) = self.current_step.as_mut() else {
            return;
        };
        let mut content = delta.as_object().cloned().unwrap_or_default();
        let kind = content.shift_remove("type").unwrap_or(Value::Null);
        content.insert("type".into(), kind);
        let list = step.entry("content").or_insert_with(|| json!([]));
        if !list.is_array() {
            *list = json!([]);
        }
        let Some(list) = list.as_array_mut() else {
            return;
        };
        if content.get("type").and_then(Value::as_str) == Some("text")
            && let Some(last) = list.last_mut()
            && last["type"] == "text"
        {
            let joined = format!(
                "{}{}",
                last["text"].as_str().unwrap_or_default(),
                content
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            );
            last["text"] = json!(joined);
        } else {
            list.push(Value::Object(content));
        }
    }

    /// `append_thought_summary`: consecutive text summaries joined.
    fn append_thought_summary(&mut self, content: &Value) {
        let Some(step) = self.current_step.as_mut() else {
            return;
        };
        if !present(content) {
            return;
        }
        let list = step.entry("summary").or_insert_with(|| json!([]));
        let Some(list) = list.as_array_mut() else {
            return;
        };
        let is_text = |c: &Value| present(c) && (!present(&c["type"]) || c["type"] == "text");
        if is_text(content)
            && let Some(last) = list.last_mut()
            && is_text(last)
        {
            let joined = format!(
                "{}{}",
                last["text"].as_str().unwrap_or_default(),
                content["text"].as_str().unwrap_or_default()
            );
            last["text"] = json!(joined);
        } else {
            list.push(content.clone());
        }
    }

    /// `finish_current_step(final_step)`
    fn finish_current_step(&mut self, final_step: Option<&Value>) -> Vec<Partial> {
        let final_present = final_step.is_some_and(present);
        let current_present = self.current_step.as_ref().is_some_and(|s| !s.is_empty());
        if !current_present && !final_present {
            return Vec::new();
        }
        let mut step = self.current_step.take().unwrap_or_default();
        if let Some(Value::Object(f)) = final_step.filter(|_| final_present) {
            deep_merge(&mut step, f);
        }
        let kind = step
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut result = Vec::new();
        match kind.as_str() {
            "thought" => self.pending_steps.push(Value::Object(step)),
            "function_call" => {
                // `parsed_tool_arguments`
                let arguments = if crate::ruby::is_blank(&self.tool_arguments) {
                    match step.get("arguments") {
                        Some(a) if !a.is_null() => a.clone(),
                        _ => json!({}),
                    }
                } else {
                    Value::Object(parse_tool_arguments(&self.tool_arguments))
                };
                step.insert("arguments".into(), arguments.clone());
                self.pending_steps.clear();
                result.push(tool_call_from_step(&Value::Object(step), &arguments));
            }
            "model_output" => {
                let content: Vec<Value> = step
                    .get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                result.extend(self.google_maps_attribution(&content).map(Partial::Text));
            }
            k if NATIVE_TYPES.contains(&k) => self.pending_steps.push(Value::Object(step)),
            "" => {}
            _ => self.pending_steps.push(Value::Object(step)),
        }
        self.tool_arguments.clear();
        result
    }

    /// `decode_model_output(content)`: its text, with Google Maps'
    /// attribution after the last of it.
    fn decode_model_output(&mut self, content: &Value) -> Result<Vec<Partial>, AppError> {
        let items: Vec<Value> = match content {
            Value::Array(a) => a.clone(),
            Value::Null => Vec::new(),
            other => vec![other.clone()],
        };
        let mut outputs = Vec::new();
        for item in &items {
            match item["type"].as_str() {
                Some("text") => {
                    if let Some(t) = item.get("text").filter(|t| !t.is_null()) {
                        outputs.push(Partial::Text(match t {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        }));
                    }
                }
                Some("image") => {
                    return Err(Unsupported("images in a Gemini Interactions answer").into());
                }
                _ => {}
            }
        }
        if let Some(attribution) = self.google_maps_attribution(&items) {
            let last_text = outputs.iter().rposition(|o| matches!(o, Partial::Text(_)));
            match last_text {
                Some(i) => {
                    if let Partial::Text(s) = &mut outputs[i] {
                        s.push_str(&attribution);
                    }
                }
                None => outputs.push(Partial::Text(attribution)),
            }
        }
        Ok(outputs)
    }

    /// `google_maps_attribution_outputs`: each new place citation as a
    /// Markdown link.
    fn google_maps_attribution(&mut self, content: &[Value]) -> Option<String> {
        let mut links = Vec::new();
        for item in content {
            for annotation in item["annotations"].as_array().into_iter().flatten() {
                if annotation["type"] != "place_citation" {
                    continue;
                }
                let name = annotation["name"].as_str().unwrap_or_default().to_string();
                let url = annotation["url"].as_str().unwrap_or_default().to_string();
                if crate::ruby::is_blank(&name) || !url.starts_with("https://") {
                    continue;
                }
                let key = (name.clone(), url.clone());
                if self.citations.contains(&key) {
                    continue;
                }
                self.citations.push(key);
                let escaped: String = name
                    .chars()
                    .flat_map(|c| match c {
                        '\\' | '[' | ']' => vec!['\\', c],
                        c => vec![c],
                    })
                    .collect();
                links.push(format!("[{escaped}]({url})"));
            }
        }
        (!links.is_empty()).then(|| format!("\n\nGoogle Maps: {}", links.join(", ")))
    }

    /// `flush_pending_steps`: the kept steps as a Thinking to replay.
    fn flush_pending_steps(&mut self) -> Vec<Partial> {
        let steps = std::mem::take(&mut self.pending_steps);
        if steps.is_empty() {
            return Vec::new();
        }
        let mut info = Map::new();
        info.insert(PROVIDER_KEY.into(), json!({ "steps": steps }));
        vec![Partial::Thinking(Thinking::new(None, false, info))]
    }

    /// `update_usage(usage)`: thought and tool use tokens count as output.
    fn update_usage(&mut self, usage: &Value) {
        let Some(usage) = usage.as_object().filter(|u| !u.is_empty()) else {
            return;
        };
        if usage.contains_key("total_thought_tokens") {
            self.reasoning_tokens = usage["total_thought_tokens"].as_i64();
        }
        let cached = rb_to_i(usage.get("total_cached_tokens"));
        self.prompt_tokens = Some((rb_to_i(usage.get("total_input_tokens")) - cached).max(0));
        self.cache_read_tokens = Some(cached);
        self.completion_tokens = Some(
            rb_to_i(usage.get("total_output_tokens"))
                + rb_to_i(usage.get("total_thought_tokens"))
                + rb_to_i(usage.get("total_tool_use_tokens")),
        );
    }
}

/// `tool_call_from_step`: its replay steps travel as provider data, which
/// tool calls here do not carry yet (they come with the AI bot's tools).
fn tool_call_from_step(step: &Value, arguments: &Value) -> Partial {
    let str_of = |v: &Value| match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    };
    let mut tool = ToolCall::new(str_of(&step["id"]), str_of(&step["name"]));
    tool.parameters = arguments.as_object().cloned().unwrap_or_default();
    Partial::ToolCall(tool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_interaction_keeps_its_thought_for_replay() {
        let mut p = GeminiInteractionsMessageProcessor::default();
        let out = p
            .process_message(&json!({
                "status": "completed",
                "steps": [
                    {"type": "thought", "signature": "sig"},
                    {"type": "model_output", "content": [{"type": "text", "text": "1 + 1 = 2"}]}
                ],
                "usage": {"total_input_tokens": 12, "total_output_tokens": 5,
                          "total_thought_tokens": 3, "total_cached_tokens": 2}
            }))
            .unwrap();
        assert_eq!(out[0], Partial::Text("1 + 1 = 2".into()));
        let Partial::Thinking(t) = &out[1] else {
            panic!("a thinking: {out:?}")
        };
        assert_eq!(t.message, None);
        assert_eq!(
            t.provider_info["gemini_interactions"]["steps"][0]["signature"],
            "sig"
        );
        assert_eq!(p.prompt_tokens, Some(10));
        assert_eq!(p.completion_tokens, Some(8));
        assert_eq!(p.reasoning_tokens, Some(3));
        assert_eq!(p.cache_read_tokens, Some(2));
    }

    #[test]
    fn a_streamed_interaction() {
        let mut p = GeminiInteractionsMessageProcessor::default();
        let mut out = Vec::new();
        for event in [
            json!({"event_type": "step.start", "step": {"type": "thought"}}),
            json!({"event_type": "step.delta", "delta": {"type": "thought_signature", "signature": "s1"}}),
            json!({"event_type": "step.stop"}),
            json!({"event_type": "step.start", "step": {"type": "model_output"}}),
            json!({"event_type": "step.delta", "delta": {"type": "text", "text": "1 + 1"}}),
            json!({"event_type": "step.delta", "delta": {"type": "text", "text": " = 2"}}),
            json!({"event_type": "step.stop"}),
            json!({"event_type": "interaction.completed", "interaction": {"status": "completed",
                "usage": {"total_input_tokens": 9, "total_output_tokens": 4}}}),
        ] {
            out.extend(p.process_streamed_message(&event).unwrap());
        }
        out.extend(p.finish());
        assert_eq!(out[0], Partial::Text("1 + 1".into()));
        assert_eq!(out[1], Partial::Text(" = 2".into()));
        let Partial::Thinking(t) = &out[2] else {
            panic!("a thinking: {out:?}")
        };
        assert_eq!(
            t.provider_info["gemini_interactions"]["steps"][0]["signature"],
            "s1"
        );
        assert_eq!(p.prompt_tokens, Some(9));
        assert_eq!(p.completion_tokens, Some(4));
    }
}
