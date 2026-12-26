//! `DiscourseAi::Completions::Endpoints::AwsBedrock` (endpoints/
//! aws_bedrock.rb): Bedrock's InvokeModel API for Claude models (the
//! Anthropic endpoint's payload with Bedrock's version) and Amazon Nova
//! models (the Nova dialect's payload, NovaMessageProcessor), the URL built
//! from the region and the model (or its inference profile), the request
//! signed with AWS Signature Version 4 (aws-sigv4's Signer, crate::
//! plugins::ai::aws) and the streamed answer read from AWS event stream
//! frames.
//!
//! The signing credentials are the access key id param with the model's
//! key as the secret, or, with a `role_arn`, the role's temporary ones
//! from STS (LlmModel#aws_bedrock_credentials), which Llm assumes before
//! the request. Bedrock models of other families have no dialect here and
//! raise, as in Rails.

use serde_json::{Value, json};

use super::super::dialects::{Dialect, DialectKind, Translated};
use super::super::nova_message_processor::NovaMessageProcessor;
use super::super::open_ai_message_processor::{rb_to_i, truthy};
use super::super::partials::Partial;
use super::super::thinking_config::ThinkingConfig;
use super::anthropic::Anthropic;
use super::{CustomParams, OutputOptions, Params, Provider, delete};
use crate::AppError;
use crate::plugins::ai::audit_log::AuditLog;
use crate::plugins::ai::aws::{Credentials, form_encode};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;

pub struct AwsBedrock<'a> {
    inner: Anthropic<'a>,
    /// The Nova dialect's endpoint state, when the model is one.
    nova: Option<Nova>,
    credentials: Credentials,
    streaming: bool,
    /// The JSON events of a streamed answer, one a line (`@raw_response`).
    raw_response: Option<String>,
    frames: Vec<u8>,
    invalid_url: String,
}

/// What the endpoint keeps for a Nova model.
struct Nova {
    processor: NovaMessageProcessor,
    thinking: Option<ThinkingConfig>,
}

impl<'a> AwsBedrock<'a> {
    /// The endpoint for a Claude or Nova model (`dialect`), signing with
    /// `credentials`; `invalid_url` is discourse_ai.llm_models.
    /// bedrock_invalid_url, translated.
    pub fn new(
        model: &'a LlmModel,
        custom: &'a CustomParams,
        credentials: Credentials,
        tokenizer: Tokenizer,
        invalid_url: String,
        dialect: DialectKind,
    ) -> Self {
        AwsBedrock {
            inner: Anthropic::new(model, custom, None, tokenizer).bedrock(),
            nova: (dialect == DialectKind::Nova).then(|| Nova {
                processor: NovaMessageProcessor::default(),
                thinking: None,
            }),
            credentials,
            streaming: false,
            raw_response: None,
            frames: Vec::new(),
            invalid_url,
        }
    }

    /// The static credentials: the access key id param, the model's key as
    /// the secret.
    pub fn static_credentials(custom: &CustomParams, api_key: Option<String>) -> Credentials {
        Credentials {
            access_key_id: custom.to_s("access_key_id").unwrap_or_default(),
            secret_access_key: api_key.unwrap_or_default(),
            session_token: None,
        }
    }

    fn region(&self) -> Option<String> {
        self.inner
            .custom()
            .to_s("region")
            .filter(|r| !crate::ruby::is_blank(r))
    }

    /// `model_uri`'s model: the inference profile's ARN, form-encoded, or
    /// the Bedrock model id.
    fn model_id(&self) -> String {
        match self
            .inner
            .custom()
            .to_s("inference_profile_arn")
            .filter(|a| !crate::ruby::is_blank(a))
        {
            Some(arn) => form_encode(&arn),
            None => self.inner.bedrock_model_id(),
        }
    }

    /// Nova's `prepare_payload`: `prompt.to_payload(default_options.merge(
    /// model_params))`, the sampling params, stop sequences and output
    /// ceiling as its inferenceConfig.
    fn nova_payload(
        &self,
        prompt: &Translated,
        params: &Params,
        dialect: &Dialect<'_>,
    ) -> Result<Value, AppError> {
        let Translated::Bedrock {
            system,
            messages,
            tool_config,
        } = prompt
        else {
            return Err(std::io::Error::other("Unsupported dialect").into());
        };
        let mut inference = Params::new();
        for key in ["temperature", "top_p", "top_k"] {
            if let Some(v) = params.get(key) {
                inference.insert(key.into(), v.clone());
            }
        }
        // `default_options`: XML tools stop at the calls, unless told.
        let xml_stop = (!dialect.native_tool_support() && dialect.prompt.has_tools())
            .then(|| json!(["</function_calls>"]));
        if let Some(stop) = params
            .get("stop_sequences")
            .or(xml_stop.as_ref())
            .filter(|v| truthy(Some(v)) && v.as_array().is_none_or(|a| !a.is_empty()))
        {
            inference.insert("stopSequences".into(), stop.clone());
        }
        if let Some(max) = params.get("max_tokens").filter(|v| truthy(Some(v))) {
            inference.insert("max_new_tokens".into(), max.clone());
        }
        let mut payload = Params::new();
        payload.insert("system".into(), json!(system));
        payload.insert("messages".into(), json!(messages));
        if !inference.is_empty() {
            payload.insert("inferenceConfig".into(), Value::Object(inference));
        }
        if let Some(config) = tool_config {
            payload.insert("toolConfig".into(), config.clone());
        }
        if params
            .get("response_format")
            .and_then(Value::as_object)
            .is_some_and(|f| !f.is_empty())
        {
            payload.insert("response_format".into(), json!({ "type": "json_object" }));
        }
        Ok(Value::Object(payload))
    }
}

/// One AWS event stream message (`Aws::EventStream::Decoder`).
pub struct Frame {
    pub headers: Vec<(String, String)>,
    pub payload: Vec<u8>,
}

impl Frame {
    /// A string header's value.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// The messages complete in `buf`, taken from it; a frame whose CRCs do
/// not match ends the stream's decoding (logged, as Rails logs the
/// checksum errors).
pub fn take_frames(buf: &mut Vec<u8>) -> Result<Vec<Frame>, String> {
    let mut out = Vec::new();
    loop {
        if buf.len() < 12 {
            return Ok(out);
        }
        let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
        let total = be(&buf[0..4]);
        let headers_len = be(&buf[4..8]);
        if total < 16 || headers_len + 16 > total {
            return Err("Aws::EventStream::Errors::PreludeLengthError".into());
        }
        if crc32fast::hash(&buf[0..8]) as usize != be(&buf[8..12]) {
            return Err("Aws::EventStream::Errors::PreludeChecksumError".into());
        }
        if buf.len() < total {
            return Ok(out);
        }
        let frame: Vec<u8> = buf.drain(..total).collect();
        if crc32fast::hash(&frame[..total - 4]) as usize != be(&frame[total - 4..]) {
            return Err("Aws::EventStream::Errors::MessageChecksumError".into());
        }
        let headers = &frame[12..12 + headers_len];
        let payload = frame[12 + headers_len..total - 4].to_vec();
        out.push(Frame {
            headers: string_headers(headers),
            payload,
        });
    }
}

/// The frame's string headers.
fn string_headers(mut h: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    while !h.is_empty() {
        let Some(&name_len) = h.first() else {
            break;
        };
        let name_len = name_len as usize;
        let (Some(name), Some(&kind)) = (h.get(1..1 + name_len), h.get(1 + name_len)) else {
            break;
        };
        let name = String::from_utf8_lossy(name).into_owned();
        h = &h[2 + name_len..];
        let len = match kind {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 | 8 => 8,
            9 => 16,
            6 | 7 => {
                let (Some(&a), Some(&b)) = (h.first(), h.get(1)) else {
                    break;
                };
                let l = u16::from_be_bytes([a, b]) as usize;
                if kind == 7
                    && let Some(v) = h.get(2..2 + l)
                {
                    out.push((name, String::from_utf8_lossy(v).into_owned()));
                }
                2 + l
            }
            _ => break,
        };
        match h.get(len..) {
            Some(rest) => h = rest,
            None => break,
        }
    }
    out
}

impl Provider for AwsBedrock<'_> {
    fn provider_id(&self) -> i32 {
        self.inner.provider_id()
    }

    fn model(&self) -> &LlmModel {
        self.inner.model()
    }

    fn custom(&self) -> &CustomParams {
        self.inner.custom()
    }

    fn tokenizer(&self) -> Tokenizer {
        self.inner.tokenizer()
    }

    /// Nova's thinking: AnthropicShared's for a model that is not Claude's
    /// (`supports_anthropic_thinking?` false), so none, or unsupported
    /// when the call asks for an effort.
    fn prepare_model_params(&mut self, params: &Params) -> Params {
        if let Some(nova) = self.nova.as_mut() {
            nova.thinking = Some(nova_thinking(params));
            return params.clone();
        }
        self.inner.prepare_model_params(params)
    }

    fn enforce_max_output_tokens(&self, value: Option<&Value>) -> Option<Value> {
        if self.nova.is_some() {
            // Base's: the model's ceiling, when it has one.
            let limit = i64::from(self.model().max_output_tokens.unwrap_or(0));
            if limit > 0 {
                let asked = rb_to_i(value);
                if asked > limit || asked <= 0 {
                    return Some(json!(limit));
                }
            }
            return value.filter(|v| !v.is_null()).cloned();
        }
        self.inner.enforce_max_output_tokens(value)
    }

    fn apply_thinking(&mut self, params: Params) -> Params {
        if let Some(nova) = self.nova.as_mut() {
            if nova.thinking.is_none() {
                nova.thinking = Some(nova_thinking(&params));
            }
            return params;
        }
        self.inner.apply_thinking(params)
    }

    /// AnthropicShared's: with no thinking (a Bedrock model is never one
    /// of Anthropic's own that drop the sampling params), the sampling
    /// params the model refuses dropped.
    fn normalize_model_params(&self, mut params: Params) -> Params {
        if self.nova.is_some() {
            if self.custom().truthy("disable_top_p") {
                delete(&mut params, "top_p");
            }
            if self.custom().truthy("disable_temperature") {
                delete(&mut params, "temperature");
            }
            return params;
        }
        self.inner.normalize_model_params(params)
    }

    fn disable_streaming(&self) -> bool {
        self.inner.disable_streaming()
    }

    /// AnthropicShared's: the system prompt and the messages as Ruby
    /// prints them (NovaPrompt's system prompt is its blocks' `to_s`).
    fn prompt_size(&self, prompt: &Translated) -> usize {
        if let Translated::Bedrock {
            system, messages, ..
        } = prompt
        {
            let system = system
                .as_ref()
                .map(|s| crate::plugins::ai::ruby_inspect_symbol_list(s))
                .unwrap_or_default();
            let text = format!(
                "{system} {}",
                crate::plugins::ai::ruby_inspect_symbol_list(messages)
            );
            return self.tokenizer().size(&text);
        }
        self.inner.prompt_size(prompt)
    }

    fn configure(&mut self, output: OutputOptions) {
        self.inner.configure(output);
    }

    /// AnthropicShared's, for Nova too.
    fn xml_tags_to_strip(&self, has_tools: bool) -> &'static [&'static str] {
        self.inner.xml_tags_to_strip(has_tools)
    }

    fn forced_json_through_prefill(&self) -> bool {
        self.nova.is_none() && self.inner.forced_json_through_prefill()
    }

    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        dialect: &Dialect<'_>,
        streaming: bool,
    ) -> Result<Value, AppError> {
        self.streaming = streaming;
        if self.nova.is_some() {
            return self.nova_payload(prompt, params, dialect);
        }
        if !matches!(prompt, Translated::Claude(_)) {
            // `raise "Unsupported dialect"`: a Bedrock model neither Claude
            // nor Nova.
            return Err(std::io::Error::other("Unsupported dialect").into());
        }
        self.inner
            .prepare_payload(prompt, params, dialect, streaming)
    }

    fn url_failure(&self) -> Option<String> {
        (self.region().is_none() || crate::ruby::is_blank(&self.model_id()))
            .then(|| self.invalid_url.clone())
    }

    fn url(&self) -> Result<String, AppError> {
        let region = self.region().unwrap_or_default();
        let url = format!(
            "https://bedrock-runtime.{region}.amazonaws.com/model/{}/invoke",
            self.model_id()
        );
        Ok(if self.streaming {
            format!("{url}-with-response-stream")
        } else {
            url
        })
    }

    /// None unsigned: see `signed_headers`.
    fn headers(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    fn signed_headers(&self, url: &str, body: &str) -> Vec<(String, String)> {
        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("Accept".to_string(), "*/*".to_string()),
        ];
        let region = self.region().unwrap_or_default();
        headers.extend(
            crate::plugins::ai::aws::sign(
                url,
                body,
                &[],
                &self.credentials,
                &region,
                "bedrock",
                true,
                chrono::Utc::now(),
            )
            .into_iter()
            .filter(|(k, _)| k != "host"),
        );
        headers
    }

    fn reset_attempt(&mut self, streaming: bool) {
        self.inner.reset_attempt(streaming);
        if let Some(nova) = self.nova.as_mut() {
            nova.processor = NovaMessageProcessor::default();
        }
        self.raw_response = None;
        self.frames.clear();
    }

    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        if let Some(nova) = self.nova.as_mut() {
            let json: Value = serde_json::from_str(raw)?;
            return Ok(nova.processor.process_message(&json));
        }
        self.inner.decode(raw)
    }

    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError> {
        self.decode_chunk_bytes(chunk.as_bytes())
    }

    fn binary_stream(&self) -> bool {
        true
    }

    /// `bedrock_decode`: each event's `bytes`, base64, is one of the
    /// model family's stream events.
    fn decode_chunk_bytes(&mut self, chunk: &[u8]) -> Result<Vec<Partial>, AppError> {
        use base64::Engine as _;
        self.frames.extend_from_slice(chunk);
        let frames = match take_frames(&mut self.frames) {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("DiscourseAi::Completions::Endpoints::AwsBedrock: {e}");
                self.frames.clear();
                return Ok(Vec::new());
            }
        };
        let mut out = Vec::new();
        for frame in frames {
            let Ok(parsed) = serde_json::from_slice::<Value>(&frame.payload) else {
                tracing::error!(
                    "DiscourseAi::Completions::Endpoints::AwsBedrock: an event that is not JSON"
                );
                return Ok(out);
            };
            if let Some(exception) = frame.header(":exception-type") {
                tracing::error!(
                    "DiscourseAi::Completions::Endpoints::AwsBedrock: {exception}: {parsed}"
                );
            }
            let Some(bytes) = parsed["bytes"].as_str() else {
                continue;
            };
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(bytes)
                .unwrap_or_default();
            let text = String::from_utf8_lossy(&decoded).into_owned();
            let raw = self.raw_response.get_or_insert_with(String::new);
            raw.push_str(&text);
            raw.push('\n');
            let json: Value = serde_json::from_str(&text)?;
            let partial = match self.nova.as_mut() {
                Some(nova) => nova.processor.process_streamed_message(&json),
                None => self.inner.process_streamed_json(&json)?,
            };
            if let Some(p) = partial {
                out.push(p);
            }
        }
        Ok(out)
    }

    fn decode_chunk_finish(&mut self) -> Vec<Partial> {
        if self.nova.is_some() {
            return Vec::new();
        }
        self.inner.decode_chunk_finish()
    }

    fn final_log_update(&self, log: &mut AuditLog) {
        if let Some(raw) = &self.raw_response {
            log.raw_response_payload = Some(raw.clone());
        }
        if let Some(nova) = &self.nova {
            let set = |v: &Option<Value>| {
                v.as_ref()
                    .filter(|v| truthy(Some(v)))
                    .map(|v| rb_to_i(Some(v)))
            };
            if let Some(t) = set(&nova.processor.input_tokens) {
                log.request_tokens = Some(t);
            }
            if let Some(t) = set(&nova.processor.output_tokens) {
                log.response_tokens = Some(t);
            }
            return;
        }
        self.inner.final_log_update(log);
    }

    fn stop_reason(&self) -> Option<String> {
        if self.nova.is_some() {
            return None;
        }
        self.inner.stop_reason()
    }

    fn output_limit_reached(&self) -> bool {
        self.nova.is_none() && self.inner.output_limit_reached()
    }

    fn reasoning_tokens(&self) -> Option<i64> {
        if self.nova.is_some() {
            return None;
        }
        self.inner.reasoning_tokens()
    }

    fn thinking_config(&self) -> Option<&ThinkingConfig> {
        match &self.nova {
            Some(nova) => nova.thinking.as_ref(),
            None => self.inner.thinking_config(),
        }
    }
}

/// AnthropicShared's `resolve_thinking_config` for a model that does not
/// think Anthropic's way: disabled, or unsupported for an effort asked.
fn nova_thinking(params: &Params) -> ThinkingConfig {
    match ThinkingConfig::normalize_effort(params.get("thinking_effort").and_then(Value::as_str)) {
        Some(effort) => ThinkingConfig::unsupported(Some(effort)),
        None => ThinkingConfig::disabled(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(payload: &[u8], headers: &[u8]) -> Vec<u8> {
        let total = (16 + headers.len() + payload.len()) as u32;
        let mut f = Vec::new();
        f.extend_from_slice(&total.to_be_bytes());
        f.extend_from_slice(&(headers.len() as u32).to_be_bytes());
        let crc = crc32fast::hash(&f);
        f.extend_from_slice(&crc.to_be_bytes());
        f.extend_from_slice(headers);
        f.extend_from_slice(payload);
        let crc = crc32fast::hash(&f);
        f.extend_from_slice(&crc.to_be_bytes());
        f
    }

    #[test]
    fn frames_split_across_chunks() {
        let mut header = vec![11u8];
        header.extend_from_slice(b":event-type");
        header.push(7);
        header.extend_from_slice(&5u16.to_be_bytes());
        header.extend_from_slice(b"chunk");
        let a = frame(b"{\"bytes\":\"e30=\"}", &header);
        let mut buf = a[..10].to_vec();
        assert!(take_frames(&mut buf).unwrap().is_empty());
        buf.extend_from_slice(&a[10..]);
        let got = take_frames(&mut buf).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].payload, b"{\"bytes\":\"e30=\"}");
        assert_eq!(got[0].header(":event-type"), Some("chunk"));
        assert!(buf.is_empty());
    }
}
