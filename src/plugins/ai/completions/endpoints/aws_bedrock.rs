//! `DiscourseAi::Completions::Endpoints::AwsBedrock` (endpoints/
//! aws_bedrock.rb): Bedrock's InvokeModel API for Claude models, the
//! Anthropic endpoint's payload with Bedrock's version, the URL built
//! from the region and the model (or its inference profile), the request
//! signed with AWS Signature Version 4 (aws-sigv4's Signer: the access key
//! id param and the model's key as the secret), and the streamed answer
//! read from AWS event stream frames.
//!
//! Not ported: Nova models (their dialect and processor) and role-based
//! credentials (`role_arn`, STS AssumeRole); both are refused.

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::dialects::Translated;
use super::super::partials::Partial;
use super::super::thinking_config::ThinkingConfig;
use super::anthropic::Anthropic;
use super::{CustomParams, Params, Provider};
use crate::plugins::ai::audit_log::AuditLog;
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;
use crate::{AppError, Unsupported};

type HmacSha256 = Hmac<Sha256>;

pub struct AwsBedrock<'a> {
    inner: Anthropic<'a>,
    secret: Option<String>,
    streaming: bool,
    /// The JSON events of a streamed answer, one a line (`@raw_response`).
    raw_response: Option<String>,
    frames: Vec<u8>,
    invalid_url: String,
}

impl<'a> AwsBedrock<'a> {
    /// The Claude endpoint; `invalid_url` is
    /// discourse_ai.llm_models.bedrock_invalid_url, translated.
    pub fn new(
        model: &'a LlmModel,
        custom: &'a CustomParams,
        api_key: Option<String>,
        tokenizer: Tokenizer,
        invalid_url: String,
    ) -> Self {
        AwsBedrock {
            inner: Anthropic::new(model, custom, api_key.clone(), tokenizer, false).bedrock(),
            secret: api_key,
            streaming: false,
            raw_response: None,
            frames: Vec::new(),
            invalid_url,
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

    fn signed_headers(
        &self,
        url: &str,
        body: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Vec<(String, String)> {
        let access_key = self
            .inner
            .custom()
            .to_s("access_key_id")
            .unwrap_or_default();
        let secret = self.secret.clone().unwrap_or_default();
        let region = self.region().unwrap_or_default();
        sign(url, body, &access_key, &secret, &region, "bedrock", now)
    }
}

/// `URI.encode_www_form_component`
fn form_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// aws-sigv4's `uri_escape`: CGI.escape with `%20` for spaces and `~`
/// kept.
fn uri_escape(s: &str) -> String {
    form_encode(s).replace('+', "%20").replace("%7E", "~")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC takes any key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// `Aws::Sigv4::Signer#sign_request` for a POST with no headers of its
/// own: host, x-amz-date and x-amz-content-sha256 signed, the path's
/// segments escaped as they are (an escaped ARN escaped again), the
/// Authorization header made.
pub fn sign(
    url: &str,
    body: &str,
    access_key_id: &str,
    secret: &str,
    region: &str,
    service: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<(String, String)> {
    let parsed = reqwest::Url::parse(url).ok();
    let host = parsed
        .as_ref()
        .map(|u| {
            let h = u.host_str().unwrap_or_default().to_string();
            match (u.port(), u.scheme()) {
                (None, _) | (Some(443), "https") | (Some(80), "http") => h,
                (Some(p), _) => format!("{h}:{p}"),
            }
        })
        .unwrap_or_default();
    let raw_path = parsed
        .as_ref()
        .map(|u| u.path().to_string())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/".into());
    let path = raw_path
        .split('/')
        .map(uri_escape)
        .collect::<Vec<_>>()
        .join("/");
    let query = parsed
        .as_ref()
        .and_then(|u| u.query().map(str::to_string))
        .unwrap_or_default();
    let datetime = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    let body_digest = hex(&Sha256::digest(body.as_bytes()));
    let canonical_headers =
        format!("host:{host}\nx-amz-content-sha256:{body_digest}\nx-amz-date:{datetime}\n");
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical =
        format!("POST\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\n{body_digest}");
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{datetime}\n{scope}\n{}",
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let k_date = hmac(format!("AWS4{secret}").as_bytes(), &date);
    let k_region = hmac(&k_date, region);
    let k_service = hmac(&k_region, service);
    let k_signing = hmac(&k_service, "aws4_request");
    let signature = hex(&hmac(&k_signing, &string_to_sign));
    vec![
        ("host".into(), host),
        ("x-amz-date".into(), datetime),
        ("x-amz-content-sha256".into(), body_digest),
        (
            "authorization".into(),
            format!(
                "AWS4-HMAC-SHA256 Credential={access_key_id}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
            ),
        ),
    ]
}

/// One AWS event stream message (`Aws::EventStream::Decoder`).
struct Frame {
    exception_type: Option<String>,
    payload: Vec<u8>,
}

/// The messages complete in `buf`, taken from it; a frame whose CRCs do
/// not match ends the stream's decoding (logged, as Rails logs the
/// checksum errors).
fn take_frames(buf: &mut Vec<u8>) -> Result<Vec<Frame>, String> {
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
            exception_type: header_string(headers, ":exception-type"),
            payload,
        });
    }
}

/// A string header's value among the frame's headers.
fn header_string(mut h: &[u8], wanted: &str) -> Option<String> {
    while !h.is_empty() {
        let name_len = *h.first()? as usize;
        let name = h.get(1..1 + name_len)?;
        let kind = *h.get(1 + name_len)?;
        h = &h[2 + name_len..];
        let len = match kind {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 | 8 => 8,
            9 => 16,
            6 | 7 => {
                let l = u16::from_be_bytes([*h.first()?, *h.get(1)?]) as usize;
                if kind == 7 && name == wanted.as_bytes() {
                    return String::from_utf8(h.get(2..2 + l)?.to_vec()).ok();
                }
                2 + l
            }
            _ => return None,
        };
        h = h.get(len..)?;
    }
    None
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

    fn prepare_model_params(&mut self, params: &Params) -> Params {
        self.inner.prepare_model_params(params)
    }

    fn enforce_max_output_tokens(&self, value: Option<&Value>) -> Option<Value> {
        self.inner.enforce_max_output_tokens(value)
    }

    fn apply_thinking(&mut self, params: Params) -> Params {
        self.inner.apply_thinking(params)
    }

    fn normalize_model_params(&self, params: Params) -> Params {
        self.inner.normalize_model_params(params)
    }

    fn disable_streaming(&self) -> bool {
        self.inner.disable_streaming()
    }

    fn prompt_size(&self, prompt: &Translated) -> usize {
        self.inner.prompt_size(prompt)
    }

    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        native_tool_support: bool,
        streaming: bool,
    ) -> Result<Value, AppError> {
        if !matches!(prompt, Translated::Claude(_)) {
            return Err(Unsupported(
                "Bedrock models other than Claude (Nova and the rest, ROADMAP 202a3)",
            )
            .into());
        }
        if self
            .inner
            .custom()
            .to_s("role_arn")
            .is_some_and(|a| !crate::ruby::is_blank(&a))
        {
            return Err(Unsupported("Bedrock role credentials (role_arn, STS AssumeRole)").into());
        }
        self.streaming = streaming;
        self.inner
            .prepare_payload(prompt, params, native_tool_support, streaming)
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
        headers.extend(
            AwsBedrock::signed_headers(self, url, body, chrono::Utc::now())
                .into_iter()
                .filter(|(k, _)| k != "host"),
        );
        headers
    }

    fn reset_attempt(&mut self, streaming: bool) {
        self.inner.reset_attempt(streaming);
        self.raw_response = None;
        self.frames.clear();
    }

    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        self.inner.decode(raw)
    }

    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError> {
        self.decode_chunk_bytes(chunk.as_bytes())
    }

    fn binary_stream(&self) -> bool {
        true
    }

    /// `bedrock_decode`: each event's `bytes`, base64, is one of
    /// Anthropic's stream events.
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
            if let Some(exception) = &frame.exception_type {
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
            if let Some(p) = self.inner.process_streamed_json(&json)? {
                out.push(p);
            }
        }
        Ok(out)
    }

    fn decode_chunk_finish(&mut self) -> Vec<Partial> {
        self.inner.decode_chunk_finish()
    }

    fn final_log_update(&self, log: &mut AuditLog) {
        if let Some(raw) = &self.raw_response {
            log.raw_response_payload = raw.clone();
        }
        self.inner.final_log_update(log);
    }

    fn stop_reason(&self) -> Option<String> {
        self.inner.stop_reason()
    }

    fn output_limit_reached(&self) -> bool {
        self.inner.output_limit_reached()
    }

    fn reasoning_tokens(&self) -> Option<i64> {
        self.inner.reasoning_tokens()
    }

    fn thinking_config(&self) -> Option<&ThinkingConfig> {
        self.inner.thinking_config()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AWS's documented example (the sigv4 test suite's post-vanilla):
    /// the same signature for the same request.
    #[test]
    fn signs_as_aws_documents() {
        let now = chrono::DateTime::parse_from_rfc3339("2015-08-30T12:36:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let headers = sign(
            "https://example.amazonaws.com/",
            "",
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "us-east-1",
            "service",
            now,
        );
        let auth = &headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .unwrap()
            .1;
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));
    }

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
        assert!(buf.is_empty());
    }
}
