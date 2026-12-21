//! `DiscourseAi::Completions::NovaMessageProcessor`
//! (nova_message_processor.rb): an Amazon Nova answer from Bedrock's
//! InvokeModel API, whole (the first content block's text) or streamed
//! (Converse-style events inside the event stream's frames), with its
//! usage. Tool calls are read as they stream; partial ones come with the
//! AI bot.

use serde_json::Value;

use super::open_ai_message_processor::parse_tool_arguments;
use super::partials::{Partial, ToolCall};

/// `NovaToolCall`: a tool call whose input streams as JSON text.
struct NovaToolCall {
    tool: ToolCall,
    raw_json: String,
}

impl NovaToolCall {
    /// `to_tool_call`: a copy with the arguments parsed.
    fn to_tool_call(&self) -> ToolCall {
        let mut tool = self.tool.clone();
        tool.partial = false;
        tool.parameters = parse_tool_arguments(&self.raw_json);
        tool
    }
}

#[derive(Default)]
pub struct NovaMessageProcessor {
    current_tool_call: Option<NovaToolCall>,
    /// `inputTokens` and `outputTokens`, as reported (nil when not).
    pub input_tokens: Option<Value>,
    pub output_tokens: Option<Value>,
}

fn str_of(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    }
}

impl NovaMessageProcessor {
    /// `process_streamed_message(parsed)`: one event's partial.
    pub fn process_streamed_message(&mut self, parsed: &Value) -> Option<Partial> {
        let start = &parsed["contentBlockStart"]["start"]["toolUse"];
        if !start.is_null() {
            self.current_tool_call = Some(NovaToolCall {
                tool: ToolCall::new(str_of(start.get("toolUseId")), str_of(start.get("name"))),
                raw_json: String::new(),
            });
        }
        if let Some(progress) = str_of(parsed["contentBlockDelta"]["delta"]["toolUse"].get("input"))
            && let Some(call) = self.current_tool_call.as_mut()
        {
            call.raw_json.push_str(&progress);
        }
        let mut result = None;
        if parsed
            .get("contentBlockStop")
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
            && let Some(call) = &self.current_tool_call
        {
            result = Some(Partial::ToolCall(call.to_tool_call()));
        }
        if let Some(metadata) = parsed.get("metadata").filter(|m| !m.is_null()) {
            self.input_tokens = metadata["usage"].get("inputTokens").cloned();
            self.output_tokens = metadata["usage"].get("outputTokens").cloned();
        }
        result
            .or_else(|| str_of(parsed["contentBlockDelta"]["delta"].get("text")).map(Partial::Text))
    }

    /// `process_message(payload)`: the first content block's text.
    pub fn process_message(&mut self, parsed: &Value) -> Vec<Partial> {
        self.input_tokens = parsed["usage"].get("inputTokens").cloned();
        self.output_tokens = parsed["usage"].get("outputTokens").cloned();
        // `result << text`: nil when there is none, which Base drops with
        // the blank strings.
        str_of(parsed["output"]["message"]["content"][0].get("text"))
            .map(Partial::Text)
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_whole_answer_and_its_usage() {
        let mut p = NovaMessageProcessor::default();
        let out = p.process_message(&json!({
            "output": {"message": {"content": [{"text": "1 + 1 = 2"}], "role": "assistant"}},
            "stopReason": "end_turn",
            "usage": {"inputTokens": 14, "outputTokens": 8}
        }));
        assert_eq!(out, vec![Partial::Text("1 + 1 = 2".into())]);
        assert_eq!(p.input_tokens, Some(json!(14)));
    }

    #[test]
    fn streamed_text_and_a_tool_call() {
        let mut p = NovaMessageProcessor::default();
        assert_eq!(
            p.process_streamed_message(
                &json!({"contentBlockDelta": {"delta": {"text": "2"}, "contentBlockIndex": 0}})
            ),
            Some(Partial::Text("2".into()))
        );
        p.process_streamed_message(&json!({"contentBlockStart": {"start": {"toolUse": {"name": "calc", "toolUseId": "t1"}}}}));
        p.process_streamed_message(
            &json!({"contentBlockDelta": {"delta": {"toolUse": {"input": "{\"x\":"}}}}),
        );
        p.process_streamed_message(
            &json!({"contentBlockDelta": {"delta": {"toolUse": {"input": "3}"}}}}),
        );
        let Some(Partial::ToolCall(t)) =
            p.process_streamed_message(&json!({"contentBlockStop": {"contentBlockIndex": 1}}))
        else {
            panic!("a tool call")
        };
        assert_eq!(t.id.as_deref(), Some("t1"));
        assert_eq!(t.parameters["x"], json!(3));
        p.process_streamed_message(
            &json!({"metadata": {"usage": {"inputTokens": 5, "outputTokens": 2}}}),
        );
        assert_eq!(p.output_tokens, Some(json!(2)));
    }
}
