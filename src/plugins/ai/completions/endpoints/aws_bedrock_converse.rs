//! `DiscourseAi::Completions::Endpoints::AwsBedrockConverse`
//! (endpoints/aws_bedrock_converse.rb): Bedrock's Converse API, which
//! Rails calls through the AWS SDK (`Aws::BedrockRuntime::Client#converse`
//! and `#converse_stream`) rather than Endpoints::Base's request loop: the
//! SDK's own retries instead of Base's (none when the call has a
//! deadline), one audit log without attempts, the SDK's params as the
//! logged request (snake_case, as Ruby prints them) and `resp.to_h` as the
//! logged response (nothing for a stream), a service error's message as
//! the CompletionFailed.
//!
//! Here the SDK's part is ported: the REST JSON request at the region's
//! endpoint (the params camelCased, the model id in the path), signed
//! with SigV4 (a role's STS credentials, the access key id with the
//! model's key, or the SDK's default credential chain's), or a Bedrock
//! API key as a bearer token; the answer's members snake_cased in the SDK's
//! order; the stream's AWS event stream frames turned into the handler's
//! events.
//!
//! Claude models get AnthropicShared's thinking, effort and output ceiling
//! (in `additional_model_request_fields`); other models none.

use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::super::CompletionFailed;
use super::super::cancel_manager::{CancelManager, within};
use super::super::converse_message_processor::ConverseMessageProcessor;
use super::super::dialects::{Dialect, Translated};
use super::super::open_ai_message_processor::{rb_to_i, truthy};
use super::super::partials::{Output, Partial};
use super::super::prompt::{ToolChoice, rails_json};
use super::super::thinking_config::ThinkingConfig;
use super::anthropic::Anthropic;
use super::base::{AttemptState, Call, PartialFn};
use super::{CustomParams, OutputOptions, Params, Provider, delete, provider_model_params};
use crate::plugins::ai::audit_log::{AuditLog, provider};
use crate::plugins::ai::aws::Credentials;
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;
use crate::{AppError, Unsupported};

/// `Endpoints::Base::TIMEOUT`, the SDK client's read timeout.
const TIMEOUT: Duration = Duration::from_secs(360);
/// The SDK's legacy retry mode: three retries, 0.3 s doubling, no jitter.
const RETRY_LIMIT: usize = 3;
const RETRY_BASE_DELAY: f64 = 0.3;
use crate::plugins::ai::aws::THROTTLING_ERRORS;

pub struct AwsBedrockConverse<'a> {
    /// AnthropicShared's thinking and output ceiling.
    inner: Anthropic<'a>,
    model: &'a LlmModel,
    custom: &'a CustomParams,
    api_key: Option<String>,
    tokenizer: Tokenizer,
    processor: ConverseMessageProcessor,
    output: OutputOptions,
    streaming: bool,
    /// `resp.to_h.to_json` of a whole answer.
    raw_response: Option<String>,
}

/// How the SDK client authenticates (`build_sdk_client`).
enum Auth {
    SigV4(Credentials),
    Bearer(String),
}

/// What the SDK call came to.
enum Outcome {
    Success(Output),
    /// `Aws::BedrockRuntime::Errors::ServiceError`: its status and message.
    ServiceError(u16, String),
    Cancelled,
    /// Anything else the SDK raises (networking errors past its retries,
    /// credentials): logged, then raised.
    Raised(AppError),
}

impl<'a> AwsBedrockConverse<'a> {
    pub fn new(
        model: &'a LlmModel,
        custom: &'a CustomParams,
        api_key: Option<String>,
        tokenizer: Tokenizer,
    ) -> Self {
        let supports = model.name.contains("anthropic") || model.name.contains("claude");
        AwsBedrockConverse {
            inner: Anthropic::new(model, custom, None, tokenizer).converse(supports),
            model,
            custom,
            api_key,
            tokenizer,
            processor: ConverseMessageProcessor::default(),
            output: OutputOptions::default(),
            streaming: false,
            raw_response: None,
        }
    }

    /// `supports_anthropic_thinking?`: the model's name says Claude.
    fn supports_thinking(&self) -> bool {
        self.model.name.contains("anthropic") || self.model.name.contains("claude")
    }

    fn region(&self) -> Option<String> {
        self.custom
            .to_s("region")
            .filter(|r| !crate::ruby::is_blank(r))
    }

    /// `default_options(dialect)`: Claude's output ceiling, thinking and
    /// effort; nothing for other models.
    fn default_options(&mut self) -> Params {
        let mut options = Params::new();
        if self.supports_thinking() {
            options.insert(
                "max_tokens".into(),
                json!(self.inner.effective_max_output_tokens()),
            );
            self.inner.apply_thinking_to_options(&mut options);
            let call_effort = self
                .inner
                .thinking_config()
                .is_some_and(|t| t.output_effort.is_some());
            if !call_effort
                && let Some(effort) = self
                    .custom
                    .str("effort")
                    .filter(|e| ["low", "medium", "high", "xhigh", "max"].contains(e))
            {
                options.insert("output_config".into(), json!({ "effort": effort }));
            }
        }
        options
    }

    /// `build_converse_params(prompt, model_params, dialect)`: the SDK's
    /// params, snake_case, in Rails' order.
    fn build_converse_params(
        &mut self,
        prompt: &Translated,
        params: &Params,
        dialect: &Dialect<'_>,
    ) -> Result<Params, AppError> {
        let Translated::Bedrock {
            system,
            messages,
            tool_config,
        } = prompt
        else {
            return Err(Unsupported("a prompt in another dialect's shape for Converse").into());
        };
        let mut options = self.default_options();
        for (k, v) in params.iter().filter(|(k, _)| *k != "response_format") {
            options.insert(k.clone(), v.clone());
        }
        self.inner.apply_thinking_to_options(&mut options);
        let mut sdk = Params::new();
        sdk.insert("model_id".into(), json!(self.inner.bedrock_model_id()));
        sdk.insert("messages".into(), json!(messages));
        if let Some(system) = system.as_ref().filter(|s| !s.is_empty()) {
            sdk.insert("system".into(), json!(system));
        }
        let mut inference = Params::new();
        for key in ["max_tokens", "temperature", "top_p"] {
            if let Some(v) = options.get(key).filter(|v| truthy(Some(v))) {
                inference.insert(key.into(), v.clone());
            }
        }
        if !inference.is_empty() {
            sdk.insert("inference_config".into(), Value::Object(inference));
        }
        match (tool_config, &dialect.prompt.tool_choice) {
            (None, _) | (_, Some(ToolChoice::None)) => {}
            (Some(config), choice) => {
                let mut config = config.clone();
                match choice {
                    Some(ToolChoice::Tool(name)) if name == "any" => {
                        config["tool_choice"] = json!({ "any": {} });
                    }
                    Some(ToolChoice::Tool(name)) if name != "auto" && name != "none" => {
                        config["tool_choice"] = json!({ "tool": { "name": name } });
                    }
                    _ => {}
                }
                sdk.insert("tool_config".into(), config);
            }
        }
        let mut additional = Params::new();
        for key in ["thinking", "output_config"] {
            if let Some(v) = options.get(key).filter(|v| truthy(Some(v))) {
                additional.insert(key.into(), v.clone());
            }
        }
        if let Some(format) = params.get("response_format").map(|f| &f["json_schema"])
            && !format["schema"].is_null()
            && format["schema"] != json!({})
        {
            let schema = match &format["schema"] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let name = format["name"].as_str().unwrap_or("response_schema");
            sdk.insert(
                "output_config".into(),
                json!({ "text_format": { "type": "json_schema", "structure": {
                    "json_schema": { "schema": schema, "name": name },
                } } }),
            );
        }
        // `extra_model_fields`: JSON deep merged in, ignored when malformed.
        if let Some(extra) = self
            .custom
            .to_s("extra_model_fields")
            .filter(|e| !crate::ruby::is_blank(e))
            && let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(&extra)
        {
            deep_merge(&mut additional, &fields);
        }
        if !additional.is_empty() {
            sdk.insert(
                "additional_model_request_fields".into(),
                Value::Object(additional),
            );
        }
        // `should_apply_caching?`: always, or a tool result among the last
        // five messages.
        let caching = match self.custom.str("prompt_caching") {
            Some("always") => true,
            Some("tool_results") => messages.iter().rev().take(5).any(|m| match &m["content"] {
                Value::Array(parts) => parts.iter().any(|c| !c["tool_result"].is_null()),
                content => !content["tool_result"].is_null(),
            }),
            _ => false,
        };
        if caching
            && let Some(Value::Array(messages)) = sdk.get_mut("messages")
            && let Some(last) = messages.last_mut()
        {
            match &mut last["content"] {
                Value::Array(parts) => parts.push(json!({ "cache_point": { "type": "default" } })),
                Value::String(text) => {
                    let text = std::mem::take(text);
                    last["content"] =
                        json!([{ "text": text }, { "cache_point": { "type": "default" } }]);
                }
                _ => {}
            }
        }
        Ok(sdk)
    }

    /// The endpoint the SDK reaches: the model id escaped into the path.
    fn endpoint_url(&self, model_id: &str) -> String {
        let region = self.region().unwrap_or_default();
        let action = if self.streaming {
            "converse-stream"
        } else {
            "converse"
        };
        format!(
            "https://bedrock-runtime.{region}.amazonaws.com/model/{}/{action}",
            uri_escape(model_id)
        )
    }

    /// `build_sdk_client`'s credentials: a role's, the access key pair, a
    /// Bedrock API key as a bearer token, else the SDK's default chain's.
    async fn auth(&self, config: &crate::config::Config) -> Result<Auth, AppError> {
        let region = self.region().unwrap_or_default();
        if let Some(role_arn) = self
            .custom
            .to_s("role_arn")
            .filter(|a| !crate::ruby::is_blank(a))
        {
            let session = format!("discourse-bedrock-converse-{}", std::process::id());
            let credentials =
                crate::plugins::ai::aws::assume_role(config, &role_arn, &session, &region).await?;
            return Ok(Auth::SigV4(credentials));
        }
        if let Some(access_key_id) = self
            .custom
            .to_s("access_key_id")
            .filter(|k| !crate::ruby::is_blank(k))
        {
            return Ok(Auth::SigV4(Credentials {
                access_key_id,
                secret_access_key: self.api_key.clone().unwrap_or_default(),
                session_token: None,
            }));
        }
        if let Some(key) = self.api_key.clone().filter(|k| !crate::ruby::is_blank(k)) {
            return Ok(Auth::Bearer(key));
        }
        // The client's default credential chain, resolved as it is built;
        // a missing region is raised then, before the signer finds no
        // credentials.
        let region = Some(region.as_str()).filter(|r| !r.is_empty());
        match crate::plugins::ai::aws_credentials::resolve(config, region).await? {
            Some(c) => Ok(Auth::SigV4(c)),
            None if region.is_none() => Err(crate::plugins::ai::aws_credentials::missing_region()),
            None => Err(crate::plugins::ai::aws_credentials::missing_credentials()),
        }
    }
}

/// `Hash#deep_merge!`
fn deep_merge(into: &mut Map<String, Value>, from: &Map<String, Value>) {
    for (k, v) in from {
        match (into.get_mut(k), v) {
            (Some(Value::Object(a)), Value::Object(b)) => deep_merge(a, b),
            _ => {
                into.insert(k.clone(), v.clone());
            }
        }
    }
}

/// `Seahorse::Util.uri_escape`, as the SDK escapes a path label.
fn uri_escape(s: &str) -> String {
    crate::plugins::ai::aws::form_encode(s)
        .replace('+', "%20")
        .replace("%7E", "~")
}

/// A member whose value is a document (`tool_use.input`, `json`): the
/// model's or the tool's own keys.
fn document(key: &str) -> bool {
    matches!(key, "input" | "json")
}

/// The SDK's member names on the wire: snake_case to camelCase, through
/// every structure (document members, such as the additional model
/// request fields, a tool's schema and a call's input, left as they are).
fn camelize(v: &Value) -> Value {
    match v {
        Value::Array(items) => Value::Array(items.iter().map(camelize).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let mut out = String::new();
                    let mut upper = false;
                    for c in k.chars() {
                        if c == '_' {
                            upper = true;
                        } else if upper {
                            out.extend(c.to_uppercase());
                            upper = false;
                        } else {
                            out.push(c);
                        }
                    }
                    {
                        let v = if document(k) { v.clone() } else { camelize(v) };
                        (out, v)
                    }
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The SDK's member names off the wire: camelCase to snake_case.
fn snakeize(v: &Value) -> Value {
    match v {
        Value::Array(items) => Value::Array(items.iter().map(snakeize).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let mut out = String::new();
                    for (i, c) in k.chars().enumerate() {
                        if c.is_ascii_uppercase() {
                            if i > 0 {
                                out.push('_');
                            }
                            out.push(c.to_ascii_lowercase());
                        } else {
                            out.push(c);
                        }
                    }
                    {
                        let v = if document(k) { v.clone() } else { snakeize(v) };
                        (out, v)
                    }
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Whether a message carries a file.
fn holds_bytes(v: &Value) -> bool {
    match v {
        Value::Array(items) => items.iter().any(holds_bytes),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k == "bytes" || (!document(k) && holds_bytes(v))),
        _ => false,
    }
}

/// `ConverseResponse#to_h`: the members present, in the SDK's order.
fn response_to_h(wire: &Value) -> Value {
    const MEMBERS: [&str; 8] = [
        "output",
        "stop_reason",
        "usage",
        "metrics",
        "additional_model_response_fields",
        "trace",
        "performance_config",
        "service_tier",
    ];
    const USAGE: [&str; 5] = [
        "input_tokens",
        "output_tokens",
        "total_tokens",
        "cache_read_input_tokens",
        "cache_write_input_tokens",
    ];
    let snake = snakeize(wire);
    let Value::Object(mut map) = snake else {
        return snake;
    };
    let mut out = Map::new();
    for member in MEMBERS {
        if let Some(mut v) = map.shift_remove(member).filter(|v| !v.is_null()) {
            if member == "usage"
                && let Value::Object(usage) = &mut v
            {
                let mut ordered = Map::new();
                for key in USAGE {
                    if let Some(u) = usage.shift_remove(key).filter(|u| !u.is_null()) {
                        ordered.insert(key.into(), u);
                    }
                }
                ordered.extend(std::mem::take(usage));
                v = Value::Object(ordered);
            }
            if member == "output"
                && let Some(Value::Object(message)) = v.get_mut("message")
            {
                // Message: role, then content.
                let mut ordered = Map::new();
                for key in ["role", "content"] {
                    if let Some(m) = message.shift_remove(key) {
                        ordered.insert(key.into(), m);
                    }
                }
                ordered.extend(std::mem::take(message));
                *message = ordered;
            }
            out.insert(member.into(), v);
        }
    }
    out.extend(map);
    Value::Object(out)
}

/// `event_to_parsed(type, event)` and the handler's other events: one
/// stream frame as the hash the processor reads.
fn frame_event(event_type: &str, payload: &Value) -> Option<Value> {
    match event_type {
        "contentBlockStart" => {
            let mut parsed = json!({ "type": "content_block_start" });
            let tool = &payload["start"]["toolUse"];
            if !tool.is_null() {
                parsed["start"] = json!({ "tool_use": {
                    "name": tool["name"], "tool_use_id": tool["toolUseId"],
                } });
            }
            Some(parsed)
        }
        "contentBlockDelta" => {
            let mut parsed = json!({ "type": "content_block_delta" });
            let delta = &payload["delta"];
            if let Some(text) = delta.get("text").filter(|t| !t.is_null()) {
                parsed["delta"] = json!({ "text": text });
            } else if let Some(tool) = delta.get("toolUse").filter(|t| !t.is_null()) {
                parsed["delta"] = json!({ "tool_use": { "input": tool["input"] } });
            } else if let Some(rc) = delta.get("reasoningContent").filter(|t| !t.is_null()) {
                parsed["delta"] = json!({ "reasoning_content": snakeize(rc) });
            }
            Some(parsed)
        }
        "contentBlockStop" => Some(json!({ "type": "content_block_stop" })),
        "messageStop" => Some(json!({
            "type": "message_stop", "stop_reason": payload["stopReason"],
        })),
        "metadata" => {
            let usage = &payload["usage"];
            (!usage.is_null()).then(|| {
                json!({ "type": "metadata", "usage": {
                    "input_tokens": usage["inputTokens"],
                    "output_tokens": usage["outputTokens"],
                    "cache_read_input_tokens": usage["cacheReadInputTokens"],
                    "cache_write_input_tokens": usage["cacheWriteInputTokens"],
                } })
            })
        }
        _ => None,
    }
}

/// A service error's message and whether the SDK retries it.
fn service_error(status: u16, headers: &reqwest::header::HeaderMap, body: &[u8]) -> (String, bool) {
    let json: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let code = headers
        .get("x-amzn-errortype")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(':').next().unwrap_or_default().to_string())
        .or_else(|| {
            json["__type"]
                .as_str()
                .map(|t| t.rsplit('#').next().unwrap_or_default().to_string())
        })
        .unwrap_or_default();
    let message = json["message"]
        .as_str()
        .or_else(|| json["Message"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| code.clone());
    let retryable = status >= 500 || status == 429 || THROTTLING_ERRORS.contains(&code.as_str());
    (message, retryable)
}

/// The Converse endpoint's `perform_completion!`.
pub async fn perform_completion(
    call: &Call<'_>,
    provider: &mut AwsBedrockConverse<'_>,
    dialect: &Dialect<'_>,
    params: Params,
    partial: Option<PartialFn<'_>>,
) -> Result<Result<Output, CompletionFailed>, AppError> {
    let prepared = super::base::prepare(call, provider, params.clone()).await?;
    if call.cancel.is_some_and(CancelManager::cancelled) {
        return Ok(Ok(Output::default()));
    }
    if let Some(blk) = partial {
        if provider.disable_streaming() {
            // `perform_completion!` again without the block, its partials
            // replayed.
            let result =
                Box::pin(perform_completion(call, provider, dialect, params, None)).await?;
            if let Ok(output) = &result {
                for p in &output.0 {
                    blk(p);
                    if call.cancel.is_some_and(CancelManager::cancelled) {
                        break;
                    }
                }
            }
            return Ok(result);
        }
        return request(call, provider, dialect, prepared, Some(blk)).await;
    }
    request(call, provider, dialect, prepared, None).await
}

/// The SDK call, logged.
async fn request(
    call: &Call<'_>,
    provider: &mut AwsBedrockConverse<'_>,
    dialect: &Dialect<'_>,
    params: Params,
    partial: Option<PartialFn<'_>>,
) -> Result<Result<Output, CompletionFailed>, AppError> {
    let started_at = crate::clock::now_naive();
    let started = Instant::now();
    let mut ttft: Option<i64> = None;
    provider.streaming = partial.is_some();
    provider.processor = ConverseMessageProcessor::new(provider.output);
    provider.raw_response = None;
    let prompt = dialect.translate()?;
    let sdk = provider.build_converse_params(&prompt, &provider_model_params(&params), dialect)?;
    // The SDK takes files as bytes, which Rails cannot log as JSON.
    let request_body = if holds_bytes(&sdk["messages"]) {
        "[converse params contained binary payload, omitted from log]".to_string()
    } else {
        rails_json(&Value::Object(sdk.clone()))
    };
    let mut log = AuditLog {
        provider_id: provider.provider_id(),
        user_id: call.user_id,
        raw_request_payload: request_body,
        request_tokens: Some(provider.prompt_size(&prompt) as i64),
        feature_name: call.feature_name.map(str::to_string),
        llm_id: (call.model.id != 0).then_some(call.model.id),
        language_model: call.model.name.clone(),
        topic_id: dialect.prompt.topic_id,
        post_id: dialect.prompt.post_id,
        feature_context: call.feature_context.cloned(),
        ..AuditLog::default()
    };
    if call.cancel.is_some_and(CancelManager::cancelled) {
        return Ok(Ok(Output::default()));
    }
    let mut state = AttemptState::default();
    let mut handler = super::base::Handler::new(None, super::base::structured_output(&params));
    let outcome = match provider.auth(call.cx.config).await {
        Ok(auth) => {
            send(
                call,
                provider,
                &sdk,
                &auth,
                &mut state,
                &mut handler,
                &mut log,
                started,
                &mut ttft,
                partial,
            )
            .await
        }
        Err(e) => Outcome::Raised(e),
    };
    let cancelled = matches!(outcome, Outcome::Cancelled);
    // `should_log`: a cancelled call only with output.
    if !cancelled || !state.partials_raw.is_empty() {
        let success = matches!(outcome, Outcome::Success(_));
        if let Outcome::ServiceError(status, _) = &outcome {
            log.response_status = Some(i32::from(*status));
        }
        super::base::persist_completion_log(
            call, provider, &mut log, state, None, success, started_at, started, ttft,
        )
        .await?;
    }
    super::base::track_failures(call, matches!(outcome, Outcome::Success(_))).await?;
    match outcome {
        Outcome::Success(output) => Ok(Ok(output)),
        Outcome::ServiceError(_, message) => {
            if call.feature_name != Some("spam_detection") {
                tracing::error!(
                    "DiscourseAi::Completions::Endpoints::AwsBedrockConverse: {message}"
                );
            }
            Ok(Err(CompletionFailed(message)))
        }
        Outcome::Cancelled => Ok(Ok(Output::default())),
        Outcome::Raised(e) => Err(e),
    }
}

/// `client.converse` / `client.converse_stream`, with the SDK's retries
/// when the call has no deadline (`retry_limit: 0` when it has one).
#[allow(clippy::too_many_arguments)]
async fn send(
    call: &Call<'_>,
    provider: &mut AwsBedrockConverse<'_>,
    sdk: &Params,
    auth: &Auth,
    state: &mut AttemptState,
    handler: &mut super::base::Handler,
    log: &mut AuditLog,
    started: Instant,
    ttft: &mut Option<i64>,
    mut partial: Option<&mut (dyn FnMut(&Partial) + Send + '_)>,
) -> Outcome {
    let Some(region) = provider.region() else {
        return Outcome::Raised(
            std::io::Error::other("Aws::Errors::MissingRegionError: missing region").into(),
        );
    };
    let mut wire = Map::new();
    for (k, v) in sdk {
        match k.as_str() {
            "model_id" => {}
            "additional_model_request_fields" => {
                wire.insert("additionalModelRequestFields".into(), v.clone());
            }
            other => {
                let key = camelize(&json!({ other: null }));
                let key = key
                    .as_object()
                    .and_then(|m| m.keys().next().cloned())
                    .unwrap_or_default();
                wire.insert(key, camelize(v));
            }
        }
    }
    let body = Value::Object(wire).to_string();
    let model_id = sdk["model_id"].as_str().unwrap_or_default().to_string();
    let url = provider.endpoint_url(&model_id);
    let target = super::base::remap_host(call.cx.config, &url);
    let client = match reqwest::Client::builder().read_timeout(TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => return Outcome::Raised(e.into()),
    };
    let retries = if call.cancel.is_some_and(CancelManager::has_deadline) {
        0
    } else {
        RETRY_LIMIT
    };
    let mut attempt = 0;
    loop {
        let mut request = client
            .post(&target)
            .header("Content-Type", "application/json")
            .body(body.clone());
        match auth {
            Auth::Bearer(key) => request = request.header("Authorization", format!("Bearer {key}")),
            Auth::SigV4(credentials) => {
                for (name, value) in crate::plugins::ai::aws::sign(
                    &url,
                    &body,
                    &[("content-type", "application/json")],
                    credentials,
                    &region,
                    "bedrock",
                    false,
                    chrono::Utc::now(),
                )
                .into_iter()
                .filter(|(k, _)| k != "host")
                {
                    request = request.header(name, value);
                }
            }
        }
        let Some(sent) = within(call.cancel, request.send()).await else {
            return Outcome::Cancelled;
        };
        let response = match sent {
            Ok(r) => r,
            Err(e) => {
                if attempt < retries {
                    attempt += 1;
                    retry_wait(call, attempt).await;
                    continue;
                }
                return Outcome::Raised(
                    std::io::Error::other(format!("Seahorse::Client::NetworkingError: {e}")).into(),
                );
            }
        };
        let status = response.status().as_u16();
        if status != 200 {
            let headers = response.headers().clone();
            let Some(read) = within(call.cancel, response.bytes()).await else {
                return Outcome::Cancelled;
            };
            let bytes = read.map(|b| b.to_vec()).unwrap_or_default();
            let (message, retryable) = service_error(status, &headers, &bytes);
            if retryable && attempt < retries {
                attempt += 1;
                retry_wait(call, attempt).await;
                continue;
            }
            return Outcome::ServiceError(status, message);
        }
        log.response_status = Some(200);
        let mut record_first_token = || {
            if ttft.is_none() {
                *ttft = Some((started.elapsed().as_secs_f64() * 1000.0).round() as i64);
            }
        };
        let Some(blk) = partial.as_deref_mut() else {
            // `client.converse(sdk_params)`
            let Some(read) = within(call.cancel, response.bytes()).await else {
                return Outcome::Cancelled;
            };
            let raw = match read {
                Ok(b) => b,
                Err(e) => return Outcome::Raised(e.into()),
            };
            let wire: Value = match serde_json::from_slice(&raw) {
                Ok(v) => v,
                Err(e) => return Outcome::Raised(e.into()),
            };
            let to_h = response_to_h(&wire);
            provider.raw_response = Some(rails_json(&to_h));
            let mut results = provider.processor.process_message(&to_h);
            for p in &results {
                state.partials_raw.push_str(&p.to_s());
            }
            record_first_token();
            if let Some(structured) = handler.collect(&results) {
                state.visible_output = structured.visible();
                return Outcome::Success(Output(vec![structured]));
            }
            results.retain(|p| !matches!(p, Partial::Text(s) if crate::ruby::is_blank(s)));
            state.visible_output = results.iter().any(Partial::visible);
            return Outcome::Success(Output(results));
        };
        // `client.converse_stream(sdk_params.merge(event_stream_handler:))`
        let mut response = response;
        let mut frames: Vec<u8> = Vec::new();
        let mut response_data = String::new();
        loop {
            let Some(read) = within(call.cancel, response.chunk()).await else {
                return Outcome::Cancelled;
            };
            let chunk = match read {
                Ok(Some(c)) => c,
                Ok(None) => break,
                Err(e) => {
                    return Outcome::Raised(
                        std::io::Error::other(format!("Seahorse::Client::NetworkingError: {e}"))
                            .into(),
                    );
                }
            };
            frames.extend_from_slice(&chunk);
            let decoded = match super::aws_bedrock::take_frames(&mut frames) {
                Ok(f) => f,
                Err(e) => {
                    return Outcome::Raised(std::io::Error::other(e).into());
                }
            };
            for frame in decoded {
                let payload: Value = serde_json::from_slice(&frame.payload).unwrap_or(Value::Null);
                if frame.header(":message-type") == Some("exception") {
                    tracing::error!(
                        "DiscourseAi::Completions::Endpoints::AwsBedrockConverse: stream error: {} {payload}",
                        frame.header(":exception-type").unwrap_or_default()
                    );
                    continue;
                }
                let Some(event) =
                    frame_event(frame.header(":event-type").unwrap_or_default(), &payload)
                else {
                    continue;
                };
                if let Some(p) = provider.processor.process_streamed_message(&event) {
                    // The handler's block: the first token's time, the
                    // partials' text, the caller's block.
                    state.output_started = true;
                    state.partials_raw.push_str(&p.to_s());
                    if let Partial::Text(s) = &p {
                        response_data.push_str(s);
                    }
                    handler.handle(p, state, &mut record_first_token, blk);
                }
            }
        }
        handler.finish(state, &mut record_first_token, blk);
        return Outcome::Success(Output(vec![Partial::Text(response_data)]));
    }
}

/// The SDK's legacy backoff: 0.3 s, doubling, cut short by a cancel.
async fn retry_wait(call: &Call<'_>, attempt: usize) {
    let delay = RETRY_BASE_DELAY * f64::from(1u32 << (attempt - 1));
    within(
        call.cancel,
        tokio::time::sleep(Duration::from_secs_f64(delay)),
    )
    .await;
}

impl Provider for AwsBedrockConverse<'_> {
    fn provider_id(&self) -> i32 {
        provider::BEDROCK_CONVERSE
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
        self.inner.prepare_model_params(params)
    }

    fn enforce_max_output_tokens(&self, value: Option<&Value>) -> Option<Value> {
        self.inner.enforce_max_output_tokens(value)
    }

    fn apply_thinking(&mut self, params: Params) -> Params {
        self.inner.apply_thinking(params)
    }

    /// Converse's own: thinking strips the sampling params, else the ones
    /// the model refuses go.
    fn normalize_model_params(&self, mut params: Params) -> Params {
        let thinking = self.inner.thinking_config();
        if thinking.is_some_and(|t| t.enabled) {
            super::strip_sampling_params(thinking, &mut params);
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

    /// AnthropicShared's: the system blocks and the messages as Ruby
    /// prints them.
    fn prompt_size(&self, prompt: &Translated) -> usize {
        let Translated::Bedrock {
            system, messages, ..
        } = prompt
        else {
            return 0;
        };
        let system = system
            .as_ref()
            .map(|s| crate::plugins::ai::ruby_inspect_symbol_list(s))
            .unwrap_or_default();
        let text = format!(
            "{system} {}",
            crate::plugins::ai::ruby_inspect_symbol_list(messages)
        );
        self.tokenizer.size(&text)
    }

    fn configure(&mut self, output: OutputOptions) {
        self.output = output;
    }

    /// The SDK's params; the request is made by `perform_completion`.
    fn prepare_payload(
        &mut self,
        prompt: &Translated,
        params: &Params,
        dialect: &Dialect<'_>,
        streaming: bool,
    ) -> Result<Value, AppError> {
        self.streaming = streaming;
        Ok(Value::Object(
            self.build_converse_params(prompt, params, dialect)?,
        ))
    }

    fn url(&self) -> Result<String, AppError> {
        Ok(self.endpoint_url(&self.inner.bedrock_model_id()))
    }

    fn headers(&self) -> Vec<(String, String)> {
        vec![("Content-Type".into(), "application/json".into())]
    }

    fn reset_attempt(&mut self, _streaming: bool) {
        self.processor = ConverseMessageProcessor::new(self.output);
    }

    fn decode(&mut self, raw: &str) -> Result<Vec<Partial>, AppError> {
        let wire: Value = serde_json::from_str(raw)?;
        Ok(self.processor.process_message(&response_to_h(&wire)))
    }

    fn decode_chunk(&mut self, _chunk: &str) -> Result<Vec<Partial>, AppError> {
        Ok(Vec::new())
    }

    /// The ensure block's: `raw_response` only for a whole answer, the
    /// tokens the SDK reported.
    fn final_log_update(&self, log: &mut AuditLog) {
        log.raw_response_payload = self
            .raw_response
            .clone()
            .filter(|r| !crate::ruby::is_blank(r));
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
        if let Some(t) = set(&self.processor.cache_write_input_tokens) {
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
        self.inner.thinking_config()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_go_camel_on_the_wire_and_snake_off_it() {
        assert_eq!(
            camelize(&json!({"inference_config": {"max_tokens": 5, "top_p": 1}})),
            json!({"inferenceConfig": {"maxTokens": 5, "topP": 1}})
        );
        let to_h = response_to_h(&json!({
            "metrics": {"latencyMs": 5},
            "usage": {"totalTokens": 3, "inputTokens": 2, "outputTokens": 1},
            "stopReason": "end_turn",
            "output": {"message": {"role": "assistant", "content": [{"text": "2"}]}}
        }));
        assert_eq!(
            to_h.to_string(),
            r#"{"output":{"message":{"role":"assistant","content":[{"text":"2"}]}},"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3},"metrics":{"latency_ms":5}}"#
        );
    }

    #[test]
    fn the_model_id_is_escaped_into_the_path() {
        assert_eq!(
            uri_escape("anthropic.claude-sonnet-4-5-20250929-v1:0"),
            "anthropic.claude-sonnet-4-5-20250929-v1%3A0"
        );
    }

    #[test]
    fn stream_frames_become_handler_events() {
        assert_eq!(
            frame_event(
                "contentBlockDelta",
                &json!({"delta": {"text": "1"}, "contentBlockIndex": 0})
            ),
            Some(json!({"type": "content_block_delta", "delta": {"text": "1"}}))
        );
        assert_eq!(
            frame_event("messageStop", &json!({"stopReason": "end_turn"})),
            Some(json!({"type": "message_stop", "stop_reason": "end_turn"}))
        );
        assert_eq!(
            frame_event("messageStart", &json!({"role": "assistant"})),
            None
        );
    }
}
