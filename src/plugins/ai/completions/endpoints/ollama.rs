//! `DiscourseAi::Completions::Endpoints::Ollama` (endpoints/ollama.rb):
//! Ollama's chat API, outside production only. Its stream is bare JSON
//! lines; a model with native tools never streams (Ollama refuses tool
//! calls in a stream), so `stream: false` goes with those requests.

use serde_json::{Value, json};

use super::super::dialects::{Dialect, Translated};
use super::super::json_stream_decoder::JsonStreamDecoder;
use super::super::partials::{Partial, ToolCall};
use super::{CustomParams, Params, Provider, delete};
use crate::AppError;
use crate::plugins::ai::audit_log::{AuditLog, provider};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;

pub struct Ollama<'a> {
    model: &'a LlmModel,
    custom: &'a CustomParams,
    tokenizer: Tokenizer,
    decoder: JsonStreamDecoder,
}

impl<'a> Ollama<'a> {
    pub fn new(model: &'a LlmModel, custom: &'a CustomParams, tokenizer: Tokenizer) -> Self {
        Ollama {
            model,
            custom,
            tokenizer,
            decoder: JsonStreamDecoder::json_lines(),
        }
    }
}

impl Provider for Ollama<'_> {
    fn provider_id(&self) -> i32 {
        provider::OLLAMA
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

    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        dialect: &Dialect<'_>,
        streaming: bool,
    ) -> Result<Value, AppError> {
        let messages = super::messages(prompt)?;
        let mut payload = Params::new();
        payload.insert("model".into(), json!(self.model.name));
        for (k, v) in params {
            payload.insert(k.clone(), v.clone());
        }
        payload.insert("messages".into(), json!(messages));
        let native = dialect.native_tool_support();
        if native || !streaming {
            payload.insert("stream".into(), json!(false));
        }
        if native && let Some(tools) = dialect.tools() {
            payload.insert("tools".into(), tools);
        }
        Ok(Value::Object(payload))
    }

    /// `use_ssl?` is false, whatever the URL's scheme: Base opens the
    /// connection with `FinalDestination::HTTP.start(host, port, use_ssl:
    /// false)`, so an https URL is spoken to in plain HTTP on its port
    /// (443 when it names none), never over TLS.
    fn url(&self) -> Result<String, AppError> {
        let url = self.model.url.clone().unwrap_or_default();
        Ok(plain_http(&url))
    }

    fn headers(&self) -> Vec<(String, String)> {
        vec![("Content-Type".into(), "application/json".into())]
    }

    fn reset_attempt(&mut self, _streaming: bool) {
        self.decoder = JsonStreamDecoder::json_lines();
    }

    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        let json: Value = serde_json::from_str(raw)?;
        let mut out = Vec::new();
        match &json["message"]["content"] {
            Value::String(s) if !s.is_empty() => out.push(Partial::Text(s.clone())),
            Value::String(_) | Value::Null => {}
            other => out.push(Partial::Text(other.to_string())),
        }
        for (i, call) in json["message"]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            out.push(Partial::ToolCall(ToolCall::numbered(
                i,
                &call["function"],
                "arguments",
            )));
        }
        Ok(out)
    }

    fn decode_chunk(&mut self, chunk: &str) -> Result<Vec<Partial>, AppError> {
        Ok(self
            .decoder
            .push(chunk)?
            .iter()
            .filter_map(|json| json["message"]["content"].as_str())
            .map(|s| Partial::Text(s.to_string()))
            .collect())
    }

    fn final_log_update(&self, _log: &mut AuditLog) {}
}

/// An https URL as Rails reaches it with `use_ssl: false`: plain HTTP to
/// the same host and port (443 when the URL names none). Other URLs as
/// they are.
fn plain_http(url: &str) -> String {
    let Some(rest) = url.strip_prefix("https://") else {
        return url.to_string();
    };
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.to_string();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = match parsed.host() {
        Some(url::Host::Ipv6(ip)) => format!("[{ip}]"),
        Some(h) => h.to_string(),
        None => return url.to_string(),
    };
    let port = parsed.port().unwrap_or(443);
    format!("http://{host}:{port}{}", &rest[authority_end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_is_spoken_to_in_plain_http_on_its_port() {
        assert_eq!(
            plain_http("https://ollama.example.com/api/chat"),
            "http://ollama.example.com:443/api/chat"
        );
        assert_eq!(
            plain_http("https://ollama.example.com:11434/api/chat"),
            "http://ollama.example.com:11434/api/chat"
        );
        assert_eq!(
            plain_http("http://localhost:11434/api/chat"),
            "http://localhost:11434/api/chat"
        );
    }
}
