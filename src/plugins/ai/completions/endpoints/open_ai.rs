//! `DiscourseAi::Completions::Endpoints::OpenAi` (endpoints/open_ai.rb,
//! with OpenAiShared, open_ai_shared.rb): OpenAI's Chat Completions API,
//! which Azure and Groq speak too. Reasoning models get their effort from
//! the call or the model's `reasoning_effort` param and the room it needs
//! reserved; `max_tokens` becomes `max_completion_tokens` for the models
//! that require it; streamed calls ask OpenAI for the usage.
//!
//! The endpoints built on it are flavors here: OpenRouter (open_router.rb:
//! its own reasoning param and provider routing, no max_completion_tokens),
//! Mistral (mistral.rb, its own provider id) and vLLM (vllm.rb: its
//! reasoning efforts, chat template thinking flags and budget, a Referer
//! and an optional key).
//!
//! OpenAI's Responses API (open_ai_responses.rb, OpenAiResponses) shares
//! OpenAiShared with it: the same thinking and headers, the messages sent
//! as `input`, the reasoning effort and mode as `reasoning`, the output
//! ceiling as `max_output_tokens`, and its own message processor.
//!
//! An `srv://` URL names the host by a DNS SRV record (OpenAiShared's
//! `model_uri`): Llm resolves it (crate::plugins::ai::dns_srv) before the
//! request and hands this endpoint the URL.

use std::sync::LazyLock;

use serde_json::{Value, json};

use super::super::dialects::Translated;
use super::super::json_stream_decoder::JsonStreamDecoder;
use super::super::open_ai_message_processor::OpenAiMessageProcessor;
use super::super::open_ai_responses_message_processor::OpenAiResponsesMessageProcessor;
use super::super::partials::Partial;
use super::super::thinking_config::ThinkingConfig;
use super::{CustomParams, Params, Provider, delete, present_i, strip_sampling_params};
use crate::AppError;
use crate::plugins::ai::audit_log::{AuditLog, provider};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;

/// `OPEN_AI_REASONING_EFFORTS`
const REASONING_EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
/// `OPEN_AI_MAX_TO_XHIGH_MODELS`: their ceiling is xhigh.
const MAX_TO_XHIGH_MODELS: [&str; 11] = [
    "gpt-5.1-codex-max",
    "gpt-5.2",
    "gpt-5.2-pro",
    "gpt-5.2-codex",
    "gpt-5.3-codex",
    "gpt-5.4",
    "gpt-5.4-mini",
    "gpt-5.4-nano",
    "gpt-5.4-pro",
    "gpt-5.5",
    "gpt-5.5-pro",
];
/// `OPEN_AI_LOW_EFFORT_FLOOR_MODELS`: they refuse reasoning off.
const LOW_EFFORT_FLOOR_MODELS: [&str; 5] = [
    "gpt-6-astra",
    "gpt-6.1-sol",
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6.3-astra",
];
/// `OPEN_AI_REASONING_OUTPUT_RESERVATION`
const REASONING_OUTPUT_RESERVATION: i64 = 25_000;
/// OpenRouter's `OPEN_ROUTER_REASONING_EFFORTS`
const OPEN_ROUTER_REASONING_EFFORTS: [&str; 7] = REASONING_EFFORTS;
/// vLLM's `VLLM_REASONING_EFFORTS`
const VLLM_REASONING_EFFORTS: [&str; 4] = ["none", "low", "medium", "high"];
/// vLLM's `ENABLE_THINKING_PARSERS`
const VLLM_ENABLE_THINKING_PARSERS: [&str; 3] = ["qwen3", "gemma4", "deepseek_v4"];
/// vLLM's `THINKING_PARSERS`
const VLLM_THINKING_PARSERS: [&str; 3] = ["granite", "deepseek_v3", "holo2"];

/// The endpoint classes built on OpenAi.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// open_ai, azure and groq
    OpenAi,
    OpenRouter,
    Mistral,
    Vllm,
    /// OpenAiResponses: open_ai and azure models at a /v1/responses URL.
    Responses,
}

/// `processor`: Chat Completions' or the Responses API's.
enum Processor {
    Chat(OpenAiMessageProcessor),
    Responses(OpenAiResponsesMessageProcessor),
}

impl Processor {
    fn for_flavor(flavor: Flavor) -> Processor {
        match flavor {
            Flavor::Responses => Processor::Responses(OpenAiResponsesMessageProcessor::default()),
            _ => Processor::Chat(OpenAiMessageProcessor::default()),
        }
    }
}

/// `LlmModel::OPEN_AI_REASONING_MODES`
const OPEN_AI_REASONING_MODES: [&str; 2] = ["standard", "pro"];

pub struct OpenAi<'a> {
    model: &'a LlmModel,
    custom: &'a CustomParams,
    api_key: Option<String>,
    tokenizer: Tokenizer,
    thinking: Option<ThinkingConfig>,
    processor: Processor,
    decoder: JsonStreamDecoder,
    flavor: Flavor,
    /// `Discourse.base_url`, vLLM's Referer.
    base_url: String,
    /// The URL an `srv://` one resolved to.
    resolved_url: Option<String>,
}

impl<'a> OpenAi<'a> {
    pub fn new(
        model: &'a LlmModel,
        custom: &'a CustomParams,
        api_key: Option<String>,
        tokenizer: Tokenizer,
    ) -> Self {
        OpenAi {
            model,
            custom,
            api_key,
            tokenizer,
            thinking: None,
            processor: Processor::Chat(OpenAiMessageProcessor::default()),
            decoder: JsonStreamDecoder::default(),
            flavor: Flavor::OpenAi,
            base_url: String::new(),
            resolved_url: None,
        }
    }

    /// One of the endpoints built on this one.
    pub fn flavored(mut self, flavor: Flavor, base_url: String) -> Self {
        self.flavor = flavor;
        self.base_url = base_url;
        self.processor = Processor::for_flavor(flavor);
        self
    }

    /// The URL an `srv://` model URL resolved to (`model_uri`).
    pub fn resolved_url(mut self, url: Option<String>) -> Self {
        self.resolved_url = url;
        self
    }

    /// `srv_fallback_path`: the path of an `srv://` URL without one.
    pub fn srv_fallback_path(flavor: Flavor) -> &'static str {
        match flavor {
            Flavor::Responses => "/v1/responses",
            _ => "/v1/chat/completions",
        }
    }

    /// OpenRouter's `resolve_thinking_config`: the effort (or the
    /// model's reasoning_effort) as it is, nothing reserved or stripped.
    fn open_router_thinking(&self, params: &Params) -> ThinkingConfig {
        let effort =
            ThinkingConfig::normalize_effort(params.get("thinking_effort").and_then(Value::as_str))
                .or_else(|| {
                    self.custom
                        .str("reasoning_effort")
                        .filter(|e| OPEN_ROUTER_REASONING_EFFORTS.contains(e))
                        .map(str::to_string)
                });
        let Some(effort) = effort.filter(|e| !crate::ruby::is_blank(e)) else {
            return ThinkingConfig::disabled();
        };
        let none = effort == "none";
        ThinkingConfig {
            canonical_effort: Some(effort.clone()),
            provider_effort: Some(effort),
            enabled: !none,
            explicit_none: none,
            ..ThinkingConfig::default()
        }
    }

    /// vLLM's `raw_custom_param(key)`: the model's own param, stripped,
    /// none when blank or "default".
    fn vllm_raw_param(&self, key: &str) -> Option<String> {
        let v = self.model.provider_params.as_ref()?.get(key)?;
        let s = match v {
            Value::String(s) => crate::ruby::strip(s).to_string(),
            Value::Null | Value::Bool(false) => return None,
            other => other.to_string(),
        };
        (!crate::ruby::is_blank(&s) && s != "default").then_some(s)
    }

    /// vLLM's `active_custom_param(key)`
    fn vllm_active_param(&self, key: &str) -> Option<String> {
        let v = self.custom.get(key)?;
        let s = match v {
            Value::String(s) => crate::ruby::strip(s).to_string(),
            Value::Bool(false) => return None,
            other => other.to_string(),
        };
        (!crate::ruby::is_blank(&s) && s != "default").then_some(s)
    }

    /// vLLM's `resolve_thinking_config`: the effort mapped to vLLM's four,
    /// or the model's reasoning_effort.
    fn vllm_thinking(&self, params: &Params) -> ThinkingConfig {
        let asked =
            ThinkingConfig::normalize_effort(params.get("thinking_effort").and_then(Value::as_str));
        let (effort, provider_effort) = match asked {
            Some(effort) => {
                let mapped = match effort.as_str() {
                    "none" => "none",
                    "minimal" | "low" => "low",
                    "medium" => "medium",
                    _ => "high",
                };
                (Some(effort), Some(mapped.to_string()))
            }
            None => {
                let raw = self.vllm_raw_param("reasoning_effort");
                (raw.clone(), raw)
            }
        };
        let Some(effort) = effort else {
            return ThinkingConfig::disabled();
        };
        let Some(provider_effort) =
            provider_effort.filter(|p| VLLM_REASONING_EFFORTS.contains(&p.as_str()))
        else {
            return ThinkingConfig::unsupported(Some(effort));
        };
        let none = provider_effort == "none";
        ThinkingConfig {
            canonical_effort: Some(effort),
            provider_effort: Some(provider_effort),
            enabled: !none,
            explicit_none: none,
            strip_temperature: !none,
            strip_top_p: !none,
            ..ThinkingConfig::default()
        }
    }

    /// vLLM's `thinking_template_flag(enabled)`: the reasoning parser's
    /// chat template kwarg.
    fn vllm_template_flag(&self, enabled: bool) -> Option<(&'static str, bool)> {
        let parser = self.vllm_active_param("reasoning_parser")?;
        if VLLM_ENABLE_THINKING_PARSERS.contains(&parser.as_str()) {
            Some(("enable_thinking", enabled))
        } else if VLLM_THINKING_PARSERS.contains(&parser.as_str()) {
            Some(("thinking", enabled))
        } else {
            None
        }
    }

    /// vLLM's `thinking_template_kwargs`
    fn vllm_template_kwargs(&self) -> Option<(&'static str, bool)> {
        if self.thinking.as_ref().is_some_and(|t| t.explicit_none) {
            return self.vllm_template_flag(false);
        }
        match self.vllm_active_param("thinking_override") {
            Some(o) if o == "on" || o == "off" => self.vllm_template_flag(o == "on"),
            Some(_) => None,
            None if self.custom.truthy("enable_thinking") => Some(("enable_thinking", true)),
            None => None,
        }
    }

    /// `normalized_model_name`: a dated snapshot's name without its date.
    fn normalized_model_name(&self) -> String {
        static SNAPSHOT: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"-\d{4}-\d{2}-\d{2}\z").expect("snapshot"));
        SNAPSHOT.replace(&self.model.name, "").into_owned()
    }

    /// `legacy_reasoning_effort`: the model's `reasoning_effort` param.
    fn legacy_reasoning_effort(&self) -> Option<String> {
        self.custom
            .str("reasoning_effort")
            .filter(|e| REASONING_EFFORTS.contains(e))
            .map(str::to_string)
    }

    /// `reasoning_mode`: the model's, standard or pro (pro is not one
    /// gpt-6.3-astra takes), for OpenAI's own models at a Responses URL
    /// only (`supports_reasoning_mode?`).
    fn reasoning_mode(&self) -> Option<String> {
        let mode = self.custom.str("reasoning_mode")?;
        let supported = self.model.provider == "open_ai"
            && self
                .model
                .url
                .as_deref()
                .unwrap_or_default()
                .contains("/v1/responses");
        if (mode == "pro" && self.normalized_model_name() == "gpt-6.3-astra")
            || !OPEN_AI_REASONING_MODES.contains(&mode)
            || !supported
        {
            return None;
        }
        Some(mode.to_string())
    }

    /// `reasoning_model?`
    fn reasoning_model(&self) -> bool {
        static NAME: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\A(o\d|gpt-[5-9])").expect("reasoning"));
        self.legacy_reasoning_effort().is_some()
            || self.reasoning_mode().is_some()
            || NAME.is_match(&self.normalized_model_name())
    }

    fn low_effort_floor_model(&self) -> bool {
        LOW_EFFORT_FLOOR_MODELS.contains(&self.normalized_model_name().as_str())
    }

    /// `open_ai_reasoning_output_reservation`
    fn reservation(&self, params: &Params, provider_effort: &str) -> Option<i64> {
        if provider_effort == "none" {
            return None;
        }
        if let Some(requested) = present_i(params.get("max_tokens")).filter(|t| *t > 0) {
            return Some(requested);
        }
        let model_max = i64::from(self.model.max_output_tokens.unwrap_or(0));
        if model_max > 0 {
            return Some(model_max);
        }
        Some(REASONING_OUTPUT_RESERVATION)
    }

    /// `resolve_thinking_config(model_params)`
    fn resolve_thinking_config(&self, params: &Params) -> ThinkingConfig {
        match self.flavor {
            Flavor::OpenRouter => return self.open_router_thinking(params),
            Flavor::Vllm => return self.vllm_thinking(params),
            Flavor::OpenAi | Flavor::Mistral | Flavor::Responses => {}
        }
        let mut effort =
            ThinkingConfig::normalize_effort(params.get("thinking_effort").and_then(Value::as_str));
        // Models that cannot reason (and compatible hosts) refuse it.
        if !self.reasoning_model() {
            effort = None;
        }
        let effort = effort.or_else(|| self.legacy_reasoning_effort());
        let Some(effort) = effort.filter(|e| !crate::ruby::is_blank(e)) else {
            if self.reasoning_mode().is_some()
                || self.low_effort_floor_model()
                || self.normalized_model_name() == "gpt-6-luna"
            {
                // `default_reasoning_mode_thinking_config`
                return ThinkingConfig {
                    enabled: true,
                    reserved_output_tokens: self.reservation(params, "medium"),
                    strip_temperature: true,
                    strip_top_p: true,
                    ..ThinkingConfig::default()
                };
            }
            return ThinkingConfig::disabled();
        };
        // `OPEN_AI_EFFORT_ALIASES`: "minimal" is not a tier everywhere.
        let mut provider_effort = if effort == "minimal" {
            "low".to_string()
        } else {
            effort.clone()
        };
        if provider_effort == "max"
            && MAX_TO_XHIGH_MODELS.contains(&self.normalized_model_name().as_str())
        {
            provider_effort = "xhigh".into();
        }
        if provider_effort == "none" && self.low_effort_floor_model() {
            provider_effort = "low".into();
        }
        if !REASONING_EFFORTS.contains(&provider_effort.as_str()) {
            return ThinkingConfig::unsupported(Some(effort));
        }
        let none = provider_effort == "none";
        ThinkingConfig {
            canonical_effort: Some(effort),
            reserved_output_tokens: self.reservation(params, &provider_effort),
            provider_effort: Some(provider_effort),
            enabled: !none,
            explicit_none: none,
            strip_temperature: !none,
            strip_top_p: !none,
            ..ThinkingConfig::default()
        }
    }

    /// `thinking_configured?`
    fn thinking_configured(&self) -> bool {
        self.thinking
            .as_ref()
            .is_some_and(|t| !t.unsupported && (t.enabled || t.explicit_none))
    }

    /// `service_tier`
    fn service_tier(&self) -> Option<String> {
        self.custom
            .str("service_tier")
            .filter(|t| ["auto", "flex", "priority"].contains(t))
            .map(str::to_string)
    }

    /// OpenAiResponses' `prepare_payload` from the shared start (model,
    /// params, messages): the reasoning, service tier and stream, then
    /// `convert_payload_to_responses_api!` (the messages as `input`, the
    /// output ceiling as `max_output_tokens`, no stream_options) and the
    /// encrypted reasoning asked back.
    fn responses_payload(&self, mut payload: Params, streaming: bool) -> Value {
        let mut reasoning = Params::new();
        reasoning.insert("summary".into(), json!("auto"));
        if let Some(effort) = self
            .thinking
            .as_ref()
            .and_then(|t| t.provider_effort.clone())
        {
            reasoning.insert("effort".into(), json!(effort));
        }
        if let Some(mode) = self.reasoning_mode() {
            reasoning.insert("mode".into(), json!(mode));
        }
        payload.insert("reasoning".into(), Value::Object(reasoning));
        if let Some(tier) = self.service_tier() {
            payload.insert("service_tier".into(), json!(tier));
        }
        if streaming {
            payload.insert("stream".into(), json!(true));
        }
        let messages = delete(&mut payload, "messages").unwrap_or(Value::Null);
        payload.insert("input".into(), messages);
        // `delete(:max_completion_tokens) || delete(:max_tokens)`: the
        // second is only deleted when the first is not there.
        let completion_tokens = match delete(&mut payload, "max_completion_tokens") {
            Some(v) if !v.is_null() => Some(v),
            _ => delete(&mut payload, "max_tokens").filter(|v| !v.is_null()),
        };
        if let Some(tokens) = completion_tokens {
            payload.insert("max_output_tokens".into(), tokens);
        }
        payload.insert("include".into(), json!(["reasoning.encrypted_content"]));
        Value::Object(payload)
    }

    fn apply_thinking_config(&self, mut params: Params) -> Params {
        if let Some(reserved) = self
            .thinking
            .as_ref()
            .and_then(|t| t.reserved_output_tokens)
        {
            params.insert("reserved_output_tokens".into(), json!(reserved));
        }
        params
    }
}

impl Provider for OpenAi<'_> {
    fn provider_id(&self) -> i32 {
        match self.flavor {
            Flavor::OpenAi | Flavor::OpenRouter | Flavor::Responses => provider::OPEN_AI,
            Flavor::Mistral => provider::MISTRAL,
            Flavor::Vllm => provider::VLLM,
        }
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

    fn prepare_model_params(&mut self, params: &Params) -> Params {
        self.thinking = Some(self.resolve_thinking_config(params));
        self.apply_thinking_config(params.clone())
    }

    fn apply_thinking(&mut self, params: Params) -> Params {
        if self.thinking.is_none() {
            self.thinking = Some(self.resolve_thinking_config(&params));
        }
        self.apply_thinking_config(params)
    }

    fn normalize_model_params(&self, mut params: Params) -> Params {
        if let Some(stop) = delete(&mut params, "stop_sequences") {
            params.insert("stop".into(), stop);
        }
        // OpenRouter's own: the sampling params the model refuses, nothing
        // renamed.
        if self.flavor == Flavor::OpenRouter {
            if self.custom.truthy("disable_top_p") {
                delete(&mut params, "top_p");
            }
            if self.custom.truthy("disable_temperature") {
                delete(&mut params, "temperature");
            }
            return params;
        }
        if self.thinking_configured() {
            strip_sampling_params(self.thinking.as_ref(), &mut params);
        } else {
            if self.custom.truthy("disable_top_p") {
                delete(&mut params, "top_p");
            }
            if self.custom.truthy("disable_temperature") {
                delete(&mut params, "temperature");
            }
        }
        // `max_tokens` is deprecated, but older OpenAI and Azure models
        // still need it; the reasoning models take max_completion_tokens.
        static RENAMED: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\A(?:o|gpt-[56])").expect("renamed"));
        // OpenAiResponses inherits OpenAiShared's, which renames nothing.
        if self.flavor != Flavor::Responses
            && RENAMED.is_match(&self.model.name)
            && let Some(max) = delete(&mut params, "max_tokens").filter(|v| !v.is_null())
        {
            params.insert("max_completion_tokens".into(), max);
        }
        params
    }

    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        _native_tool_support: bool,
        streaming: bool,
    ) -> Result<Value, AppError> {
        let messages = super::messages(prompt)?;
        let mut payload = Params::new();
        payload.insert("model".into(), json!(self.model.name));
        for (k, v) in params {
            payload.insert(k.clone(), v.clone());
        }
        payload.insert("messages".into(), json!(messages));
        if self.flavor == Flavor::Responses {
            return Ok(self.responses_payload(payload, streaming));
        }
        if let Some(effort) = self
            .thinking
            .as_ref()
            .and_then(|t| t.provider_effort.clone())
        {
            payload.insert("reasoning_effort".into(), json!(effort));
        }
        if let Some(tier) = self.service_tier() {
            payload.insert("service_tier".into(), json!(tier));
        }
        if streaming {
            payload.insert("stream".into(), json!(true));
            // Azure has no usage in its stream yet: the tokenizer counts.
            if self.model.provider == "open_ai" {
                payload.insert("stream_options".into(), json!({ "include_usage": true }));
            }
        }
        match self.flavor {
            Flavor::OpenRouter => {
                delete(&mut payload, "reasoning_effort");
                if self.thinking_configured()
                    && let Some(effort) = self
                        .thinking
                        .as_ref()
                        .and_then(|t| t.provider_effort.clone())
                {
                    payload.insert("reasoning".into(), json!({ "effort": effort }));
                }
                // `provider_params["provider_quantizations"]` and
                // `["provider_order"]`, comma separated.
                let list = |key: &str| -> Option<Vec<String>> {
                    let raw = self.model.provider_params.as_ref()?.get(key)?;
                    let s = raw.as_str()?;
                    (!crate::ruby::is_blank(s)).then(|| {
                        s.split(',')
                            .map(|p| crate::ruby::strip(p).to_string())
                            .collect()
                    })
                };
                let mut routing = Params::new();
                if let Some(q) = list("provider_quantizations") {
                    routing.insert("quantizations".into(), json!(q));
                }
                if let Some(o) = list("provider_order") {
                    routing.insert("order".into(), json!(o));
                }
                if !routing.is_empty() {
                    payload.insert("provider".into(), Value::Object(routing));
                }
            }
            Flavor::Vllm => {
                if streaming && !payload.contains_key("stream_options") {
                    payload.insert("stream_options".into(), json!({ "include_usage": true }));
                }
                if let Some((key, on)) = self.vllm_template_kwargs() {
                    let mut kwargs = Params::new();
                    kwargs.insert(key.into(), json!(on));
                    payload.insert("chat_template_kwargs".into(), Value::Object(kwargs));
                }
                // `apply_thinking_token_budget`
                let effort = self
                    .thinking
                    .as_ref()
                    .and_then(|t| t.provider_effort.as_deref());
                if self.vllm_active_param("reasoning_parser").is_some() && effort != Some("none") {
                    let budget = super::super::open_ai_message_processor::rb_to_i(
                        self.custom.get("thinking_token_budget"),
                    );
                    if budget > 0 {
                        payload.insert("thinking_token_budget".into(), json!(budget));
                    }
                }
            }
            Flavor::OpenAi | Flavor::Mistral | Flavor::Responses => {}
        }
        Ok(Value::Object(payload))
    }

    /// `model_uri`: the model's URL, or what its `srv://` one resolved to.
    fn url(&self) -> Result<String, AppError> {
        Ok(self
            .resolved_url
            .clone()
            .unwrap_or_else(|| self.model.url.clone().unwrap_or_default()))
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        let key = self.api_key.clone().unwrap_or_default();
        match self.flavor {
            Flavor::OpenRouter => {
                headers.push(("Authorization".into(), format!("Bearer {key}")));
                headers.push(("X-Title".into(), "Discourse AI".into()));
                headers.push(("HTTP-Referer".into(), "https://www.discourse.org/ai".into()));
                return headers;
            }
            Flavor::Vllm => {
                headers.push(("Referer".into(), self.base_url.clone()));
                if !crate::ruby::is_blank(&key) {
                    headers.push(("Authorization".into(), format!("Bearer {key}")));
                }
                return headers;
            }
            Flavor::OpenAi | Flavor::Mistral | Flavor::Responses => {}
        }
        if self.model.provider == "azure" {
            headers.push(("api-key".into(), key));
        } else {
            headers.push(("Authorization".into(), format!("Bearer {key}")));
            if let Some(org) = self
                .custom
                .to_s("organization")
                .filter(|o| !crate::ruby::is_blank(o))
            {
                headers.push(("OpenAI-Organization".into(), org));
            }
        }
        headers
    }

    fn reset_attempt(&mut self, _streaming: bool) {
        self.processor = Processor::for_flavor(self.flavor);
        self.decoder = JsonStreamDecoder::default();
    }

    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        let json: Value = serde_json::from_str(raw)?;
        Ok(match &mut self.processor {
            Processor::Chat(p) => p.process_message(&json),
            Processor::Responses(p) => p.process_message(&json),
        })
    }

    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError> {
        let parsed = self.decoder.push(chunk)?;
        Ok(match &mut self.processor {
            Processor::Chat(p) => parsed
                .iter()
                .flat_map(|json| p.process_streamed_message(json))
                .collect(),
            Processor::Responses(p) => parsed
                .iter()
                .filter_map(|json| p.process_streamed_message(json))
                .collect(),
        })
    }

    fn decode_chunk_finish(&mut self) -> Vec<Partial> {
        match &mut self.processor {
            Processor::Chat(p) => p.finish(),
            Processor::Responses(p) => p.finish(),
        }
    }

    fn final_log_update(&self, log: &mut AuditLog) {
        let (prompt, completion, cache_read, cache_write) = match &self.processor {
            Processor::Chat(p) => (
                p.prompt_tokens,
                p.completion_tokens,
                p.cache_read_tokens,
                p.cache_write_tokens,
            ),
            Processor::Responses(p) => (
                p.prompt_tokens,
                p.completion_tokens,
                p.cache_read_tokens,
                p.cache_write_tokens,
            ),
        };
        if let Some(t) = prompt {
            log.request_tokens = Some(t);
        }
        if let Some(t) = completion {
            log.response_tokens = Some(t);
        }
        if let Some(t) = cache_read {
            log.cache_read_tokens = Some(t);
        }
        if let Some(t) = cache_write {
            log.cache_write_tokens = Some(t);
        }
    }

    fn stop_reason(&self) -> Option<String> {
        match &self.processor {
            Processor::Chat(p) => p.stop_reason.clone(),
            Processor::Responses(p) => p.stop_reason.clone(),
        }
    }

    fn output_limit_reached(&self) -> bool {
        match &self.processor {
            Processor::Chat(p) => p.output_limit_reached(),
            Processor::Responses(p) => p.output_limit_reached(),
        }
    }

    fn reasoning_tokens(&self) -> Option<i64> {
        match &self.processor {
            Processor::Chat(p) => p.reasoning_tokens,
            Processor::Responses(p) => p.reasoning_tokens,
        }
    }

    fn thinking_config(&self) -> Option<&ThinkingConfig> {
        self.thinking.as_ref()
    }
}
