//! `DiscourseAi::Completions::Endpoints::Anthropic` (endpoints/anthropic.rb,
//! with AnthropicShared and AnthropicPromptCache): Anthropic's Messages
//! API. The model's name is mapped to its canonical API name, its output
//! ceiling is always sent (the configured one, else the known cap for the
//! model), and extended thinking comes from the call's effort or the
//! model's params: a token budget (`enable_reasoning`, `reasoning_tokens`)
//! or adaptive thinking, with the `effort` param as `output_config`.

use std::sync::LazyLock;

use serde_json::{Value, json};

use super::super::anthropic_message_processor::AnthropicMessageProcessor;
use super::super::dialects::{Dialect, Translated};
use super::super::json_stream_decoder::JsonStreamDecoder;
use super::super::open_ai_message_processor::{rb_to_i, truthy};
use super::super::partials::Partial;
use super::super::prompt::ToolChoice;
use super::super::thinking_config::ThinkingConfig;
use super::{
    CustomParams, OutputOptions, Params, Provider, delete, present, present_i,
    strip_sampling_params,
};
use crate::plugins::ai::audit_log::{AuditLog, provider};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;
use crate::{AppError, Unsupported};

/// `EFFORT_VALUES`
const EFFORT_VALUES: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// `THINKING_BUDGETS`
const THINKING_BUDGETS: [(&str, i64); 6] = [
    ("minimal", 1024),
    ("low", 4096),
    ("medium", 8192),
    ("high", 16_384),
    ("xhigh", 32_768),
    ("max", 32_768),
];
/// `MIN_THINKING_BUDGET`
const MIN_THINKING_BUDGET: i64 = 1024;
/// `MIN_VISIBLE_OUTPUT_TOKENS`
const MIN_VISIBLE_OUTPUT_TOKENS: i64 = 1024;
/// `MESSAGES_THINKING_TYPES_FOR_NONE`: leaving thinking out on these
/// models would turn adaptive thinking on.
const MESSAGES_THINKING_TYPES_FOR_NONE: [(&str, &str); 4] = [
    ("claude-haiku-5-5", "disabled"),
    ("claude-sonnet-5-5", "between_tools"),
    ("claude-opus-5-5", "adaptive"),
    ("claude-fable-5-2", "adaptive"),
];
/// `UNKNOWN_MODEL_MAX_OUTPUT_TOKENS`
const UNKNOWN_MODEL_MAX_OUTPUT_TOKENS: i64 = 64_000;
/// `CLAUDE_MODEL_ALIASES`
const CLAUDE_MODEL_ALIASES: [(&str, &str); 20] = [
    ("claude-2", "claude-2.1"),
    ("claude-instant-1", "claude-instant-1.2"),
    ("claude-instant", "claude-instant-1.2"),
    ("claude-3-haiku", "claude-3-haiku-20240307"),
    ("claude-3-sonnet", "claude-3-sonnet-20240229"),
    ("claude-3-opus", "claude-3-opus-20240229"),
    ("claude-3-5-sonnet", "claude-3-5-sonnet-20241022"),
    ("claude-3-5-sonnet-latest", "claude-3-5-sonnet-20241022"),
    ("claude-3-5-haiku", "claude-3-5-haiku-20241022"),
    ("claude-3-5-haiku-latest", "claude-3-5-haiku-20241022"),
    ("claude-3-7-sonnet", "claude-3-7-sonnet-20250219"),
    ("claude-3-7-sonnet-latest", "claude-3-7-sonnet-20250219"),
    ("claude-4-opus", "claude-opus-4-20250514"),
    ("claude-4-sonnet", "claude-sonnet-4-20250514"),
    ("claude-opus-4", "claude-opus-4-20250514"),
    ("claude-sonnet-4", "claude-sonnet-4-20250514"),
    ("claude-opus-4-1", "claude-opus-4-1-20250805"),
    ("claude-opus-4-5", "claude-opus-4-5-20251101"),
    ("claude-sonnet-4-5", "claude-sonnet-4-5-20250929"),
    ("claude-haiku-4-5", "claude-haiku-4-5-20251001"),
];

fn re(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).expect("a pattern")
}

pub struct Anthropic<'a> {
    model: &'a LlmModel,
    custom: &'a CustomParams,
    api_key: Option<String>,
    tokenizer: Tokenizer,
    thinking: Option<ThinkingConfig>,
    output: OutputOptions,
    /// `@forced_json_through_prefill`
    forced_json: bool,
    processor: AnthropicMessageProcessor,
    decoder: JsonStreamDecoder,
    /// AwsBedrock's Claude payload: Bedrock's version instead of the
    /// model, which the URL names, and no `stream`.
    bedrock: bool,
    /// `supports_anthropic_thinking?`: false for the Converse models that
    /// are not Claude, which take no thinking, effort or ceiling of its own.
    supports_thinking: bool,
}

impl<'a> Anthropic<'a> {
    pub fn new(
        model: &'a LlmModel,
        custom: &'a CustomParams,
        api_key: Option<String>,
        tokenizer: Tokenizer,
    ) -> Self {
        Anthropic {
            model,
            custom,
            api_key,
            tokenizer,
            thinking: None,
            output: OutputOptions::default(),
            forced_json: false,
            processor: AnthropicMessageProcessor::default(),
            decoder: JsonStreamDecoder::default(),
            bedrock: false,
            supports_thinking: true,
        }
    }

    /// AwsBedrock's Claude endpoint.
    pub fn bedrock(mut self) -> Self {
        self.bedrock = true;
        self
    }

    /// AwsBedrockConverse's, for a model whose name says it is Claude's or
    /// not (`supports_anthropic_thinking?`).
    pub fn converse(mut self, supports_thinking: bool) -> Self {
        self.bedrock = true;
        self.supports_thinking = supports_thinking;
        self
    }

    /// `processor.process_streamed_message(parsed_json)`
    pub fn process_streamed_json(&mut self, json: &Value) -> Result<Option<Partial>, AppError> {
        self.processor.process_streamed_message(json)
    }

    /// `bedrock_model_id`: the id Bedrock knows the model by; qualified
    /// ids, inference profiles and ARNs as they are.
    pub fn bedrock_model_id(&self) -> String {
        static QUALIFIED: LazyLock<regex::Regex> =
            LazyLock::new(|| re(r"(?i)\A(?:[a-z]{2,}\.)?anthropic\."));
        static DATED: LazyLock<regex::Regex> = LazyLock::new(|| re(r"\Aclaude-.+-\d{8}\z"));
        let raw = crate::ruby::strip(&self.model.name).to_string();
        if raw.starts_with("arn:") || QUALIFIED.is_match(&raw) {
            return raw;
        }
        let canonical = self.canonical_claude_model_name();
        match canonical.as_str() {
            "claude-2.1" => "anthropic.claude-v2:1".into(),
            "claude-instant-1.2" => "anthropic.claude-instant-v1".into(),
            "claude-3-5-sonnet-20241022" => "anthropic.claude-3-5-sonnet-20241022-v2:0".into(),
            "claude-opus-4-6" => "anthropic.claude-opus-4-6-v1".into(),
            c if DATED.is_match(c) => format!("anthropic.{c}-v1:0"),
            c if c.starts_with("claude-") => format!("anthropic.{c}"),
            _ => raw,
        }
    }

    /// `canonical_claude_model_name`: aliases and Bedrock-style ids
    /// (profile prefix, version suffix) to the API's name.
    pub fn canonical_claude_model_name(&self) -> String {
        static V2: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i)claude-v2(?::1)?\z"));
        static INSTANT: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i)claude-instant-v1\z"));
        static PREFIX: LazyLock<regex::Regex> =
            LazyLock::new(|| re(r"(?i)\A(?:[a-z]{2,}\.)?anthropic\."));
        static SUFFIX: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i)-v\d+(?::\d+)?\z"));
        let raw = crate::ruby::strip(&self.model.name);
        if V2.is_match(raw) {
            return "claude-2.1".into();
        }
        if INSTANT.is_match(raw) {
            return "claude-instant-1.2".into();
        }
        let stripped = PREFIX.replace(raw, "");
        let stripped = SUFFIX.replace(&stripped, "").into_owned();
        let lower = stripped.to_lowercase();
        CLAUDE_MODEL_ALIASES
            .iter()
            .find(|(from, _)| *from == lower)
            .map_or(stripped, |(_, to)| to.to_string())
    }

    fn bedrock_provider(&self) -> bool {
        matches!(
            self.model.provider.as_str(),
            "aws_bedrock" | "aws_bedrock_converse"
        )
    }

    /// `known_model_max_output_tokens`
    fn known_model_max_output_tokens(&self) -> Option<i64> {
        static K128: LazyLock<[regex::Regex; 2]> = LazyLock::new(|| {
            [
                re(r"claude-(?:fable|mythos|opus|sonnet|haiku)-5(?:-|\z)"),
                re(r"claude-opus-4-(?:[6-9]|\d{2,})(?:-|\z)"),
            ]
        });
        static SONNET_4_6: LazyLock<regex::Regex> =
            LazyLock::new(|| re(r"claude-sonnet-4-6(?:-|\z)"));
        static K64: LazyLock<[regex::Regex; 4]> = LazyLock::new(|| {
            [
                re(r"claude-(?:opus|sonnet|haiku)-4-5(?:-|\z)"),
                re(r"claude-sonnet-4(?:-|\z)"),
                re(r"claude-4-sonnet(?:-|\z)"),
                re(r"claude-3-7(?:-|\z)"),
            ]
        });
        static K32: LazyLock<[regex::Regex; 3]> = LazyLock::new(|| {
            [
                re(r"claude-opus-4-1(?:-|\z)"),
                re(r"claude-opus-4(?:-|\z)"),
                re(r"claude-4-opus(?:-|\z)"),
            ]
        });
        static K8: LazyLock<regex::Regex> = LazyLock::new(|| re(r"claude-3-5(?:-|\z)"));
        static K4: LazyLock<[regex::Regex; 3]> = LazyLock::new(|| {
            [
                re(r"claude-3(?:-|\z)"),
                re(r"claude-(?:v2|2)(?:[-.:]|\z)"),
                re(r"claude-instant"),
            ]
        });
        let name = self.canonical_claude_model_name().to_lowercase();
        let any = |list: &[regex::Regex]| list.iter().any(|r| r.is_match(&name));
        if any(&*K128) {
            Some(128_000)
        } else if SONNET_4_6.is_match(&name) {
            // Bedrock caps Sonnet 4.6 at 64k; the Anthropic API allows 128k.
            Some(if self.bedrock_provider() {
                64_000
            } else {
                128_000
            })
        } else if any(&*K64) {
            Some(64_000)
        } else if any(&*K32) {
            Some(32_000)
        } else if K8.is_match(&name) {
            Some(8_192)
        } else if any(&*K4) {
            Some(4_096)
        } else {
            None
        }
    }

    /// `effective_max_output_tokens`: the configured limit, else the
    /// model's known cap, else a generous guess that an admin's test
    /// would show to be wrong.
    pub(super) fn effective_max_output_tokens(&self) -> i64 {
        let configured = i64::from(self.model.max_output_tokens.unwrap_or(0));
        if configured > 0 {
            return configured;
        }
        self.known_model_max_output_tokens()
            .unwrap_or(UNKNOWN_MODEL_MAX_OUTPUT_TOKENS)
    }

    /// `messages_thinking_type_for_none`
    fn messages_thinking_type_for_none(&self) -> Option<&'static str> {
        if self.model.provider != "anthropic" {
            return None;
        }
        let name = self.canonical_claude_model_name();
        MESSAGES_THINKING_TYPES_FOR_NONE
            .iter()
            .find(|(m, _)| *m == name)
            .map(|(_, t)| *t)
    }

    /// `requires_adaptive_thinking?`
    fn requires_adaptive_thinking(&self) -> bool {
        self.messages_thinking_type_for_none().is_some() || self.custom.truthy("adaptive_thinking")
    }

    /// `adaptive_total_output_tokens`
    fn adaptive_total_output_tokens(&self, params: &Params) -> i64 {
        let limit = self.effective_max_output_tokens();
        match present_i(params.get("max_tokens")).filter(|t| *t > 0) {
            Some(requested) => requested.min(limit),
            None => limit,
        }
    }

    /// `budget_thinking_config`: the thinking budget and the visible
    /// output fitted under the model's ceiling, none when they cannot be.
    fn budget_thinking_config(
        &self,
        canonical_effort: &str,
        mut budget: i64,
        params: &Params,
    ) -> Option<ThinkingConfig> {
        let requested = present_i(params.get("max_tokens"));
        let limit = self.effective_max_output_tokens();
        let (visible, provider_output) =
            if truthy(params.get("max_tokens_is_total")) && requested.is_some_and(|r| r > 0) {
                let mut total = requested.unwrap_or(0);
                if limit > 0 {
                    total = total.min(limit);
                }
                // Small allocations turn optional thinking off rather than
                // inflate the request.
                if total <= MIN_THINKING_BUDGET {
                    return Some(ThinkingConfig::explicit_none());
                }
                let floor = MIN_VISIBLE_OUTPUT_TOKENS.min(total - MIN_THINKING_BUDGET);
                budget = budget.min(total - floor);
                (total - budget, total)
            } else if limit > 0 {
                if limit <= MIN_THINKING_BUDGET {
                    return None;
                }
                let max_visible = limit - MIN_THINKING_BUDGET;
                let floor = MIN_VISIBLE_OUTPUT_TOKENS.min(max_visible);
                let mut v = match requested.filter(|r| *r > 0) {
                    Some(r) => r,
                    None => limit - budget,
                };
                v = v.max(floor).min(max_visible);
                budget = budget.min(limit - v);
                if budget < MIN_THINKING_BUDGET {
                    return None;
                }
                (v, v + budget)
            } else {
                return None;
            };
        Some(ThinkingConfig {
            canonical_effort: Some(canonical_effort.into()),
            enabled: true,
            thinking_token_budget: Some(budget),
            visible_output_tokens: Some(visible),
            provider_output_tokens: Some(provider_output),
            reserved_output_tokens: Some(provider_output),
            strip_temperature: true,
            strip_top_p: true,
            ..ThinkingConfig::default()
        })
    }

    /// `provider_param_thinking_config`: adaptive thinking, or a budget
    /// from `enable_reasoning` and `reasoning_tokens`.
    fn provider_param_thinking_config(&self, params: &Params) -> Option<ThinkingConfig> {
        if !self.supports_thinking {
            return None;
        }
        if self.requires_adaptive_thinking() {
            let total = self.adaptive_total_output_tokens(params);
            return Some(ThinkingConfig {
                canonical_effort: Some("adaptive".into()),
                enabled: true,
                provider_effort: Some("adaptive".into()),
                provider_output_tokens: Some(total),
                reserved_output_tokens: Some(total),
                strip_temperature: true,
                strip_top_p: true,
                ..ThinkingConfig::default()
            });
        }
        if self.custom.truthy("enable_reasoning") {
            let budget = rb_to_i(self.custom.get("reasoning_tokens")).clamp(1024, 32_768);
            return Some(
                self.budget_thinking_config("custom", budget, params)
                    .unwrap_or_else(|| ThinkingConfig::unsupported(Some("custom".into()))),
            );
        }
        None
    }

    /// `resolve_thinking_config(model_params)`
    fn resolve_thinking_config(&self, params: &Params) -> ThinkingConfig {
        let Some(effort) =
            ThinkingConfig::normalize_effort(params.get("thinking_effort").and_then(Value::as_str))
        else {
            return self
                .provider_param_thinking_config(params)
                .unwrap_or_else(ThinkingConfig::disabled);
        };
        if !self.supports_thinking {
            return ThinkingConfig::unsupported(Some(effort));
        }
        let mut thinking_type = None;
        if effort == "none" {
            thinking_type = self.messages_thinking_type_for_none();
            if thinking_type.is_none() {
                return ThinkingConfig::explicit_none();
            }
        }
        if thinking_type.is_some() || self.requires_adaptive_thinking() {
            let thinking_type = thinking_type.unwrap_or("adaptive");
            let total = self.adaptive_total_output_tokens(params);
            // Low is the least effort Anthropic takes, thinking or not.
            let output_effort = if effort == "none" || effort == "minimal" {
                "low".to_string()
            } else {
                effort.clone()
            };
            return ThinkingConfig {
                canonical_effort: Some(effort),
                enabled: thinking_type != "disabled",
                provider_effort: Some(thinking_type.into()),
                output_effort: Some(output_effort),
                provider_output_tokens: Some(total),
                reserved_output_tokens: Some(total),
                strip_temperature: true,
                strip_top_p: true,
                ..ThinkingConfig::default()
            };
        }
        let Some(budget) = THINKING_BUDGETS
            .iter()
            .find(|(e, _)| *e == effort)
            .map(|(_, b)| *b)
        else {
            return ThinkingConfig::unsupported(Some(effort));
        };
        self.budget_thinking_config(&effort, budget, params)
            .unwrap_or_else(|| ThinkingConfig::unsupported(Some(effort)))
    }

    /// `apply_anthropic_thinking_config!(options)`
    pub(super) fn apply_thinking_to_options(&mut self, options: &mut Params) {
        if self.thinking.is_none() {
            self.thinking = Some(
                self.provider_param_thinking_config(&Params::new())
                    .unwrap_or_else(ThinkingConfig::disabled),
            );
        }
        let Some(config) = &self.thinking else {
            return;
        };
        if config.unsupported {
            return;
        }
        if config.explicit_none {
            delete(options, "thinking");
            return;
        }
        if let Some(effort) = &config.provider_effort {
            options.insert("thinking".into(), json!({ "type": effort }));
            if let Some(output) = &config.output_effort {
                options.insert("output_config".into(), json!({ "effort": output }));
            }
        } else if let Some(budget) = config.thinking_token_budget {
            options.insert(
                "thinking".into(),
                json!({ "type": "enabled", "budget_tokens": budget }),
            );
        }
        if let Some(total) = config.provider_output_tokens {
            options.insert("max_tokens".into(), json!(total));
        }
    }

    /// `default_options(dialect)`
    fn default_options(&mut self, native_tool_support: bool, has_tools: bool) -> Params {
        let mut options = Params::new();
        if self.bedrock {
            options.insert("anthropic_version".into(), json!("bedrock-2023-05-31"));
        } else {
            options.insert("model".into(), json!(self.canonical_claude_model_name()));
        }
        options.insert(
            "max_tokens".into(),
            json!(self.effective_max_output_tokens()),
        );
        self.apply_thinking_to_options(&mut options);
        // `apply_anthropic_effort_config!`: a per-call effort that resolved
        // to adaptive thinking wins over the model's `effort`.
        let call_effort = self
            .thinking
            .as_ref()
            .is_some_and(|t| t.output_effort.is_some());
        if !call_effort
            && let Some(effort) = self
                .custom
                .str("effort")
                .filter(|e| EFFORT_VALUES.contains(e))
        {
            options.insert("output_config".into(), json!({ "effort": effort }));
        }
        if !native_tool_support && has_tools {
            options.insert("stop_sequences".into(), json!(["</function_calls>"]));
        }
        options
    }

    /// `should_apply_prompt_caching?`: always, or with a tool result among
    /// the last five messages.
    fn should_apply_prompt_caching(&self, messages: &[Value]) -> bool {
        match self.custom.str("prompt_caching").unwrap_or("never") {
            "always" => true,
            "tool_results" => messages.iter().rev().take(5).any(|m| match &m["content"] {
                Value::Array(parts) => parts.iter().any(|c| c["type"] == "tool_result"),
                Value::Object(o) => o.get("type").is_some_and(|t| t == "tool_result"),
                _ => false,
            }),
            _ => false,
        }
    }

    fn apply_thinking_config(&self, mut params: Params) -> Params {
        if let Some(reserved) = self
            .thinking
            .as_ref()
            .and_then(|t| t.reserved_output_tokens)
        {
            params.insert("reserved_output_tokens".into(), json!(reserved));
        }
        // Prompt admission reserves what the endpoint can send.
        if self.supports_thinking && present_i(params.get("reserved_output_tokens")).is_none() {
            let reserved = params
                .get("max_tokens")
                .filter(|v| present_i(Some(v)).is_some())
                .cloned()
                .unwrap_or_else(|| json!(self.effective_max_output_tokens()));
            params.insert("reserved_output_tokens".into(), reserved);
        }
        params
    }
}

/// `apply_tool_choice`: a thinking model refuses a forced tool, so it is
/// asked in words (`inject_force_tool_guidance`).
fn apply_tool_choice(payload: &mut Params, choice: Option<&ToolChoice>) {
    let name = match choice {
        None => return,
        Some(ToolChoice::None) => {
            payload.insert("tool_choice".into(), json!({ "type": "none" }));
            return;
        }
        Some(ToolChoice::Tool(name)) => name,
    };
    let thinking = payload.get("thinking").and_then(|t| t["type"].as_str());
    if !matches!(thinking, Some("enabled" | "adaptive" | "between_tools")) {
        payload.insert(
            "tool_choice".into(),
            json!({ "type": "tool", "name": name }),
        );
        return;
    }
    let guidance = format!(
        "Important: You must respond by calling the '{name}' tool immediately. Do not respond with text."
    );
    let Some(Value::Array(messages)) = payload.get_mut("messages") else {
        return;
    };
    match messages.last_mut().filter(|m| m["role"] == "user") {
        Some(last) => match &mut last["content"] {
            Value::String(text) => text.push_str(&format!("\n\n{guidance}")),
            Value::Array(parts) => parts.push(json!({ "type": "text", "text": guidance })),
            _ => {}
        },
        None => messages.push(json!({ "role": "user", "content": guidance })),
    }
}

impl Provider for Anthropic<'_> {
    fn provider_id(&self) -> i32 {
        provider::ANTHROPIC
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

    /// The effective ceiling, sent whatever the call asked for when it
    /// asked for more or nothing.
    fn enforce_max_output_tokens(&self, value: Option<&Value>) -> Option<Value> {
        if !self.supports_thinking {
            // Base's: the model's own ceiling, when it has one.
            let limit = i64::from(self.model.max_output_tokens.unwrap_or(0));
            if limit > 0 {
                let asked = rb_to_i(value);
                if asked > limit || asked <= 0 {
                    return Some(json!(limit));
                }
            }
            return value.filter(|v| !v.is_null()).cloned();
        }
        let limit = self.effective_max_output_tokens();
        let asked = rb_to_i(value);
        if asked > limit || asked <= 0 {
            return Some(json!(limit));
        }
        value.cloned()
    }

    fn apply_thinking(&mut self, params: Params) -> Params {
        if self.thinking.is_none() {
            self.thinking = Some(self.resolve_thinking_config(&params));
        }
        self.apply_thinking_config(params)
    }

    fn normalize_model_params(&self, mut params: Params) -> Params {
        if self.messages_thinking_type_for_none().is_some() {
            for key in ["temperature", "top_p", "top_k"] {
                delete(&mut params, key);
            }
        } else if self.thinking.as_ref().is_some_and(|t| t.enabled) {
            strip_sampling_params(self.thinking.as_ref(), &mut params);
        } else {
            if self.custom.truthy("disable_top_p") {
                delete(&mut params, "top_p");
            }
            if self.custom.truthy("disable_temperature") {
                delete(&mut params, "temperature");
            }
        }
        params
    }

    fn disable_streaming(&self) -> bool {
        self.custom.truthy("disable_streaming")
    }

    /// The system prompt and the messages as Ruby prints them.
    fn prompt_size(&self, prompt: &Translated) -> usize {
        let Translated::Claude(p) = prompt else {
            return 0;
        };
        let text = format!(
            "{} {}",
            p.system_prompt.as_deref().unwrap_or(""),
            crate::plugins::ai::ruby_inspect_symbol_list(&p.messages)
        );
        self.tokenizer.size(&text)
    }

    fn configure(&mut self, output: OutputOptions) {
        self.output = output;
    }

    fn xml_tags_to_strip(&self, has_tools: bool) -> &'static [&'static str] {
        if has_tools {
            &[
                "thinking",
                "search_quality_reflection",
                "search_quality_score",
            ]
        } else {
            &[]
        }
    }

    fn forced_json_through_prefill(&self) -> bool {
        self.forced_json
    }

    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        dialect: &Dialect<'_>,
        streaming: bool,
    ) -> Result<Value, AppError> {
        let Translated::Claude(prompt) = prompt else {
            return Err(Unsupported("an OpenAI prompt sent to Anthropic").into());
        };
        self.forced_json = false;
        let mut payload =
            self.default_options(dialect.native_tool_support(), dialect.prompt.has_tools());
        for (k, v) in params.iter().filter(|(k, _)| *k != "response_format") {
            payload.insert(k.clone(), v.clone());
        }
        payload.insert("messages".into(), json!(prompt.messages));
        self.apply_thinking_to_options(&mut payload);
        if prompt.has_tools() {
            payload.insert("tools".into(), json!(prompt.tools));
            apply_tool_choice(&mut payload, prompt.tool_choice.as_ref());
        }
        if self.should_apply_prompt_caching(&prompt.messages)
            && let Some(Value::Array(messages)) = payload.get_mut("messages")
            && let Some(last) = messages.last_mut()
        {
            // `apply_anthropic_cache_control!`
            match &mut last["content"] {
                Value::String(text) => {
                    let text = std::mem::take(text);
                    last["content"] = json!([{
                        "type": "text",
                        "text": text,
                        "cache_control": { "type": "ephemeral" },
                    }]);
                }
                Value::Array(parts) => {
                    if let Some(Value::Object(part)) = parts.last_mut() {
                        part.insert("cache_control".into(), json!({ "type": "ephemeral" }));
                    }
                }
                _ => {}
            }
        }
        if let Some(system) = prompt
            .system_prompt
            .as_ref()
            .filter(|s| !crate::ruby::is_blank(s))
            && !truthy(payload.get("system"))
        {
            payload.insert("system".into(), json!(system));
        }
        if let Some(format) = params.get("response_format").filter(|f| present(f)) {
            if self.custom.truthy("disable_native_structured_output") {
                if let Some(Value::Array(messages)) = payload.get_mut("messages") {
                    messages.push(json!({ "role": "assistant", "content": "{" }));
                }
                self.forced_json = true;
            } else if let Some(schema) =
                Some(&format["json_schema"]["schema"]).filter(|s| present(s))
            {
                let output = payload.entry("output_config").or_insert_with(|| json!({}));
                output["format"] = json!({ "type": "json_schema", "schema": schema });
            }
        }
        if streaming && !self.bedrock {
            payload.insert("stream".into(), json!(true));
        }
        Ok(Value::Object(payload))
    }

    fn url(&self) -> Result<String, AppError> {
        Ok(self.model.url.clone().unwrap_or_default())
    }

    fn headers(&self) -> Vec<(String, String)> {
        vec![
            ("anthropic-version".into(), "2023-06-01".into()),
            ("x-api-key".into(), self.api_key.clone().unwrap_or_default()),
            ("content-type".into(), "application/json".into()),
        ]
    }

    fn reset_attempt(&mut self, _streaming: bool) {
        self.processor = AnthropicMessageProcessor::new(self.output);
        self.decoder = JsonStreamDecoder::default();
    }

    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        let json: Value = serde_json::from_str(raw)?;
        self.processor.process_message(&json)
    }

    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError> {
        let mut out = Vec::new();
        for json in self.decoder.push(chunk)? {
            if let Some(p) = self.processor.process_streamed_message(&json)? {
                out.push(p);
            }
        }
        Ok(out)
    }

    fn decode_chunk_finish(&mut self) -> Vec<Partial> {
        self.processor.finish()
    }

    fn final_log_update(&self, log: &mut AuditLog) {
        let set = |v: &Option<Value>| {
            v.as_ref()
                .filter(|v| truthy(Some(v)))
                .map(|v| rb_to_i(Some(v)))
        };
        if let Some(t) = set(&self.processor.input_tokens) {
            log.request_tokens = Some(t);
        }
        if let Some(t) = set(&self.processor.output_tokens) {
            log.response_tokens = Some(t);
        }
        if let Some(t) = set(&self.processor.cache_read_input_tokens) {
            log.cache_read_tokens = Some(t);
        }
        if let Some(t) = set(&self.processor.cache_creation_input_tokens) {
            log.cache_write_tokens = Some(t);
        }
    }

    fn stop_reason(&self) -> Option<String> {
        self.processor.stop_reason.clone()
    }

    fn output_limit_reached(&self) -> bool {
        self.processor.output_limit_reached()
    }

    fn reasoning_tokens(&self) -> Option<i64> {
        None
    }

    fn thinking_config(&self) -> Option<&ThinkingConfig> {
        self.thinking.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint<'a>(model: &'a LlmModel, custom: &'a CustomParams) -> Anthropic<'a> {
        Anthropic::new(model, custom, Some("k".into()), Tokenizer::Anthropic)
    }

    fn model(name: &str) -> LlmModel {
        LlmModel {
            provider: "anthropic".into(),
            name: name.into(),
            max_prompt_tokens: Some(200_000),
            ..LlmModel::new()
        }
    }

    #[test]
    fn names_map_to_the_api_and_their_caps() {
        let custom = CustomParams::default();
        let m = model("claude-sonnet-4-5");
        let e = endpoint(&m, &custom);
        assert_eq!(
            e.canonical_claude_model_name(),
            "claude-sonnet-4-5-20250929"
        );
        assert_eq!(e.effective_max_output_tokens(), 64_000);
        let m = model("us.anthropic.claude-3-5-haiku-20241022-v1:0");
        assert_eq!(
            endpoint(&m, &custom).canonical_claude_model_name(),
            "claude-3-5-haiku-20241022"
        );
        assert_eq!(endpoint(&m, &custom).effective_max_output_tokens(), 8_192);
        let m = model("my-model");
        assert_eq!(endpoint(&m, &custom).effective_max_output_tokens(), 64_000);
    }

    #[test]
    fn a_reasoning_budget_fits_under_the_ceiling() {
        let mut map = serde_json::Map::new();
        map.insert("enable_reasoning".into(), json!(true));
        map.insert("reasoning_tokens".into(), json!(10_000));
        let custom = CustomParams(map);
        let m = model("claude-sonnet-4-5");
        let mut e = endpoint(&m, &custom);
        let params = e.prepare_model_params(&Params::new());
        assert_eq!(params["reserved_output_tokens"], json!(64_000));
        let mut options = e.default_options(true, false);
        assert_eq!(
            options["thinking"],
            json!({"type": "enabled", "budget_tokens": 10_000})
        );
        assert_eq!(options["max_tokens"], json!(64_000));
        e.apply_thinking_to_options(&mut options);
        assert_eq!(options["max_tokens"], json!(64_000));
    }
}
