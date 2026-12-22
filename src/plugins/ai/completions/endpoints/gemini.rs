//! `DiscourseAi::Completions::Endpoints::Gemini` (endpoints/gemini.rb):
//! Google's Gemini API (generateContent, streamGenerateContent as SSE),
//! the key in the URL, every safety filter off, thinking as a level
//! (Gemini 3 and 4) or a token budget (`enable_thinking`,
//! `thinking_tokens`), a service tier, and errors and blocked prompts
//! read from inside a 200. `GoogleVertexAi` (google_vertex_ai.rb) is the
//! same over Vertex AI's URL, with a bearer token: the model's key, else
//! the machine's from the metadata server.
//!
//! Not ported: function calls, grounding and URL context thinking (tools,
//! ROADMAP 202b4), thought summaries (only the AI bot asks for thinking
//! output) and images in the answer.

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::super::dialects::Translated;
use super::super::partials::Partial;
use super::super::thinking_config::ThinkingConfig;
use super::{CustomParams, Params, Provider, delete};
use crate::plugins::ai::audit_log::{AuditLog, provider};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;
use crate::{AppError, Unsupported};

/// `METADATA_TOKEN_URL`
pub const METADATA_TOKEN_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";
/// `ADC_TOKEN_EXPIRY_BUFFER_SECONDS`
const ADC_TOKEN_EXPIRY_BUFFER_SECONDS: i64 = 60;
/// `MAX_RETRY_AFTER_SECONDS`
const MAX_RETRY_AFTER_SECONDS: f64 = 60.0;

/// The sampling and budget params Gemini 4 refuses.
const SAMPLING_AND_BUDGET_PARAMS: [&str; 7] = [
    "temperature",
    "top_p",
    "topP",
    "top_k",
    "topK",
    "thinking_budget",
    "thinkingBudget",
];

pub struct Gemini<'a> {
    model: &'a LlmModel,
    custom: &'a CustomParams,
    api_key: Option<String>,
    tokenizer: Tokenizer,
    /// GoogleVertexAi, with its bearer token.
    vertex: Option<String>,
    streaming: bool,
    thinking: Option<ThinkingConfig>,
    buffer: String,
    prompt_token_count: Option<i64>,
    thought_token_count: Option<i64>,
    candidate_token_count: Option<i64>,
    stop_reason: Option<String>,
    failure: Option<String>,
}

impl<'a> Gemini<'a> {
    pub fn new(
        model: &'a LlmModel,
        custom: &'a CustomParams,
        api_key: Option<String>,
        tokenizer: Tokenizer,
    ) -> Self {
        Gemini {
            model,
            custom,
            api_key,
            tokenizer,
            vertex: None,
            streaming: false,
            thinking: None,
            buffer: String::new(),
            prompt_token_count: None,
            thought_token_count: None,
            candidate_token_count: None,
            stop_reason: None,
            failure: None,
        }
    }

    /// GoogleVertexAi, with the bearer token it sends.
    pub fn vertex(mut self, access_token: String) -> Self {
        self.vertex = Some(access_token);
        self
    }

    /// `gemini_model_id`: the name and the URL, for the version checks.
    pub(super) fn model_id(&self) -> String {
        match &self.model.url {
            Some(url) => format!("{} {url}", self.model.name),
            None => self.model.name.clone(),
        }
    }

    pub(super) fn gemini_3(&self) -> bool {
        self.model_id().contains("gemini-3")
    }

    pub(super) fn gemini_4(&self) -> bool {
        self.model_id().contains("gemini-4-")
    }

    /// `requires_thinking_level?`
    pub(super) fn requires_thinking_level(&self) -> bool {
        self.gemini_4() || self.model_id().contains("gemini-3.8-flash")
    }

    /// `always_thinking_model?`
    fn always_thinking(&self) -> bool {
        self.gemini_3() && self.model_id().contains("-pro")
    }

    /// `thinking_level_for_effort(effort)`: the model family's levels.
    pub(super) fn thinking_level_for_effort(&self, effort: &str) -> Option<&'static str> {
        static HYDROGEN_NEON: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"gemini-4-(?:hydrogen|neon)\b").expect("gemini 4"));
        let base = match effort {
            "minimal" => "minimal",
            "low" => "low",
            "medium" => "medium",
            "high" | "xhigh" | "max" => "high",
            _ => return None,
        };
        let id = self.model_id();
        let without_minimal = if base == "minimal" { "low" } else { base };
        if HYDROGEN_NEON.is_match(&id) {
            Some(match effort {
                "xhigh" | "max" => "xhigh",
                _ => without_minimal,
            })
        } else if id.contains("gemini-3-pro") && !id.contains("gemini-3.1-pro") {
            Some(if without_minimal == "medium" {
                "high"
            } else {
                without_minimal
            })
        } else if id.contains("gemini-3-flash") || id.contains("gemini-3.1-flash-lite") {
            Some(base)
        } else if self.gemini_4() || self.gemini_3() {
            Some(without_minimal)
        } else {
            None
        }
    }

    fn level_config(canonical: String, level: &str) -> ThinkingConfig {
        ThinkingConfig {
            canonical_effort: Some(canonical),
            provider_effort: Some(level.to_string()),
            enabled: true,
            strip_temperature: true,
            ..ThinkingConfig::default()
        }
    }

    /// `legacy_thinking_config`: the model's thinking_level, or its
    /// enable_thinking and thinking_tokens.
    fn legacy_thinking_config(&self) -> Option<ThinkingConfig> {
        if let Some(level) = self.custom.to_s("thinking_level")
            && let Some(provider_level) = self.thinking_level_for_effort(&level)
        {
            return Some(Self::level_config(level, provider_level));
        }
        if !self.custom.truthy("enable_thinking") {
            return None;
        }
        if self.requires_thinking_level() {
            return Some(ThinkingConfig::disabled());
        }
        let tokens =
            super::super::open_ai_message_processor::rb_to_i(self.custom.get("thinking_tokens"))
                .clamp(0, 24_576);
        if tokens == 0 {
            return Some(ThinkingConfig::explicit_none());
        }
        Some(ThinkingConfig {
            canonical_effort: Some("custom".into()),
            enabled: true,
            thinking_token_budget: Some(tokens),
            strip_temperature: true,
            ..ThinkingConfig::default()
        })
    }

    /// `resolve_thinking_config(model_params)`
    fn resolve_thinking_config(&self, params: &Params) -> ThinkingConfig {
        let Some(effort) =
            ThinkingConfig::normalize_effort(params.get("thinking_effort").and_then(Value::as_str))
        else {
            return self
                .legacy_thinking_config()
                .unwrap_or_else(ThinkingConfig::disabled);
        };
        if effort == "none" {
            if self.requires_thinking_level() {
                return Self::level_config(effort, "low");
            }
            // Gemini 3 Pro models cannot turn thinking off at all.
            if self.always_thinking() {
                return ThinkingConfig::disabled();
            }
            return ThinkingConfig::explicit_none();
        }
        match self.thinking_level_for_effort(&effort) {
            Some(level) => Self::level_config(effort, level),
            None => ThinkingConfig::unsupported(Some(effort)),
        }
    }

    /// `apply_thinking_config_to_model_params`: Base's reservation, and
    /// Gemini 4's, whose window holds input, thinking and output.
    pub(super) fn apply_thinking_config(&self, mut params: Params) -> Params {
        if let Some(reserved) = self
            .thinking
            .as_ref()
            .and_then(|t| t.reserved_output_tokens)
        {
            params.insert("reserved_output_tokens".into(), json!(reserved));
        }
        if self.gemini_4() {
            let reserved = self
                .enforce_max_output_tokens(params.get("max_tokens"))
                .unwrap_or(json!(65_536));
            params.insert("reserved_output_tokens".into(), reserved);
        }
        params
    }

    /// `service_tier`
    pub(super) fn service_tier(&self) -> Option<String> {
        self.custom
            .str("service_tier")
            .filter(|t| ["standard", "flex", "priority"].contains(t))
            .map(str::to_string)
    }

    /// `check_for_failure!`: an error inside a 200 fails the call.
    fn check_for_failure(&mut self, parsed: &Value) -> bool {
        let error = &parsed["error"];
        if error.is_null() {
            if let Some(reason) = parsed["promptFeedback"]["blockReason"].as_str() {
                tracing::warn!(
                    "DiscourseAi::Completions::Endpoints::Gemini: prompt blocked by provider: {reason}"
                );
            }
            return false;
        }
        let message = match &error["message"] {
            Value::String(s) if !crate::ruby::is_blank(s) => s.clone(),
            _ => error.to_string(),
        };
        self.failure = Some(message);
        true
    }

    fn update_usage(&mut self, parsed: &Value) {
        let usage = &parsed["usageMetadata"];
        if !usage.is_object() {
            return;
        }
        if let Some(t) = super::samba_nova::count(&usage["promptTokenCount"]) {
            self.prompt_token_count = Some(t);
        }
        if let Some(t) = usage.get("thoughtsTokenCount") {
            self.thought_token_count = super::samba_nova::count(t);
        }
        if let Some(t) = super::samba_nova::count(&usage["candidatesTokenCount"]) {
            self.candidate_token_count = Some(t);
        }
    }

    /// One response object: its stop reason, then its parts' text.
    fn decode_object(&mut self, parsed: &Value) -> Result<Vec<Partial>, AppError> {
        self.update_usage(parsed);
        let candidate = &parsed["candidates"][0];
        if let Some(reason) = candidate["finishReason"]
            .as_str()
            .or_else(|| parsed["promptFeedback"]["blockReason"].as_str())
        {
            self.stop_reason = Some(reason.to_string());
        }
        let mut out = Vec::new();
        for part in candidate["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            // Thought summaries are output only when asked for.
            if super::super::open_ai_message_processor::truthy(part.get("thought")) {
                continue;
            }
            if part.get("functionCall").is_some() {
                return Err(Unsupported("Gemini's function calls (tools, ROADMAP 202b4)").into());
            }
            if part.get("inlineData").is_some() {
                return Err(Unsupported("images in a Gemini answer").into());
            }
            match &part["text"] {
                Value::String(s) if s.is_empty() => {}
                Value::String(s) => out.push(Partial::Text(s.clone())),
                Value::Null => {}
                other => out.push(Partial::Text(other.to_string())),
            }
        }
        Ok(out)
    }
}

/// `GoogleVertexAi.adc_token`: the metadata server's token, cached in the
/// process until a minute before it expires.
pub async fn adc_token(config: &crate::config::Config) -> Option<String> {
    static CACHE: LazyLock<Mutex<Option<(String, Instant)>>> = LazyLock::new(Mutex::default);
    if let Ok(cache) = CACHE.lock()
        && let Some((token, until)) = cache.as_ref()
        && Instant::now() < *until
    {
        return Some(token.clone());
    }
    let url = super::base::remap_host(config, METADATA_TOKEN_URL);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?;
    let response = match client
        .get(&url)
        .header("Metadata-Flavor", "Google")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("DiscourseAi::GoogleVertexAi: Failed to fetch ADC token: {e}");
            return None;
        }
    };
    if !response.status().is_success() {
        tracing::warn!(
            "DiscourseAi::GoogleVertexAi: ADC token request failed with status {}",
            response.status().as_u16()
        );
        return None;
    }
    let payload: Value = serde_json::from_slice(&response.bytes().await.ok()?).ok()?;
    let token = payload["access_token"]
        .as_str()
        .filter(|t| !crate::ruby::is_blank(t))?
        .to_string();
    let expires_in = super::super::open_ai_message_processor::rb_to_i(payload.get("expires_in"))
        - ADC_TOKEN_EXPIRY_BUFFER_SECONDS;
    if expires_in <= 0 {
        return None;
    }
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((
            token.clone(),
            Instant::now() + Duration::from_secs(expires_in as u64),
        ));
    }
    Some(token)
}

impl Provider for Gemini<'_> {
    fn provider_id(&self) -> i32 {
        provider::GEMINI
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
        let truthy =
            |p: &Params, k: &str| super::super::open_ai_message_processor::truthy(p.get(k));
        if truthy(&params, "stop_sequences")
            && let Some(v) = delete(&mut params, "stop_sequences")
        {
            params.insert("stopSequences".into(), v);
        }
        if truthy(&params, "max_tokens")
            && let Some(v) = delete(&mut params, "max_tokens")
        {
            params.insert("maxOutputTokens".into(), v);
        }
        if truthy(&params, "top_p")
            && let Some(v) = delete(&mut params, "top_p")
        {
            params.insert("topP".into(), v);
        }
        let thinking_enabled = self.thinking.as_ref().is_some_and(|t| t.enabled);
        if thinking_enabled || self.custom.truthy("disable_temperature") {
            delete(&mut params, "temperature");
        }
        if self.custom.truthy("disable_top_p") {
            delete(&mut params, "topP");
        }
        // `strip_sampling_and_budget_params!`
        if self.requires_thinking_level() {
            for key in SAMPLING_AND_BUDGET_PARAMS {
                delete(&mut params, key);
            }
        }
        params
    }

    /// `prompt.to_s`: the translated prompt as Ruby prints it.
    fn prompt_size(&self, prompt: &Translated) -> usize {
        let Translated::Gemini {
            messages,
            system_instruction,
        } = prompt
        else {
            return 0;
        };
        let text = crate::plugins::ai::ruby_inspect_symbol(
            &json!({ "messages": messages, "system_instruction": system_instruction }),
        );
        self.tokenizer.size(&text)
    }

    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        _native_tool_support: bool,
        streaming: bool,
    ) -> Result<Value, AppError> {
        let Translated::Gemini {
            messages,
            system_instruction,
        } = prompt
        else {
            return Err(Unsupported("a prompt in another dialect's shape for Gemini").into());
        };
        if params.contains_key("response_format") {
            return Err(Unsupported("structured output (response_format)").into());
        }
        self.streaming = streaming;
        let safety: Vec<Value> = [
            "HARASSMENT",
            "SEXUALLY_EXPLICIT",
            "HATE_SPEECH",
            "DANGEROUS_CONTENT",
        ]
        .iter()
        .map(|c| json!({ "category": format!("HARM_CATEGORY_{c}"), "threshold": "BLOCK_NONE" }))
        .collect();
        let mut generation = Params::new();
        for (k, v) in params {
            generation.insert(k.clone(), v.clone());
        }
        // `apply_thinking_config!`
        if let Some(t) = self.thinking.as_ref().filter(|t| !t.unsupported) {
            if t.explicit_none {
                generation.insert("thinkingConfig".into(), json!({ "thinkingBudget": 0 }));
            } else if let Some(level) = t
                .provider_effort
                .as_deref()
                .filter(|l| !crate::ruby::is_blank(l))
            {
                let level = if self.gemini_4() {
                    level.to_uppercase()
                } else {
                    level.to_string()
                };
                generation.insert("thinkingConfig".into(), json!({ "thinkingLevel": level }));
            } else if let Some(budget) = t.thinking_token_budget {
                generation.insert("thinkingConfig".into(), json!({ "thinkingBudget": budget }));
            }
        }
        let mut payload = Params::new();
        payload.insert("generationConfig".into(), Value::Object(generation));
        payload.insert("safetySettings".into(), json!(safety));
        payload.insert("contents".into(), json!(messages));
        if let Some(system) = system_instruction
            .as_deref()
            .filter(|s| !crate::ruby::is_blank(s))
        {
            payload.insert(
                "systemInstruction".into(),
                json!({ "role": "system", "parts": [{ "text": system }] }),
            );
        }
        if let Some(tier) = self.service_tier() {
            payload.insert("serviceTier".into(), json!(tier));
        }
        Ok(Value::Object(payload))
    }

    fn url(&self) -> Result<String, AppError> {
        if self.vertex.is_some() {
            // GoogleVertexAi#model_uri
            let project = self.custom.to_s("project_id").unwrap_or_default();
            let region = self.custom.to_s("region").unwrap_or_default();
            let name = self
                .model
                .name
                .strip_prefix("google/")
                .unwrap_or(&self.model.name);
            let host = if region == "global" {
                "https://aiplatform.googleapis.com".to_string()
            } else {
                format!("https://{region}-aiplatform.googleapis.com")
            };
            let base = format!(
                "{host}/v1/projects/{project}/locations/{region}/publishers/google/models/{name}"
            );
            return Ok(if self.streaming {
                format!("{base}:streamGenerateContent?alt=sse")
            } else {
                format!("{base}:generateContent")
            });
        }
        let url = self.model.url.clone().unwrap_or_default();
        let key = self.api_key.clone().unwrap_or_default();
        Ok(if self.streaming {
            format!("{url}:streamGenerateContent?key={key}&alt=sse")
        } else {
            format!("{url}:generateContent?key={key}")
        })
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        if let Some(token) = &self.vertex {
            headers.push(("Authorization".into(), format!("Bearer {token}")));
        }
        headers
    }

    fn reset_attempt(&mut self, _streaming: bool) {
        self.buffer.clear();
        self.prompt_token_count = None;
        self.thought_token_count = None;
        self.candidate_token_count = None;
        self.stop_reason = None;
        self.failure = None;
    }

    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        let json: Value = serde_json::from_str(raw)?;
        if self.check_for_failure(&json) {
            return Ok(Vec::new());
        }
        self.decode_object(&json)
    }

    /// `GeminiStreamingDecoder#decode`: SSE events split on blank lines,
    /// `data: {` ones parsed, the last that is not (or does not parse)
    /// kept for the next chunk.
    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError> {
        static EVENT_BREAK: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\r?\n\r?\n").expect("event break"));
        self.buffer.push_str(chunk);
        let buffer = std::mem::take(&mut self.buffer);
        let mut pieces: Vec<&str> = EVENT_BREAK.split(&buffer).collect();
        // `String#split` drops trailing empty pieces.
        while pieces.last().is_some_and(|p| p.is_empty()) {
            pieces.pop();
        }
        let mut keep_last: Option<String> = None;
        let mut parsed = Vec::new();
        for piece in pieces {
            let line = piece.trim_start_matches(['\r', '\n']);
            if let Some(body) = line.strip_prefix("data: ")
                && body.starts_with('{')
                && let Ok(v) = serde_json::from_str::<Value>(body)
            {
                parsed.push(v);
                continue;
            }
            keep_last = Some(line.to_string());
        }
        self.buffer = keep_last.unwrap_or_default();
        let mut out = Vec::new();
        for json in parsed {
            if self.check_for_failure(&json) {
                return Ok(Vec::new());
            }
            out.extend(self.decode_object(&json)?);
        }
        Ok(out)
    }

    fn take_failure(&mut self) -> Option<String> {
        self.failure.take()
    }

    /// Google's RetryInfo: `"retryDelay": "12s"` in the error's details.
    fn retry_delay_from_body(&self, body: &str) -> Option<f64> {
        if crate::ruby::is_blank(body) || body.len() >= 10_000 {
            return None;
        }
        let json: Value = serde_json::from_str(body).ok()?;
        let info = json["error"]["details"]
            .as_array()?
            .iter()
            .find(|d| d["@type"] == "type.googleapis.com/google.rpc.RetryInfo")?;
        let raw = info["retryDelay"].as_str()?;
        static DELAY: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\A(\d+(?:\.\d+)?)s\z").expect("retry delay"));
        let seconds: f64 = DELAY.captures(raw)?[1].parse().ok()?;
        (seconds > 0.0).then(|| seconds.min(MAX_RETRY_AFTER_SECONDS))
    }

    fn final_log_update(&self, log: &mut AuditLog) {
        if let Some(t) = self.prompt_token_count {
            log.request_tokens = Some(t);
        }
        if self.candidate_token_count.is_some() || self.thought_token_count.is_some() {
            log.response_tokens = Some(
                self.candidate_token_count.unwrap_or(0) + self.thought_token_count.unwrap_or(0),
            );
        }
    }

    fn stop_reason(&self) -> Option<String> {
        self.stop_reason.clone()
    }

    fn output_limit_reached(&self) -> bool {
        self.stop_reason.as_deref() == Some("MAX_TOKENS")
    }

    fn reasoning_tokens(&self) -> Option<i64> {
        self.thought_token_count
    }

    fn thinking_config(&self) -> Option<&ThinkingConfig> {
        self.thinking.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(name: &str) -> LlmModel {
        LlmModel {
            provider: "google".into(),
            name: name.into(),
            url: Some("https://generativelanguage.googleapis.com/v1beta/models/x".into()),
            max_prompt_tokens: Some(1_000_000),
            ..LlmModel::new()
        }
    }

    #[test]
    fn levels_follow_the_model_family() {
        let custom = CustomParams::default();
        let m = model("gemini-3-pro-preview");
        let g = Gemini::new(&m, &custom, None, Tokenizer::OpenAi);
        assert_eq!(g.thinking_level_for_effort("medium"), Some("high"));
        assert_eq!(g.thinking_level_for_effort("minimal"), Some("low"));
        let m = model("gemini-3-flash");
        let g = Gemini::new(&m, &custom, None, Tokenizer::OpenAi);
        assert_eq!(g.thinking_level_for_effort("minimal"), Some("minimal"));
        let m = model("gemini-2.5-flash");
        let g = Gemini::new(&m, &custom, None, Tokenizer::OpenAi);
        assert_eq!(g.thinking_level_for_effort("high"), None);
    }

    #[test]
    fn streams_split_on_blank_lines() {
        let custom = CustomParams::default();
        let m = model("gemini-2.5-flash");
        let mut g = Gemini::new(&m, &custom, None, Tokenizer::OpenAi);
        let a = r#"data: {"candidates":[{"content":{"parts":[{"text":"1 + 1"}]}}]}"#;
        let got = g
            .decode_chunk(&format!("{a}\r\n\r\ndata: {{\"cand"))
            .unwrap();
        assert_eq!(got, vec![Partial::Text("1 + 1".into())]);
        let got = g
            .decode_chunk("idates\":[{\"content\":{\"parts\":[{\"text\":\" = 2\"}]},\"finishReason\":\"STOP\"}]}\r\n\r\n")
            .unwrap();
        assert_eq!(got, vec![Partial::Text(" = 2".into())]);
        assert_eq!(g.stop_reason.as_deref(), Some("STOP"));
    }

    #[test]
    fn retry_info_asks_for_a_wait() {
        let custom = CustomParams::default();
        let m = model("gemini-2.5-flash");
        let g = Gemini::new(&m, &custom, None, Tokenizer::OpenAi);
        let body = r#"{"error":{"code":429,"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"12s"}]}}"#;
        assert_eq!(g.retry_delay_from_body(body), Some(12.0));
    }
}
