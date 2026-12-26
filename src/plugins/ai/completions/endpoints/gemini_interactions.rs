//! `DiscourseAi::Completions::Endpoints::GeminiInteractions`
//! (endpoints/gemini_interactions.rb): Google's Interactions API, Gemini's
//! endpoint with a stateless request (`store: false`, the conversation
//! sent each time), the key in an `x-goog-api-key` header, the model's
//! URL as it is, thinking as a flat `thinking_level` in
//! `generation_config`, and failures read from the interaction's status,
//! whole or as stream events (GeminiInteractionsMessageProcessor).
//!
//! Function tools and Google's own go in together, with a tool choice in
//! the generation config; structured output is a `response_format`.

use std::sync::LazyLock;

use serde_json::{Value, json};

use super::super::dialects::{Dialect, Translated};
use super::super::gemini_interactions_message_processor::GeminiInteractionsMessageProcessor;
use super::super::partials::Partial;
use super::super::prompt::{ToolChoice, rails_json};
use super::super::thinking_config::ThinkingConfig;
use super::gemini::Gemini;
use super::{CustomParams, OutputOptions, Params, Provider, delete, present};
use crate::plugins::ai::audit_log::{AuditLog, provider};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;
use crate::{AppError, Unsupported};

/// `LlmModel::GEMINI_THINKING_LEVELS`
const GEMINI_THINKING_LEVELS: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];
/// `UNSUPPORTED_MODEL_PARAMS`: Gemini's sampling and budget params and its
/// nested thinking config keys.
const UNSUPPORTED_MODEL_PARAMS: [&str; 9] = [
    "temperature",
    "top_p",
    "topP",
    "top_k",
    "topK",
    "thinking_budget",
    "thinkingBudget",
    "thinkingConfig",
    "thinking_config",
];

pub struct GeminiInteractions<'a> {
    /// The Gemini endpoint this one is built on, for its model checks.
    gemini: Gemini<'a>,
    model: &'a LlmModel,
    custom: &'a CustomParams,
    api_key: Option<String>,
    tokenizer: Tokenizer,
    thinking: Option<ThinkingConfig>,
    processor: GeminiInteractionsMessageProcessor,
    /// `StreamingDecoder`'s buffer.
    buffer: String,
    failure: Option<String>,
    output: OutputOptions,
    include_thought_summaries: bool,
}

/// `THINKING_LEVEL_BY_EFFORT` and the maps merged from it, by name.
fn level(map: &str, effort: &str) -> Option<&'static str> {
    let base = match effort {
        "minimal" => "minimal",
        "low" => "low",
        "medium" => "medium",
        "high" | "xhigh" | "max" => "high",
        _ => return None,
    };
    Some(match (map, effort) {
        // MINIMAL_HIGH_THINKING_LEVEL_BY_EFFORT
        ("minimal_high", "low") => "minimal",
        ("minimal_high", "medium") => "high",
        // LOW_HIGH_THINKING_LEVEL_BY_EFFORT
        ("low_high", "minimal") => "low",
        ("low_high", "medium") => "high",
        // THINKING_LEVEL_WITHOUT_MINIMAL_BY_EFFORT
        ("without_minimal", "minimal") => "low",
        _ => base,
    })
}

impl<'a> GeminiInteractions<'a> {
    pub fn new(
        model: &'a LlmModel,
        custom: &'a CustomParams,
        api_key: Option<String>,
        tokenizer: Tokenizer,
    ) -> Self {
        GeminiInteractions {
            gemini: Gemini::new(model, custom, None, tokenizer),
            model,
            custom,
            api_key,
            tokenizer,
            thinking: None,
            processor: GeminiInteractionsMessageProcessor::default(),
            buffer: String::new(),
            failure: None,
            output: OutputOptions::default(),
            include_thought_summaries: false,
        }
    }

    fn id(&self) -> String {
        self.gemini.model_id()
    }

    fn gemini_2_5(&self) -> bool {
        self.id().contains("gemini-2.5")
    }

    fn gemini_3_8_flash(&self) -> bool {
        self.id().contains("gemini-3.8-flash")
    }

    /// `supports_interactions_minimal_thinking?`
    fn supports_minimal(&self) -> bool {
        static FLASH: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"gemini-3(?:\.\d+)?-flash(?:\s|\z|-)").expect("flash")
        });
        if self.gemini_3_8_flash() {
            return false;
        }
        let id = self.id();
        FLASH.is_match(&id) || id.contains("gemini-3.1-flash-lite")
    }

    /// `thinking_level_for_interactions(effort)`
    fn thinking_level(&self, effort: &str) -> Option<&'static str> {
        if self.gemini.gemini_4() {
            return self.gemini.thinking_level_for_effort(effort);
        }
        level("base", effort)?;
        let id = self.id();
        let gemini_3_pro_preview = id.contains("gemini-3-pro") && !id.contains("gemini-3.1-pro");
        if id.contains("gemini-3.1-flash-lite-image") {
            level("minimal_high", effort)
        } else if id.contains("image") || gemini_3_pro_preview {
            level("low_high", effort)
        } else if self.gemini_2_5() || (self.gemini.gemini_3() && !self.supports_minimal()) {
            level("without_minimal", effort)
        } else {
            level("base", effort)
        }
    }

    /// `resolve_thinking_config(model_params)`: the call's effort, else the
    /// model's thinking_level.
    fn resolve_thinking_config(&self, params: &Params) -> ThinkingConfig {
        let effort =
            ThinkingConfig::normalize_effort(params.get("thinking_effort").and_then(Value::as_str))
                .or_else(|| {
                    self.custom
                        .str("thinking_level")
                        .filter(|l| GEMINI_THINKING_LEVELS.contains(l))
                        .map(str::to_string)
                });
        let Some(effort) = effort.filter(|e| !crate::ruby::is_blank(e)) else {
            return ThinkingConfig::disabled();
        };
        if effort == "none" {
            return ThinkingConfig::explicit_none();
        }
        let Some(level) = self.thinking_level(&effort) else {
            return ThinkingConfig::unsupported(Some(effort));
        };
        ThinkingConfig {
            canonical_effort: Some(effort),
            provider_effort: Some(level.to_string()),
            enabled: true,
            strip_temperature: true,
            ..ThinkingConfig::default()
        }
    }

    /// Gemini's `apply_thinking_config_to_model_params`: Base's
    /// reservation (none of these configs reserve), and Gemini 4's.
    fn apply_thinking_config(&self, mut params: Params) -> Params {
        if let Some(reserved) = self
            .thinking
            .as_ref()
            .and_then(|t| t.reserved_output_tokens)
        {
            params.insert("reserved_output_tokens".into(), json!(reserved));
        }
        if self.gemini.gemini_4() {
            let reserved = self
                .enforce_max_output_tokens(params.get("max_tokens"))
                .unwrap_or(json!(65_536));
            params.insert("reserved_output_tokens".into(), reserved);
        }
        params
    }

    /// `thinking_configured?`
    fn thinking_configured(&self) -> bool {
        self.thinking
            .as_ref()
            .is_some_and(|t| !t.unsupported && (t.enabled || t.explicit_none))
    }

    /// `raise_interaction_error!(payload)`: its error's message, else the
    /// status.
    fn interaction_error(payload: &Value) -> String {
        let error = match &payload["error"] {
            Value::Null => &payload["interaction"]["error"],
            e => e,
        };
        match &error["message"] {
            Value::Null => format!(
                "Gemini interaction {}",
                payload["status"].as_str().unwrap_or("failed")
            ),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    }

    /// `process_stream_event(event)`: a failed or cancelled interaction
    /// fails the call; anything else goes to the processor.
    fn process_stream_event(
        &mut self,
        event: &Value,
    ) -> Result<Result<Vec<Partial>, String>, AppError> {
        let failed = |status: &Value| matches!(status.as_str(), Some("failed" | "cancelled"));
        match event["event_type"].as_str() {
            Some("error") => return Ok(Err(Self::interaction_error(event))),
            Some("interaction.status_update") if failed(&event["status"]) => {
                return Ok(Err(Self::interaction_error(event)));
            }
            Some("interaction.completed") if failed(&event["interaction"]["status"]) => {
                return Ok(Err(Self::interaction_error(&event["interaction"])));
            }
            _ => {}
        }
        Ok(Ok(self.processor.process_streamed_message(event)))
    }
}

/// `StreamingDecoder#parse_records`: each record's `data:` lines joined,
/// parsed (records that do not parse, or are `[DONE]`, skipped).
fn parse_records(records: &[&str]) -> Vec<Value> {
    records
        .iter()
        .filter_map(|record| {
            let data = record
                .split_inclusive('\n')
                .filter_map(|line| line.strip_prefix("data:").map(|d| d.trim().to_string()))
                .collect::<Vec<_>>()
                .join("\n");
            if crate::ruby::is_blank(&data) || data == "[DONE]" {
                return None;
            }
            serde_json::from_str(&data).ok()
        })
        .collect()
}

impl Provider for GeminiInteractions<'_> {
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
        self.include_thought_summaries = self.output.thinking
            && super::super::open_ai_message_processor::truthy(
                params.get("include_thought_summaries"),
            );
        self.apply_thinking_config(params)
    }

    fn configure(&mut self, output: OutputOptions) {
        self.output = output;
    }

    /// `normalize_model_params`: the output ceiling as max_output_tokens,
    /// the sampling params thinking or the model refuses dropped, and
    /// everything Gemini 4 and 3.5 Flash Lite refuse.
    fn normalize_model_params(&self, mut params: Params) -> Params {
        let truthy =
            |p: &Params, k: &str| super::super::open_ai_message_processor::truthy(p.get(k));
        if self.output.thinking {
            delete(&mut params, "include_thought_summaries");
        }
        if truthy(&params, "max_tokens")
            && let Some(v) = delete(&mut params, "max_tokens")
        {
            params.insert("max_output_tokens".into(), v);
        }
        if self.thinking_configured() || self.custom.truthy("disable_temperature") {
            delete(&mut params, "temperature");
        }
        if self.custom.truthy("disable_top_p") {
            delete(&mut params, "top_p");
        }
        if self.gemini.requires_thinking_level() || self.id().contains("gemini-3.5-flash-lite") {
            for key in UNSUPPORTED_MODEL_PARAMS {
                delete(&mut params, key);
            }
        }
        params
    }

    /// `extract_prompt_for_tokenizer`: the translated prompt as JSON, any
    /// inline data blanked.
    fn prompt_size(&self, prompt: &Translated) -> usize {
        let Translated::Interactions {
            input,
            system_instruction,
        } = prompt
        else {
            return 0;
        };
        let mut value = json!({ "input": input, "system_instruction": system_instruction });
        blank_data(&mut value);
        self.tokenizer.size(&rails_json(&value))
    }

    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        dialect: &Dialect<'_>,
        streaming: bool,
    ) -> Result<Value, AppError> {
        let Translated::Interactions {
            input,
            system_instruction,
        } = prompt
        else {
            return Err(
                Unsupported("a prompt in another dialect's shape for Gemini Interactions").into(),
            );
        };
        let mut payload = Params::new();
        payload.insert("store".into(), json!(false));
        payload.insert("model".into(), json!(self.model.name));
        payload.insert("input".into(), json!(input));
        if let Some(system) = system_instruction
            .as_deref()
            .filter(|s| !crate::ruby::is_blank(s))
        {
            payload.insert("system_instruction".into(), json!(system));
        }
        if streaming {
            payload.insert("stream".into(), json!(true));
        }
        let tools = dialect
            .tools()
            .filter(|t| dialect.native_tool_support() && present(t));
        if let Some(tools) = &tools {
            payload.insert("tools".into(), tools.clone());
        }
        let mut generation = params.clone();
        let response_format = delete(&mut generation, "response_format");
        // `apply_thinking_config!`
        if let Some(t) = self.thinking.as_ref().filter(|t| !t.unsupported) {
            if t.explicit_none {
                // Gemini 2.5 has no level that turns thinking off: left out,
                // the model's default stays (off for Flash Lite).
                if !self.gemini_2_5()
                    && let Some(level) = self.thinking_level("minimal")
                {
                    generation.insert("thinking_level".into(), json!(level));
                }
            } else if let Some(level) = t
                .provider_effort
                .as_deref()
                .filter(|l| !crate::ruby::is_blank(l))
            {
                generation.insert("thinking_level".into(), json!(level));
            }
        }
        if self.include_thought_summaries {
            generation.insert("thinking_summaries".into(), json!("auto"));
        }
        let count = |function: bool| {
            tools
                .iter()
                .filter_map(Value::as_array)
                .flatten()
                .filter(|t| (t["type"] == "function") == function)
                .count()
        };
        if count(true) > 0 {
            let choice = match &dialect.prompt.tool_choice {
                Some(ToolChoice::None) => json!("none"),
                // Google refuses "auto" with its own tools beside ours.
                None if count(false) > 0 => json!("validated"),
                None => json!("auto"),
                Some(ToolChoice::Tool(name)) => {
                    json!({ "allowed_tools": { "mode": "any", "tools": [name] } })
                }
            };
            generation.insert("tool_choice".into(), choice);
        }
        if !generation.is_empty() {
            payload.insert("generation_config".into(), Value::Object(generation));
        }
        if let Some(format) = response_format.filter(present) {
            let schema = &format["json_schema"]["schema"];
            let format = if present(schema) {
                json!({ "type": "text", "mime_type": "application/json", "schema": schema })
            } else {
                format
            };
            payload.insert("response_format".into(), format);
        }
        if let Some(tier) = self.gemini.service_tier() {
            payload.insert("service_tier".into(), json!(tier));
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
                "x-goog-api-key".into(),
                self.api_key.clone().unwrap_or_default(),
            ),
        ]
    }

    fn reset_attempt(&mut self, _streaming: bool) {
        self.processor = GeminiInteractionsMessageProcessor::new(self.output);
        self.buffer.clear();
        self.failure = None;
    }

    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        let payload: Value = serde_json::from_str(raw)?;
        if matches!(payload["status"].as_str(), Some("failed" | "cancelled")) {
            self.failure = Some(Self::interaction_error(&payload));
            return Ok(Vec::new());
        }
        Ok(self.processor.process_message(&payload))
    }

    /// `decode_chunk`: SSE records split on blank lines; a failure after
    /// output in the same chunk waits for the next (`@pending_stream_error`),
    /// which Base's loop reads after this chunk's partials.
    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError> {
        static RECORD_BREAK: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\r?\n\r?\n").expect("record break"));
        self.buffer.push_str(chunk);
        let buffer = std::mem::take(&mut self.buffer);
        let mut records: Vec<&str> = RECORD_BREAK.split(&buffer).collect();
        self.buffer = records.pop().unwrap_or_default().to_string();
        let mut result = Vec::new();
        for event in parse_records(&records) {
            match self.process_stream_event(&event)? {
                Ok(partials) => result.extend(partials),
                Err(message) => {
                    self.failure = Some(message);
                    break;
                }
            }
        }
        Ok(result)
    }

    /// `decode_chunk_finish`: the buffer's last record, then the open step
    /// and the steps kept for replay.
    fn decode_chunk_finish(&mut self) -> Vec<Partial> {
        let record = std::mem::take(&mut self.buffer);
        let mut result = Vec::new();
        for event in parse_records(&[record.as_str()]) {
            match self.process_stream_event(&event) {
                Ok(Ok(partials)) => result.extend(partials),
                Ok(Err(message)) => {
                    tracing::warn!("Gemini interaction failed at the end of its stream: {message}");
                    return result;
                }
                Err(e) => {
                    tracing::error!("Gemini interaction: {e}");
                    return result;
                }
            }
        }
        result.extend(self.processor.finish());
        result
    }

    fn take_failure(&mut self) -> Option<String> {
        self.failure.take()
    }

    fn retry_delay_from_body(&self, body: &str) -> Option<f64> {
        self.gemini.retry_delay_from_body(body)
    }

    fn final_log_update(&self, log: &mut AuditLog) {
        if let Some(t) = self.processor.prompt_tokens {
            log.request_tokens = Some(t);
        }
        if let Some(t) = self.processor.completion_tokens {
            log.response_tokens = Some(t);
        }
        if let Some(t) = self.processor.cache_read_tokens {
            log.cache_read_tokens = Some(t);
        }
    }

    fn reasoning_tokens(&self) -> Option<i64> {
        self.processor.reasoning_tokens
    }

    fn thinking_config(&self) -> Option<&ThinkingConfig> {
        self.thinking.as_ref()
    }
}

/// `remove_inline_data!`: every `data` value blanked.
fn blank_data(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(blank_data),
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if k == "data" {
                    *v = json!("");
                } else {
                    blank_data(v);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(name: &str) -> LlmModel {
        LlmModel {
            provider: "gemini_interactions".into(),
            name: name.into(),
            url: Some("https://generativelanguage.googleapis.com/v1beta/interactions".into()),
            ..LlmModel::new()
        }
    }

    #[test]
    fn levels_follow_the_model_family() {
        let custom = CustomParams::default();
        let m = model("gemini-3-flash-preview");
        let e = GeminiInteractions::new(&m, &custom, None, Tokenizer::OpenAi);
        assert_eq!(e.thinking_level("minimal"), Some("minimal"));
        let m = model("gemini-2.5-flash");
        let e = GeminiInteractions::new(&m, &custom, None, Tokenizer::OpenAi);
        assert_eq!(e.thinking_level("minimal"), Some("low"));
        assert_eq!(e.thinking_level("max"), Some("high"));
        let m = model("gemini-3-pro-image-preview");
        let e = GeminiInteractions::new(&m, &custom, None, Tokenizer::OpenAi);
        assert_eq!(e.thinking_level("medium"), Some("high"));
        assert_eq!(e.thinking_level("bogus"), None);
    }

    #[test]
    fn records_split_on_blank_lines() {
        let records = [
            "event: step.delta\ndata: {\"a\":1}",
            "data: [DONE]",
            "data: nope",
        ];
        assert_eq!(parse_records(&records), vec![json!({"a": 1})]);
    }
}
