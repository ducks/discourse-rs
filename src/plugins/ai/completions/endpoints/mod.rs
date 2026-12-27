//! lib/completions/endpoints: the gateways completions go through, one
//! per provider API, over Endpoints::Base's request loop (`base`). Ported:
//! Rails' Fake; OpenAI's Chat Completions and Responses API (`open_ai`:
//! OpenAI, Azure and Groq, and the endpoints built on it, OpenRouter,
//! Mistral and vLLM), with `srv://` URLs; Anthropic's Messages API; Gemini,
//! Vertex AI and Gemini's Interactions API; AWS Bedrock's InvokeModel API
//! for Claude and Nova models, and its Converse API (`aws_bedrock_converse`,
//! the AWS SDK's own request rather than Base's); SambaNova, Ollama,
//! Hugging Face and Cohere.

pub mod anthropic;
pub mod aws_bedrock;
pub mod aws_bedrock_converse;
pub mod base;
pub mod cohere;
pub mod fake;
pub mod gemini;
pub mod gemini_interactions;
pub mod hugging_face;
pub mod ollama;
pub mod open_ai;
pub mod samba_nova;

use serde_json::{Map, Value};

use super::dialects::{Dialect, Translated};
use super::partials::Partial;
use super::thinking_config::ThinkingConfig;
use crate::AppError;
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;

/// Model params: a Ruby hash with symbol keys, ordered as inserted.
pub type Params = Map<String, Value>;

/// `hash.delete(key)`: the key gone, the others in their order.
pub fn delete(params: &mut Params, key: &str) -> Option<Value> {
    params.shift_remove(key)
}

/// A model's provider params, resolved (`lookup_custom_param`).
#[derive(Debug, Clone, Default)]
pub struct CustomParams(pub Map<String, Value>);

/// The provider params the endpoints and dialects read.
pub const CUSTOM_PARAMS: &[&str] = &[
    "access_key_id",
    "adaptive_thinking",
    "disable_native_structured_output",
    "disable_native_tools",
    "disable_streaming",
    "disable_system_prompt",
    "disable_temperature",
    "disable_top_p",
    "effort",
    "enable_native_tool",
    "enable_reasoning",
    "enable_thinking",
    "extra_model_fields",
    "inference_profile_arn",
    "organization",
    "project_id",
    "prompt_caching",
    "reasoning_effort",
    "reasoning_mode",
    "reasoning_parser",
    "reasoning_tokens",
    "region",
    "role_arn",
    "service_tier",
    "thinking_level",
    "thinking_override",
    "thinking_token_budget",
    "thinking_tokens",
];

impl CustomParams {
    /// The value, nil when unset.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|v| !v.is_null())
    }

    /// Its Ruby truthiness.
    pub fn truthy(&self, key: &str) -> bool {
        !matches!(self.get(key), None | Some(Value::Bool(false)))
    }

    /// A string value.
    pub fn str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_str)
    }

    /// Its `to_s`, for comparing with a list of strings.
    pub fn to_s(&self, key: &str) -> Option<String> {
        self.get(key).map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
    }
}

/// What the caller wants of the output beyond text and whole tool calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutputOptions {
    /// `partial_tool_calls:`: a call's arguments as they stream.
    pub partial_tool_calls: bool,
    /// `output_thinking:`
    pub thinking: bool,
}

/// What a provider's endpoint adds to Endpoints::Base. The defaults are
/// Base's own.
pub trait Provider: Send + Sync {
    /// `provider_id` (AiApiAuditLog::Provider)
    fn provider_id(&self) -> i32;

    /// `llm_model`
    fn model(&self) -> &LlmModel;

    /// The model's provider params, resolved.
    fn custom(&self) -> &CustomParams;

    /// The model's tokenizer (`tokenizer`).
    fn tokenizer(&self) -> Tokenizer;

    /// `prepare_model_params`: the call's thinking resolved, its output
    /// reservation added. Base resolves no thinking.
    fn prepare_model_params(&mut self, params: &Params) -> Params {
        params.clone()
    }

    /// `enforce_max_output_tokens(value)`: a model with an output limit
    /// caps the call at it, and fills it in when the call gives none.
    fn enforce_max_output_tokens(&self, value: Option<&Value>) -> Option<Value> {
        let limit = i64::from(self.model().max_output_tokens.unwrap_or(0));
        if limit > 0 {
            let asked = super::open_ai_message_processor::rb_to_i(value);
            if asked > limit || asked <= 0 {
                return Some(serde_json::json!(limit));
            }
        }
        value.filter(|v| !v.is_null()).cloned()
    }

    /// `@thinking_config ||= ...` then
    /// `apply_thinking_config_to_model_params`.
    fn apply_thinking(&mut self, params: Params) -> Params {
        params
    }

    /// `normalize_model_params`
    fn normalize_model_params(&self, params: Params) -> Params;

    /// `disable_streaming?`
    fn disable_streaming(&self) -> bool {
        self.custom().truthy("disable_streaming")
    }

    /// `prompt_size(prompt)`: the request's tokens before the provider
    /// reports them; Base's counts the messages' contents, one a line.
    fn prompt_size(&self, prompt: &Translated) -> usize {
        self.tokenizer().size(&messages_text(prompt))
    }

    /// `partial_tool_calls` and `output_thinking`, before anything else.
    fn configure(&mut self, _output: OutputOptions) {}

    /// `xml_tools_enabled?`: calls come as XML in the text.
    fn xml_tools_enabled(&self, native_tool_support: bool) -> bool {
        !native_tool_support
    }

    /// `xml_tags_to_strip(dialect)`
    fn xml_tags_to_strip(&self, _has_tools: bool) -> &'static [&'static str] {
        &[]
    }

    /// `@forced_json_through_prefill`: the answer starts after a "{" of
    /// ours.
    fn forced_json_through_prefill(&self) -> bool {
        false
    }

    /// `max_response_bytes`, else FinalDestination::HTTP's `MAX_BODY_BYTES`.
    fn max_response_bytes(&self) -> usize {
        5 * 1024 * 1024
    }

    /// `prepare_payload(prompt, model_params, dialect)`
    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        dialect: &Dialect<'_>,
        streaming: bool,
    ) -> Result<Value, AppError>;

    /// `model_uri`
    fn url(&self) -> Result<String, AppError>;

    /// `prepare_request`'s headers.
    fn headers(&self) -> Vec<(String, String)>;

    /// The headers for this request to this URL: Bedrock signs them over
    /// the body.
    fn signed_headers(&self, _url: &str, _body: &str) -> Vec<(String, String)> {
        self.headers()
    }

    /// `reset_attempt_state!`: a fresh processor and decoder.
    fn reset_attempt(&mut self, streaming: bool);

    /// `decode(response_raw)`
    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError>;

    /// `decode_chunk(chunk)`
    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError>;

    /// `decode_chunk_finish`
    fn decode_chunk_finish(&mut self) -> Vec<Partial> {
        Vec::new()
    }

    /// `final_log_update(log)`: the tokens the provider reported.
    fn final_log_update(&self, log: &mut super::super::audit_log::AuditLog);

    /// A `CompletionFailed` that `model_uri` raises before the request
    /// (nothing logged): Bedrock's for a model without its region.
    fn url_failure(&self) -> Option<String> {
        None
    }

    /// A `CompletionFailed` the decoder raised (Gemini's errors inside a
    /// 200), taken once.
    fn take_failure(&mut self) -> Option<String> {
        None
    }

    /// `retry_delay_from_response_body(body)`: a wait the provider asks
    /// for in its error body.
    fn retry_delay_from_body(&self, _body: &str) -> Option<f64> {
        None
    }

    /// The stream is binary (AWS event stream frames): decoded from its
    /// bytes by `decode_chunk_bytes`.
    fn binary_stream(&self) -> bool {
        false
    }

    /// `decode_chunk(chunk)` of a binary stream's bytes.
    fn decode_chunk_bytes(&mut self, _chunk: &[u8]) -> Result<Vec<Partial>, AppError> {
        Ok(Vec::new())
    }

    /// `output_stop_reason`
    fn stop_reason(&self) -> Option<String> {
        None
    }

    /// `output_limit_reached?`
    fn output_limit_reached(&self) -> bool {
        false
    }

    /// `reported_reasoning_tokens`
    fn reasoning_tokens(&self) -> Option<i64> {
        None
    }

    /// The thinking resolved for the call (`thinking_config`).
    fn thinking_config(&self) -> Option<&ThinkingConfig> {
        None
    }
}

/// Base's `extract_prompt_for_tokenizer`: the messages' contents, one a
/// line (a content list's parts each on its own, as Array#join flattens
/// them).
pub fn messages_text(prompt: &Translated) -> String {
    let Translated::Messages(messages) = prompt else {
        return String::new();
    };
    let text: Vec<String> = messages
        .iter()
        .map(|m| match &m["content"] {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts
                .iter()
                .map(|p| match p {
                    Value::String(s) => s.clone(),
                    other => crate::plugins::ai::ruby_inspect_symbol(other),
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        })
        .collect();
    text.join("\n")
}

/// The messages of a prompt in the OpenAI shape, or the refusal for a
/// prompt some other dialect wrote.
pub fn messages(prompt: &Translated) -> Result<&Vec<Value>, crate::Unsupported> {
    match prompt {
        Translated::Messages(m) => Ok(m),
        _ => Err(crate::Unsupported(
            "a prompt in another dialect's shape for this endpoint",
        )),
    }
}

/// Ruby's `present?` of a JSON value.
pub fn present(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !crate::ruby::is_blank(s),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

/// `strip_sampling_params_for_thinking!`
pub fn strip_sampling_params(config: Option<&ThinkingConfig>, params: &mut Params) {
    let Some(config) = config else {
        return;
    };
    if config.strip_temperature {
        delete(params, "temperature");
    }
    if config.strip_top_p {
        delete(params, "top_p");
    }
}

/// `provider_model_params`: the params only the port's own layers read
/// left out of the request.
pub fn provider_model_params(params: &Params) -> Params {
    let mut out = params.clone();
    for key in [
        "thinking_effort",
        "reserved_output_tokens",
        "provider_output_tokens",
        "max_tokens_is_total",
    ] {
        delete(&mut out, key);
    }
    out
}

/// A params value as `presence&.to_i` reads it: nil and blank strings are
/// none.
pub fn present_i(v: Option<&Value>) -> Option<i64> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => None,
        Some(Value::String(s)) if crate::ruby::is_blank(s) => None,
        Some(v) => Some(super::open_ai_message_processor::rb_to_i(Some(v))),
    }
}
