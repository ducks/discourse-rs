//! `DiscourseAi::Completions::Endpoints::SambaNova` (endpoints/samba_nova.rb):
//! SambaNova Cloud's OpenAI-shaped API, text only; its stream reports the
//! usage.

use serde_json::{Value, json};

use super::super::dialects::{Dialect, Translated};
use super::super::json_stream_decoder::JsonStreamDecoder;
use super::super::partials::Partial;
use super::{CustomParams, Params, Provider, delete};
use crate::AppError;
use crate::plugins::ai::audit_log::{AuditLog, provider};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;

pub struct SambaNova<'a> {
    model: &'a LlmModel,
    custom: &'a CustomParams,
    api_key: Option<String>,
    tokenizer: Tokenizer,
    decoder: JsonStreamDecoder,
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
}

impl<'a> SambaNova<'a> {
    pub fn new(
        model: &'a LlmModel,
        custom: &'a CustomParams,
        api_key: Option<String>,
        tokenizer: Tokenizer,
    ) -> Self {
        SambaNova {
            model,
            custom,
            api_key,
            tokenizer,
            decoder: JsonStreamDecoder::default(),
            prompt_tokens: None,
            completion_tokens: None,
        }
    }
}

/// `json.dig(...)` of a count, nil unless a number.
pub(super) fn count(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

impl Provider for SambaNova<'_> {
    fn provider_id(&self) -> i32 {
        provider::SAMBA_NOVA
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
        if let Some(stop) = delete(&mut params, "stop_sequences") {
            params.insert("stop".into(), stop);
        }
        params
    }

    fn xml_tools_enabled(&self, _native_tool_support: bool) -> bool {
        true
    }

    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        _dialect: &Dialect<'_>,
        streaming: bool,
    ) -> Result<Value, AppError> {
        let messages = super::messages(prompt)?;
        let mut payload = Params::new();
        payload.insert("model".into(), json!(self.model.name));
        for (k, v) in params {
            payload.insert(k.clone(), v.clone());
        }
        payload.insert("messages".into(), json!(messages));
        // Any format asked for is just JSON here.
        if delete(&mut payload, "response_format")
            .is_some_and(|f| f.as_object().is_some_and(|f| !f.is_empty()))
        {
            payload.insert("response_format".into(), json!({ "type": "json_object" }));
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
        self.decoder = JsonStreamDecoder::default();
        self.prompt_tokens = None;
        self.completion_tokens = None;
    }

    /// The first choice's content, whatever it is (nil included).
    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        let json: Value = serde_json::from_str(raw)?;
        Ok(match &json["choices"][0]["message"]["content"] {
            Value::String(s) => vec![Partial::Text(s.clone())],
            _ => Vec::new(),
        })
    }

    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError> {
        let mut out = Vec::new();
        for json in self.decoder.push(chunk)? {
            // `@prompt_tokens ||=`: the first count reported stays.
            if self.prompt_tokens.is_none() {
                self.prompt_tokens = count(&json["usage"]["prompt_tokens"]);
            }
            if self.completion_tokens.is_none() {
                self.completion_tokens = count(&json["usage"]["completion_tokens"]);
            }
            if let Some(text) = json["choices"][0]["delta"]["content"]
                .as_str()
                .filter(|t| !t.is_empty())
            {
                out.push(Partial::Text(text.to_string()));
            }
        }
        Ok(out)
    }

    fn final_log_update(&self, log: &mut AuditLog) {
        if let Some(t) = self.prompt_tokens {
            log.request_tokens = Some(t);
        }
        if let Some(t) = self.completion_tokens {
            log.response_tokens = Some(t);
        }
    }
}
