//! `DiscourseAi::Completions::Endpoints::HuggingFace` (endpoints/
//! hugging_face.rb): Hugging Face's text generation inference (TGI) in
//! its OpenAI-shaped messages API. TGI caps an output left unset at 100
//! tokens, so the call always says how many: what the window has left.

use serde_json::{Value, json};

use super::super::dialects::{Dialect, Translated};
use super::super::json_stream_decoder::JsonStreamDecoder;
use super::super::partials::Partial;
use super::{CustomParams, Params, Provider, delete};
use crate::AppError;
use crate::plugins::ai::audit_log::{AuditLog, provider};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;

pub struct HuggingFace<'a> {
    model: &'a LlmModel,
    custom: &'a CustomParams,
    api_key: Option<String>,
    tokenizer: Tokenizer,
    decoder: JsonStreamDecoder,
}

impl<'a> HuggingFace<'a> {
    pub fn new(
        model: &'a LlmModel,
        custom: &'a CustomParams,
        api_key: Option<String>,
        tokenizer: Tokenizer,
    ) -> Self {
        HuggingFace {
            model,
            custom,
            api_key,
            tokenizer,
            decoder: JsonStreamDecoder::default(),
        }
    }
}

impl Provider for HuggingFace<'_> {
    fn provider_id(&self) -> i32 {
        provider::HUGGING_FACE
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
        if !super::super::open_ai_message_processor::truthy(payload.get("max_tokens")) {
            let limit = i64::from(self.model.max_prompt_tokens.unwrap_or(0));
            let left = limit - self.prompt_size(prompt) as i64;
            payload.insert("max_tokens".into(), json!(left.max(1)));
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
        let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        if let Some(key) = self
            .api_key
            .as_deref()
            .filter(|k| !crate::ruby::is_blank(k))
        {
            headers.push(("Authorization".into(), format!("Bearer {key}")));
        }
        headers
    }

    fn reset_attempt(&mut self, _streaming: bool) {
        self.decoder = JsonStreamDecoder::default();
    }

    /// The first choice's text, `""` when it has none.
    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        let json: Value = serde_json::from_str(raw)?;
        let text = match &json["choices"][0]["message"]["content"] {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        Ok(vec![Partial::Text(text)])
    }

    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError> {
        Ok(self
            .decoder
            .push(chunk)?
            .iter()
            .filter_map(|json| json["choices"][0]["delta"]["content"].as_str())
            .filter(|s| !s.is_empty())
            .map(|s| Partial::Text(s.to_string()))
            .collect())
    }

    fn final_log_update(&self, _log: &mut AuditLog) {}
}
