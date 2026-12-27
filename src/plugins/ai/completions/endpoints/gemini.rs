//! `DiscourseAi::Completions::Endpoints::Gemini` (endpoints/gemini.rb):
//! Google's Gemini API (generateContent, streamGenerateContent as SSE),
//! the key in the URL, every safety filter off, thinking as a level
//! (Gemini 3 and 4) or a token budget (`enable_thinking`,
//! `thinking_tokens`), a service tier, and errors and blocked prompts
//! read from inside a 200. `GoogleVertexAi` (google_vertex_ai.rb) is the
//! same over Vertex AI's URL, with a bearer token: the model's key, else
//! the machine's from the metadata server.
//! Function calls, what Google searched and fetched for the answer, the
//! thoughts' summaries and signatures and the images in the answer are
//! read from its parts.

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::super::dialects::{Dialect, Translated};
use super::super::open_ai_message_processor::truthy;
use super::super::partials::{Partial, Thinking, ToolCall};
use super::super::prompt::ToolChoice;
use super::super::thinking_config::ThinkingConfig;
use super::{CustomParams, OutputOptions, Params, Provider, delete, present};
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
    output: OutputOptions,
    /// `@include_thought_summaries`
    include_thought_summaries: bool,
    tool_index: usize,
    batch_token: Option<String>,
    thought_summary: String,
    /// `@thought_signature_parts` not told yet.
    signature_parts: Vec<Value>,
    told_grounding: bool,
    told_url_context: bool,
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
            output: OutputOptions::default(),
            include_thought_summaries: false,
            tool_index: 0,
            batch_token: None,
            thought_summary: String::new(),
            signature_parts: Vec::new(),
            told_grounding: false,
            told_url_context: false,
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

    /// `candidate` of one response object, its stop reason and usage read.
    fn decode_object(&mut self, parsed: &Value) -> Vec<Partial> {
        self.update_usage(parsed);
        let candidate = &parsed["candidates"][0];
        if let Some(reason) = candidate["finishReason"]
            .as_str()
            .or_else(|| parsed["promptFeedback"]["blockReason"].as_str())
        {
            self.stop_reason = Some(reason.to_string());
        }
        let empty = Vec::new();
        let parts = candidate["content"]["parts"].as_array().unwrap_or(&empty);
        // `current_batch_token_for`: consecutive objects with calls are
        // one batch, answered together.
        if parts.iter().any(|p| present(&p["functionCall"])) {
            self.batch_token
                .get_or_insert_with(|| crate::auth::oauth2::random_hex(8));
        } else {
            self.batch_token = None;
        }
        let mut out = self.decode_parts(parts);
        out.extend(self.native_tool_thinkings(candidate, parts));
        out
    }

    /// `decode_parts(parts, batch_token:, streaming:)`
    fn decode_parts(&mut self, parts: &[Value]) -> Vec<Partial> {
        let mut out = Vec::new();
        if !self.streaming {
            self.tool_index = 0;
        }
        for part in parts {
            if truthy(part.get("thought")) {
                let text = part["text"].as_str().unwrap_or_default();
                if self.output.thinking && !crate::ruby::is_blank(text) {
                    if self.streaming {
                        self.thought_summary.push_str(text);
                    }
                    out.push(thinking(Some(text.to_string()), self.streaming, None));
                }
                continue;
            }
            if self.streaming {
                out.extend(self.finish_thought_summary());
            }
            let call = &part["functionCall"];
            if truthy(Some(call)) {
                let mut tool = ToolCall::numbered(self.tool_index, call, "args");
                self.tool_index += 1;
                let signature = [&part["thoughtSignature"], &part["thought_signature"]]
                    .into_iter()
                    .find(|s| truthy(Some(s)));
                if let Some(signature) = signature {
                    tool.provider_data
                        .insert("thought_signature".into(), signature.clone());
                }
                if let Some(token) = &self.batch_token {
                    tool.provider_data.insert("batch_id".into(), json!(token));
                }
                out.push(Partial::ToolCall(tool));
            } else if truthy(part.get("inlineData")) {
                let data = &part["inlineData"];
                out.extend(media(&data["mimeType"], &data["data"]));
            } else {
                match &part["text"] {
                    Value::Null => {}
                    Value::String(s) if s.is_empty() => {}
                    Value::String(s) => out.push(Partial::Text(s.clone())),
                    other => out.push(Partial::Text(other.to_string())),
                }
            }
        }
        out
    }

    /// `finish_thought_summary`: the streamed summary, whole.
    fn finish_thought_summary(&mut self) -> Option<Partial> {
        let summary = std::mem::take(&mut self.thought_summary);
        (!crate::ruby::is_blank(&summary)).then(|| thinking(Some(summary), false, None))
    }

    /// `native_tool_thinkings_from_candidate`: what Google searched and
    /// fetched, each told once, with the signatures of the parts so far.
    fn native_tool_thinkings(&mut self, candidate: &Value, parts: &[Value]) -> Vec<Partial> {
        if !self.output.thinking || !present(candidate) {
            return Vec::new();
        }
        // `track_thought_signature_parts`
        for part in parts {
            if truthy(part.get("functionCall")) || !present(&part["thoughtSignature"]) {
                continue;
            }
            let mut signed = json!({
                "text": part["text"].as_str().unwrap_or_default(),
                "thoughtSignature": part["thoughtSignature"],
            });
            if let Some(thought) = part.get("thought") {
                signed["thought"] = thought.clone();
            }
            self.signature_parts.push(signed);
        }
        let mut out = Vec::new();
        let grounding = &candidate["groundingMetadata"];
        if present(grounding) && !self.told_grounding {
            let mut kept = Params::new();
            for key in ["webSearchQueries", "groundingChunks", "groundingSupports"] {
                if !grounding[key].is_null() {
                    kept.insert(key.into(), grounding[key].clone());
                }
            }
            if !kept.is_empty() {
                let queries: Vec<&str> = grounding["webSearchQueries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|q| !crate::ruby::is_blank(q))
                    .collect();
                let message =
                    (!queries.is_empty()).then(|| format!("Web search: {}", queries.join(", ")));
                self.told_grounding = true;
                let info = self.provider_info(Some(("grounding_metadata", Value::Object(kept))));
                out.push(thinking(message, false, info));
            }
        }
        let fetched = &candidate["urlContextMetadata"];
        if present(fetched) && !self.told_url_context {
            let urls: Vec<&str> = fetched["urlMetadata"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|u| u["retrievedUrl"].as_str())
                .collect();
            let message = if urls.is_empty() {
                "Web fetch".to_string()
            } else {
                format!("Web fetch: {}", urls.join(", "))
            };
            self.told_url_context = true;
            let info = self.provider_info(Some(("url_context_metadata", fetched.clone())));
            out.push(thinking(Some(message), false, info));
        }
        if out.is_empty()
            && let Some(info) = self.provider_info(None)
        {
            out.push(thinking(None, false, Some(info)));
        }
        out
    }

    /// `gemini_provider_info(**info)`, with the signed parts not told yet.
    fn provider_info(&mut self, info: Option<(&str, Value)>) -> Option<Value> {
        let mut out = Params::new();
        if let Some((key, value)) = info {
            out.insert(key.into(), value);
        }
        let signed = std::mem::take(&mut self.signature_parts);
        if !signed.is_empty() {
            out.insert("thought_signature_parts".into(), json!(signed));
        }
        (!out.is_empty()).then_some(Value::Object(out))
    }
}

/// A Thinking with Gemini's `provider_info`.
fn thinking(message: Option<String>, partial: bool, info: Option<Value>) -> Partial {
    let mut provider_info = Params::new();
    if let Some(info) = info {
        provider_info.insert("gemini".into(), info);
    }
    Partial::Thinking(Thinking::new(message, partial, provider_info))
}

/// `inline_data_to_upload_markdown(inline_data)`, before the upload.
pub fn media(mime_type: &Value, data: &Value) -> Option<Partial> {
    Some(Partial::Media {
        mime_type: mime_type.as_str()?.to_string(),
        data: data.as_str()?.to_string(),
    })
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
    /// A model that draws answers with its images.
    fn max_response_bytes(&self) -> usize {
        static IMAGE: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\bimage\b").expect("a valid pattern"));
        if IMAGE.is_match(&self.model_id()) {
            crate::plugins::ai::completions::upload_encoder::MAX_IMAGE_RESPONSE_BYTES
        } else {
            5 * 1024 * 1024
        }
    }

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
        self.include_thought_summaries =
            self.output.thinking && truthy(params.get("include_thought_summaries"));
        self.apply_thinking_config(params)
    }

    fn configure(&mut self, output: OutputOptions) {
        self.output = output;
    }

    fn normalize_model_params(&self, mut params: Params) -> Params {
        // Kept only where Rails keeps it: a call that hides thinking.
        if self.output.thinking {
            delete(&mut params, "include_thought_summaries");
        }
        let truthy = |p: &Params, k: &str| truthy(p.get(k));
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
        dialect: &Dialect<'_>,
        streaming: bool,
    ) -> Result<Value, AppError> {
        let Translated::Gemini {
            messages,
            system_instruction,
        } = prompt
        else {
            return Err(Unsupported("a prompt in another dialect's shape for Gemini").into());
        };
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
        for (k, v) in params.iter().filter(|(k, _)| *k != "response_format") {
            generation.insert(k.clone(), v.clone());
        }
        if let Some(Value::Object(schema)) = params
            .get("response_format")
            .map(|f| &f["json_schema"]["schema"])
            .filter(|s| present(s))
        {
            let mut schema = schema.clone();
            delete(&mut schema, "additionalProperties");
            generation.insert("responseSchema".into(), Value::Object(schema));
            generation.insert("responseMimeType".into(), json!("application/json"));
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
        if self.include_thought_summaries
            && !self.thinking.as_ref().is_some_and(|t| t.explicit_none)
        {
            let config = generation
                .entry("thinkingConfig")
                .or_insert_with(|| json!({}));
            config["includeThoughts"] = json!(true);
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
        if dialect.native_tool_support()
            && let Some(tools) = dialect.tools().filter(present)
        {
            // Only function declarations take the config: Google refuses it
            // with nothing but its own tools.
            let functions = tools
                .as_array()
                .is_some_and(|t| t.iter().any(|t| present(&t["function_declarations"])));
            payload.insert("tools".into(), tools);
            if functions {
                let config = match &dialect.prompt.tool_choice {
                    None => json!({ "mode": "AUTO" }),
                    Some(ToolChoice::None) => json!({ "mode": "NONE" }),
                    Some(ToolChoice::Tool(name)) => {
                        json!({ "mode": "ANY", "allowed_function_names": [name] })
                    }
                };
                payload.insert(
                    "tool_config".into(),
                    json!({ "function_calling_config": config }),
                );
            }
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
        self.tool_index = 0;
        self.batch_token = None;
        self.thought_summary.clear();
        self.signature_parts.clear();
        self.told_grounding = false;
        self.told_url_context = false;
    }

    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        let json: Value = serde_json::from_str(raw)?;
        if self.check_for_failure(&json) {
            return Ok(Vec::new());
        }
        Ok(self.decode_object(&json))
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
            out.extend(self.decode_object(&json));
        }
        Ok(out)
    }

    fn decode_chunk_finish(&mut self) -> Vec<Partial> {
        self.finish_thought_summary().into_iter().collect()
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
