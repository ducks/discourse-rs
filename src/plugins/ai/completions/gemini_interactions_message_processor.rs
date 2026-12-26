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
//! steps as text are output when it was. A call carries the steps that led
//! to it, and an image is handed over for the request loop to store.

use serde_json::{Map, Value, json};

use super::endpoints::OutputOptions;
use super::json_streaming_tracker::StreamedToolCall;
use super::open_ai_message_processor::{parse_tool_arguments, rb_to_i};
use super::partials::{Partial, Thinking, ToolCall};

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
    output: OutputOptions,
    pending_steps: Vec<Value>,
    current_step: Option<Map<String, Value>>,
    /// The function call streaming and its arguments.
    tool: Option<StreamedToolCall>,
    /// `@emitted_google_maps_citations`
    citations: Vec<(String, String)>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
}

/// `thought_summary_text?(content)`
fn thought_summary_text(c: &Value) -> bool {
    present(c) && (!present(&c["type"]) || c["type"] == "text")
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
    pub fn new(output: OutputOptions) -> Self {
        GeminiInteractionsMessageProcessor {
            output,
            ..Default::default()
        }
    }

    /// `process_message(payload)`: every step, the usage, then the steps
    /// kept for replay.
    pub fn process_message(&mut self, payload: &Value) -> Vec<Partial> {
        let mut result = Vec::new();
        for step in payload["steps"].as_array().into_iter().flatten() {
            result.extend(self.process_complete_step(step));
        }
        self.update_usage(&payload["usage"]);
        result.extend(self.flush_pending_steps());
        result
    }

    /// `process_streamed_message(event)`
    pub fn process_streamed_message(&mut self, event: &Value) -> Vec<Partial> {
        let mut result = Vec::new();
        match event["event_type"].as_str() {
            Some("step.start") => result.extend(self.start_step(&event["step"])),
            Some("step.delta") => result.extend(self.process_delta(&event["delta"])),
            Some("step.stop") => result.extend(self.finish_current_step(Some(&event["step"]))),
            _ => {}
        }
        let usage = match &event["interaction"]["usage"] {
            Value::Null => &event["metadata"]["total_usage"],
            u => u,
        };
        self.update_usage(usage);
        result
    }

    /// `finish`: the open step closed, then the steps kept for replay.
    pub fn finish(&mut self) -> Vec<Partial> {
        let mut result = self.finish_current_step(None);
        result.extend(self.flush_pending_steps());
        result
    }

    fn process_complete_step(&mut self, step: &Value) -> Vec<Partial> {
        let kind = step["type"].as_str().unwrap_or_default();
        match kind {
            "thought" => {
                self.pending_steps.push(step.clone());
                self.thought_outputs(step).into_iter().collect()
            }
            "function_call" => {
                let mut steps = std::mem::take(&mut self.pending_steps);
                steps.push(step.clone());
                vec![tool_call_from_step(step, steps)]
            }
            "model_output" => self.decode_model_output(&step["content"]),
            k if NATIVE_TYPES.contains(&k) => {
                self.pending_steps.push(step.clone());
                self.native_tool_outputs(step).into_iter().collect()
            }
            _ => {
                if present(&step["type"]) {
                    self.pending_steps.push(step.clone());
                }
                Vec::new()
            }
        }
    }

    /// `start_step(step)`
    fn start_step(&mut self, step: &Value) -> Option<Partial> {
        let mut current = step.as_object().cloned().unwrap_or_default();
        if current.get("type").and_then(Value::as_str) == Some("model_output") {
            current.insert("content".into(), json!([]));
        }
        let mut progress = None;
        if current.get("type").and_then(Value::as_str) == Some("function_call") {
            let initial = match current.get("arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(v) if present(v) => v.to_string(),
                _ => String::new(),
            };
            let mut call = StreamedToolCall::new(
                ToolCall::new(str_of(&step["id"]), str_of(&step["name"])),
                self.output.partial_tool_calls,
            );
            call.append(&initial);
            progress = call.progress();
            self.tool = Some(call);
        }
        self.current_step = Some(current);
        progress
    }

    /// `process_delta(delta)`
    fn process_delta(&mut self, delta: &Value) -> Vec<Partial> {
        let kind = delta["type"].as_str().unwrap_or_default();
        match kind {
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
                self.append_content_delta(delta);
                decode_content(delta).into_iter().collect()
            }
            "thought_signature" => {
                if let Some(step) = self.current_step.as_mut() {
                    step.insert("signature".into(), delta["signature"].clone());
                }
                Vec::new()
            }
            "thought_summary" => {
                self.append_thought_summary(&delta["content"]);
                str_of(&delta["content"]["text"])
                    .filter(|t| self.output.thinking && !crate::ruby::is_blank(t))
                    .map(|t| Partial::Thinking(Thinking::new(Some(t), true, Map::new())))
                    .into_iter()
                    .collect()
            }
            "arguments" | "arguments_delta" => {
                let arguments = match &delta["arguments"] {
                    Value::Null => &delta["partial_arguments"],
                    a => a,
                };
                let fragment = str_of(arguments).unwrap_or_default();
                self.tool
                    .as_mut()
                    .and_then(|call| {
                        call.append(&fragment);
                        call.progress()
                    })
                    .into_iter()
                    .collect()
            }
            k if NATIVE_TYPES.contains(&k) => {
                if let (Some(step), Some(d)) = (self.current_step.as_mut(), delta.as_object()) {
                    deep_merge(step, d);
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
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
        if thought_summary_text(content)
            && let Some(last) = list.last_mut()
            && thought_summary_text(last)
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
            "thought" => {
                let step = Value::Object(step);
                result.extend(self.thought_outputs(&step));
                self.pending_steps.push(step);
            }
            "function_call" => {
                // `parsed_tool_arguments`
                let raw = self.tool.take().map(|c| c.raw_json).unwrap_or_default();
                let arguments = if crate::ruby::is_blank(&raw) {
                    match step.get("arguments") {
                        Some(a) if !a.is_null() => a.clone(),
                        _ => json!({}),
                    }
                } else {
                    Value::Object(parse_tool_arguments(&raw))
                };
                step.insert("arguments".into(), arguments);
                let step = Value::Object(step);
                let mut steps = std::mem::take(&mut self.pending_steps);
                steps.push(step.clone());
                result.push(tool_call_from_step(&step, steps));
            }
            "model_output" => {
                let content: Vec<Value> = step
                    .get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                result.extend(self.google_maps_attribution(&content).map(Partial::Text));
            }
            k if NATIVE_TYPES.contains(&k) => {
                let step = Value::Object(step);
                result.extend(self.native_tool_outputs(&step));
                self.pending_steps.push(step);
            }
            "" => {}
            _ => self.pending_steps.push(Value::Object(step)),
        }
        self.tool = None;
        result
    }

    /// `decode_model_output(content)`: its text, with Google Maps'
    /// attribution after the last of it.
    fn decode_model_output(&mut self, content: &Value) -> Vec<Partial> {
        let items: Vec<Value> = match content {
            Value::Array(a) => a.clone(),
            Value::Null => Vec::new(),
            other => vec![other.clone()],
        };
        let mut outputs: Vec<Partial> = items.iter().filter_map(decode_content).collect();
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
        outputs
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

    /// `thought_outputs(step)`: its summary's parts as one thinking.
    fn thought_outputs(&self, step: &Value) -> Option<Partial> {
        if !self.output.thinking {
            return None;
        }
        let parts: Vec<Partial> = step["summary"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|content| {
                if thought_summary_text(content) {
                    str_of(&content["text"]).map(Partial::Text)
                } else {
                    decode_content(content)
                }
            })
            .collect();
        (!parts.is_empty()).then_some(Partial::Thoughts(parts))
    }

    /// `native_tool_outputs(step)`: what a server-side tool was asked.
    fn native_tool_outputs(&self, step: &Value) -> Option<Partial> {
        if !self.output.thinking {
            return None;
        }
        let list = |label: &str, key: &str| {
            let items: Vec<String> = match &step["arguments"][key] {
                Value::Array(a) => a.iter().filter_map(str_of).collect(),
                v => str_of(v).into_iter().collect(),
            };
            let items: Vec<String> = items
                .into_iter()
                .filter(|i| !crate::ruby::is_blank(i))
                .collect();
            if items.is_empty() {
                label.to_string()
            } else {
                format!("{label}: {}", items.join(", "))
            }
        };
        let message = match step["type"].as_str()? {
            "google_search_call" => list("Web search", "queries"),
            "url_context_call" => list("Web fetch", "urls"),
            "code_execution_call" => code_execution_message(step),
            "file_search_call" => "File search".into(),
            "google_maps_call" => "Google Maps search".into(),
            _ => return None,
        };
        Some(Partial::Thinking(Thinking::new(
            Some(message),
            false,
            Map::new(),
        )))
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

/// A JSON value as Ruby's `to_s` gives it (nil is none).
fn str_of(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// `tool_call_from_step(step, replay_steps:)`
fn tool_call_from_step(step: &Value, replay_steps: Vec<Value>) -> Partial {
    let mut tool = ToolCall::new(str_of(&step["id"]), str_of(&step["name"]))
        .with_provider_data(PROVIDER_KEY, json!({ "steps": replay_steps }));
    tool.parameters = step["arguments"].as_object().cloned().unwrap_or_default();
    Partial::ToolCall(tool)
}

/// GeminiInteractions' `decode_content(content)`: a text or an image.
fn decode_content(content: &Value) -> Option<Partial> {
    match content["type"].as_str()? {
        "text" => str_of(&content["text"]).map(Partial::Text),
        "image" => super::endpoints::gemini::media(&content["mime_type"], &content["data"]),
        _ => None,
    }
}

/// `code_execution_message(step)`: the code in a fence longer than any it
/// holds.
fn code_execution_message(step: &Value) -> String {
    let code = str_of(&step["arguments"]["code"]).unwrap_or_default();
    if crate::ruby::is_blank(&code) {
        return "Code execution".into();
    }
    let mut language = str_of(&step["arguments"]["language"])
        .unwrap_or_default()
        .to_lowercase();
    if !language
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '+' | '-'))
    {
        language.clear();
    }
    let longest = code
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(3.max(longest + 1));
    format!(
        "Code execution:\n\n{fence}{language}\n{}\n{fence}",
        code.trim_end_matches(|c: char| c.is_ascii_whitespace() || c == '\0')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_interaction_keeps_its_thought_for_replay() {
        let mut p = GeminiInteractionsMessageProcessor::default();
        let out = p.process_message(&json!({
            "status": "completed",
            "steps": [
                {"type": "thought", "signature": "sig"},
                {"type": "model_output", "content": [{"type": "text", "text": "1 + 1 = 2"}]}
            ],
            "usage": {"total_input_tokens": 12, "total_output_tokens": 5,
                      "total_thought_tokens": 3, "total_cached_tokens": 2}
        }));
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
            out.extend(p.process_streamed_message(&event));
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
