//! lib/completions/endpoints: the gateways completions go through, one
//! per provider API. Ported: Rails' Fake, OpenAI's Chat Completions
//! (`OpenAi`, with Azure and Groq) and Anthropic's Messages API
//! (`Anthropic`), over Endpoints::Base's request loop (`base`).

pub mod anthropic;
pub mod base;
pub mod fake;
pub mod open_ai;

use serde_json::{Map, Value};

use super::dialects::Translated;
use super::partials::Partial;
use super::thinking_config::ThinkingConfig;
use crate::AppError;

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
    "adaptive_thinking",
    "disable_native_structured_output",
    "disable_native_tools",
    "disable_streaming",
    "disable_temperature",
    "disable_top_p",
    "effort",
    "enable_reasoning",
    "organization",
    "prompt_caching",
    "reasoning_effort",
    "reasoning_mode",
    "reasoning_tokens",
    "service_tier",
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

/// What a provider's endpoint adds to Endpoints::Base.
pub trait Provider: Send + Sync {
    /// `provider_id` (AiApiAuditLog::Provider)
    fn provider_id(&self) -> i32;

    /// `prepare_model_params`: the call's thinking resolved, its output
    /// reservation added.
    fn prepare_model_params(&mut self, params: &Params) -> Params;

    /// `enforce_max_output_tokens(value)`
    fn enforce_max_output_tokens(&self, value: Option<&Value>) -> Option<Value>;

    /// `@thinking_config ||= ...` then
    /// `apply_thinking_config_to_model_params`.
    fn apply_thinking(&mut self, params: Params) -> Params;

    /// `normalize_model_params`
    fn normalize_model_params(&self, params: Params) -> Params;

    /// `disable_streaming?`
    fn disable_streaming(&self) -> bool;

    /// `prompt_size(prompt)`: the request's tokens before the provider
    /// reports them.
    fn prompt_size(&self, prompt: &Translated) -> usize;

    /// `prepare_payload(prompt, model_params, dialect)`
    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        native_tool_support: bool,
        streaming: bool,
    ) -> Result<Value, AppError>;

    /// `model_uri`
    fn url(&self) -> Result<String, AppError>;

    /// `prepare_request`'s headers.
    fn headers(&self) -> Vec<(String, String)>;

    /// `reset_attempt_state!`: a fresh processor and decoder.
    fn reset_attempt(&mut self, streaming: bool);

    /// `decode(response_raw)`
    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError>;

    /// `decode_chunk(chunk)`
    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError>;

    /// `decode_chunk_finish`
    fn decode_chunk_finish(&mut self) -> Vec<Partial>;

    /// `final_log_update(log)`: the tokens the provider reported.
    fn final_log_update(&self, log: &mut super::super::audit_log::AuditLog);

    /// `output_stop_reason`
    fn stop_reason(&self) -> Option<String>;

    /// `output_limit_reached?`
    fn output_limit_reached(&self) -> bool;

    /// `reported_reasoning_tokens`
    fn reasoning_tokens(&self) -> Option<i64>;

    /// The thinking resolved for the call (`thinking_config`).
    fn thinking_config(&self) -> Option<&ThinkingConfig>;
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
