//! `DiscourseAi::Completions::Endpoints::Cohere` (endpoints/cohere.rb):
//! Cohere's chat API with the Command dialect's preamble, history and
//! message. The model sent is always command-r-plus, as Rails sends it;
//! the stream is bare JSON lines, the billed tokens in its last.

use serde_json::{Value, json};

use super::super::dialects::{Dialect, Translated};
use super::super::json_stream_decoder::JsonStreamDecoder;
use super::super::partials::{Partial, ToolCall};
use super::samba_nova::count;
use super::{CustomParams, Params, Provider, delete};
use crate::plugins::ai::audit_log::{AuditLog, provider};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;
use crate::{AppError, Unsupported};

pub struct Cohere<'a> {
    model: &'a LlmModel,
    custom: &'a CustomParams,
    api_key: Option<String>,
    tokenizer: Tokenizer,
    decoder: JsonStreamDecoder,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    /// The calls streamed so far, which Cohere does not name.
    tool_calls: usize,
}

impl<'a> Cohere<'a> {
    pub fn new(
        model: &'a LlmModel,
        custom: &'a CustomParams,
        api_key: Option<String>,
        tokenizer: Tokenizer,
    ) -> Self {
        Cohere {
            model,
            custom,
            api_key,
            tokenizer,
            decoder: JsonStreamDecoder::json_lines(),
            input_tokens: None,
            output_tokens: None,
            tool_calls: 0,
        }
    }

    /// `update_usage(parsed)`: the billed units, at the top or under
    /// `response`.
    fn update_usage(&mut self, parsed: &Value) {
        let billed = |key: &str| {
            count(&parsed["meta"]["billed_units"][key])
                .or_else(|| count(&parsed["response"]["meta"]["billed_units"][key]))
        };
        if let Some(t) = billed("input_tokens") {
            self.input_tokens = Some(t);
        }
        if let Some(t) = billed("output_tokens") {
            self.output_tokens = Some(t);
        }
    }
}

/// `text.to_s.empty?` is false: the text as Ruby prints it.
fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

impl Provider for Cohere<'_> {
    fn provider_id(&self) -> i32 {
        provider::COHERE
    }

    fn model(&self) -> &LlmModel {
        self.model
    }

    fn custom(&self) -> &CustomParams {
        self.custom
    }

    fn tokenizer(&self) -> Tokenizer {
        self.tokenizer
    }

    fn normalize_model_params(&self, mut params: Params) -> Params {
        if let Some(p) = delete(&mut params, "top_p").filter(|v| !v.is_null()) {
            params.insert("p".into(), p);
        }
        params
    }

    /// `extract_prompt_for_tokenizer`: the history's `content` (only calls
    /// and results out of a pair have one), then the message and the preamble.
    fn prompt_size(&self, prompt: &Translated) -> usize {
        let Translated::Command(p) = prompt else {
            return 0;
        };
        let mut text = String::new();
        if let Some(Value::Array(history)) = p.get("chat_history") {
            let contents: Vec<&str> = history
                .iter()
                .map(|m| m["content"].as_str().unwrap_or_default())
                .collect();
            text.push_str(&contents.join("\n"));
        }
        if let Some(Value::String(m)) = p.get("message") {
            text.push_str(m);
        }
        if let Some(Value::String(pre)) = p.get("preamble") {
            text.push_str(pre);
        }
        self.tokenizer.size(&text)
    }

    fn xml_tools_enabled(&self, _native_tool_support: bool) -> bool {
        false
    }

    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        _dialect: &Dialect<'_>,
        streaming: bool,
    ) -> Result<Value, AppError> {
        let Translated::Command(prompt) = prompt else {
            return Err(Unsupported("a prompt in another dialect's shape for Cohere").into());
        };
        let mut payload = Params::new();
        payload.insert("model".into(), json!("command-r-plus"));
        for (k, v) in params {
            payload.insert(k.clone(), v.clone());
        }
        for (k, v) in prompt {
            payload.insert(k.clone(), v.clone());
        }
        if prompt.contains_key("tools") {
            payload.insert("force_single_step".into(), json!(false));
        }
        if streaming {
            payload.insert("stream".into(), json!(true));
        }
        Ok(Value::Object(payload))
    }

    fn url(&self) -> Result<String, AppError> {
        Ok(self.model.url.clone().unwrap_or_default())
    }

    fn headers(&self) -> Vec<(String, String)> {
        vec![
            ("Content-Type".into(), "application/json".into()),
            (
                "Authorization".into(),
                format!("Bearer {}", self.api_key.clone().unwrap_or_default()),
            ),
        ]
    }

    fn reset_attempt(&mut self, _streaming: bool) {
        self.decoder = JsonStreamDecoder::json_lines();
        self.input_tokens = None;
        self.output_tokens = None;
        self.tool_calls = 0;
    }

    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        let json: Value = serde_json::from_str(raw)?;
        let out = text_of(&json["text"])
            .map(Partial::Text)
            .into_iter()
            .collect();
        self.update_usage(&json);
        Ok(out)
    }

    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError> {
        let mut out = Vec::new();
        for json in self.decoder.push(chunk)? {
            self.update_usage(&json);
            if let Some(text) = text_of(&json["text"]) {
                out.push(Partial::Text(text));
            }
            for call in json["tool_calls"].as_array().into_iter().flatten() {
                out.push(Partial::ToolCall(ToolCall::numbered(
                    self.tool_calls,
                    call,
                    "parameters",
                )));
                self.tool_calls += 1;
            }
        }
        Ok(out)
    }

    fn final_log_update(&self, log: &mut AuditLog) {
        if let Some(t) = self.input_tokens {
            log.request_tokens = Some(t);
        }
        if let Some(t) = self.output_tokens {
            log.response_tokens = Some(t);
        }
    }
}
