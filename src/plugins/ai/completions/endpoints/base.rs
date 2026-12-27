//! `DiscourseAi::Completions::Endpoints::Base` (endpoints/base.rb): the
//! request every provider endpoint makes, retried when the provider is
//! rate limited (429) or briefly failing (408, 409, 5xx, network errors),
//! each call recorded as an AiApiAuditLog row (with the attempts when it
//! was retried, its tokens, cost, timing and completion state), an
//! AiApiRequestStat, the user's quota usage and a seeded model's credits;
//! a saved model's failures counted toward the "LLM failing" admin
//! problem.
//!
//! What comes out is read for tool calls written as XML, loses the tags a
//! provider wants hidden, and fills the structured output when a format was
//! asked for; a file in it is stored as an upload.
//!
//! Not ported here: the execution context's loggers, and `LlmMetric`,
//! which reports to Prometheus only where discourse-prometheus runs.

use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::super::cancel_manager::{CancelManager, within};
use super::super::dialects::Dialect;
use super::super::execution_context::{GeneratedOutput, Settling, TokenUsage};
use super::super::partials::{Output, Partial, Structured, Thinking};
use super::super::prompt::rails_json;
use super::super::structured_output::StructuredOutput;
use super::super::xml_tag_stripper::XmlTagStripper;
use super::super::xml_tool_processor::XmlToolProcessor;
use super::super::{CompletionFailed, Cx};
use super::{OutputOptions, Params, Provider, provider_model_params};
use crate::plugins::ai::audit_log::{AuditLog, completion_state, estimated_cost};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::quotas;
use crate::plugins::ai::tokenizer::Tokenizer;
use crate::{AppError, Unsupported};

/// `FAIL_THRESHOLD`: failures in a row before the problem is raised.
const FAIL_THRESHOLD: i64 = 5;
/// `FAIL_TTL`
const FAIL_TTL_SECONDS: i64 = 3600;
/// `RATE_LIMIT_RETRY_DELAYS`
const RATE_LIMIT_RETRY_DELAYS: [f64; 3] = [2.0, 8.0, 16.0];
/// `RETRY_JITTER_MAX_SECONDS`
const RETRY_JITTER_MAX_SECONDS: f64 = 1.0;
/// `TRANSIENT_ERROR_RETRY_DELAYS`
const TRANSIENT_ERROR_RETRY_DELAYS: [f64; 2] = [0.5, 1.0];
/// `MAX_RETRY_AFTER_SECONDS`
const MAX_RETRY_AFTER_SECONDS: f64 = 60.0;
/// `NETWORK_ERROR_RETRY_STATUS`: a retried network failure's status in
/// the attempts, outside the HTTP range.
const NETWORK_ERROR_RETRY_STATUS: i32 = 0;
/// `TIMEOUT`: reasoning models can take minutes to answer.
const TIMEOUT: Duration = Duration::from_secs(360);
/// `STREAM_DEADLINE`
const STREAM_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// One call: who makes it, for what, and the model's tokenizer.
pub struct Call<'a> {
    pub cx: &'a Cx<'a>,
    pub model: &'a LlmModel,
    pub user_id: Option<i64>,
    pub feature_name: Option<&'a str>,
    pub tokenizer: Tokenizer,
    /// `cancel_manager:`
    pub cancel: Option<&'a CancelManager>,
    /// `partial_tool_calls:` and `output_thinking:`
    pub output: OutputOptions,
    /// `feature_context:`
    pub feature_context: Option<&'a Value>,
    /// `execution_context.audit_log_id`: the log's row, once written.
    pub audit_log_id: &'a std::sync::atomic::AtomicI64,
    /// `token_usage_tracker`
    pub usage: Option<&'a TokenUsage>,
    /// What the output counts against.
    pub settling: Option<&'a Settling>,
}

impl Call<'_> {
    fn pool(&self) -> &PgPool {
        self.cx.pool
    }
}

/// Where streamed partials go (Rails' block).
pub type PartialFn<'p> = &'p mut (dyn FnMut(&Partial) + Send);

/// `perform_completion!` up to the request: the quotas and credits
/// checked, the output ceiling and thinking applied, the params put in
/// the provider's terms.
pub(super) async fn prepare(
    call: &Call<'_>,
    provider: &mut dyn Provider,
    mut params: Params,
) -> Result<Params, AppError> {
    {
        let mut conn = call.pool().acquire().await?;
        quotas::check_quotas(&mut conn, call.cx.i18n, call.model, call.user_id).await?;
        quotas::check_credits(&mut conn, call.model, call.feature_name).await?;
    }
    if let Some(max_tokens) = provider.enforce_max_output_tokens(params.get("max_tokens")) {
        params.insert("max_tokens".into(), max_tokens);
    }
    let params = provider.apply_thinking(params);
    Ok(provider.normalize_model_params(params))
}

/// `perform_completion!(dialect, user, model_params, feature_name:, &blk)`:
/// the completion, streamed to `partial` when given. A model set not to
/// stream answers whole and has its partials replayed.
pub async fn perform_completion(
    call: &Call<'_>,
    provider: &mut dyn Provider,
    dialect: &Dialect<'_>,
    params: Params,
    partial: Option<PartialFn<'_>>,
) -> Result<Result<Output, CompletionFailed>, AppError> {
    let mut params = prepare(call, provider, params).await?;
    if call.cancel.is_some_and(CancelManager::cancelled) {
        return Ok(Ok(Output::default()));
    }
    if let Some(blk) = partial {
        if provider.disable_streaming() {
            // `replay_non_streaming_as_streaming!`: perform_completion!
            // again without the block.
            params = prepare(call, provider, params).await?;
            let result = request_with_retries(call, provider, dialect, &params, None).await?;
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
        return request_with_retries(call, provider, dialect, &params, Some(blk)).await;
    }
    request_with_retries(call, provider, dialect, &params, None).await
}

/// How an attempt ended.
enum Attempt {
    Success(Output),
    /// CompletionFailed, retried when `retry_delay` is set. `retry_status`
    /// is the attempt's status (0 for a network error), none when the
    /// failure came after output had started.
    Failed {
        message: String,
        retry_status: Option<i32>,
        retry_delay: Option<f64>,
    },
    /// The caller cancelled (or its deadline passed): logged when output
    /// had come, and the call answers nil.
    Cancelled,
    /// An error Rails does not rescue (the SSRF check, a response that is
    /// not JSON): the call is logged, then it is raised.
    Raised(AppError),
}

/// What an attempt read, for the log.
#[derive(Default)]
pub(super) struct AttemptState {
    pub(super) response_raw: Vec<u8>,
    pub(super) partials_raw: String,
    pub(super) visible_output: bool,
    pub(super) output_started: bool,
    /// `attempt_output`: what a stream was read as.
    pub(super) read: GeneratedOutput,
}

/// `perform_completion_request_with_retries`
async fn request_with_retries(
    call: &Call<'_>,
    provider: &mut dyn Provider,
    dialect: &Dialect<'_>,
    params: &Params,
    mut partial: Option<PartialFn<'_>>,
) -> Result<Result<Output, CompletionFailed>, AppError> {
    let streaming = partial.is_some();
    let translated = dialect.translate()?;
    let started_at = crate::clock::now_naive();
    let started = Instant::now();
    let mut ttft: Option<i64> = None;
    let mut retry_count_429 = 0usize;
    // 408/409/5xx and network errors share one budget.
    let mut retry_count_transient = 0usize;
    let mut request_attempts: Vec<Value> = Vec::new();
    let mut retried = false;
    let mut next_attempt_delay_ms: i64 = 0;
    let payload = provider.prepare_payload(
        &translated,
        &provider_model_params(params),
        dialect,
        streaming,
    )?;
    let request_body = rails_json(&payload);
    let mut log = AuditLog {
        provider_id: provider.provider_id(),
        user_id: call.user_id,
        raw_request_payload: request_body.clone(),
        request_tokens: Some(provider.prompt_size(&translated) as i64),
        feature_name: call.feature_name.map(str::to_string),
        llm_id: (call.model.id != 0).then_some(call.model.id),
        language_model: call.model.name.clone(),
        topic_id: dialect.prompt.topic_id,
        post_id: dialect.prompt.post_id,
        feature_context: call.feature_context.cloned(),
        ..AuditLog::default()
    };
    loop {
        if call.cancel.is_some_and(CancelManager::cancelled) {
            return Ok(Ok(Output::default()));
        }
        provider.reset_attempt(streaming);
        let current_attempt_delay_ms = next_attempt_delay_ms;
        // `model_uri`'s CompletionFailed, before the request: nothing logged.
        if let Some(message) = provider.url_failure() {
            return Ok(Err(CompletionFailed(message)));
        }
        // `prepare_request`: a URL that does not parse raises before the
        // request, and nothing is logged.
        let url = remap_host(call.cx.config, &provider.url()?);
        let headers = provider.signed_headers(&url, &request_body);
        let mut state = AttemptState::default();
        let outcome = attempt(
            call,
            provider,
            dialect,
            params,
            &url,
            &headers,
            &request_body,
            partial.as_deref_mut(),
            &mut log,
            &mut state,
            started,
            &mut ttft,
            retry_count_429,
            retry_count_transient,
        )
        .await;
        match outcome {
            Attempt::Failed {
                retry_status: Some(status),
                retry_delay: Some(delay),
                ..
            } => {
                request_attempts.push(request_attempt(status, current_attempt_delay_ms));
                retried = true;
                next_attempt_delay_ms = (delay * 1000.0).round() as i64;
                if status == 429 {
                    retry_count_429 += 1;
                } else {
                    retry_count_transient += 1;
                }
                if delay > 0.0 {
                    within(
                        call.cancel,
                        tokio::time::sleep(Duration::from_secs_f64(delay)),
                    )
                    .await;
                }
                continue;
            }
            outcome => {
                let (success, retry_status) = match &outcome {
                    Attempt::Success(_) => (true, None),
                    Attempt::Failed { retry_status, .. } => (false, *retry_status),
                    Attempt::Raised(_) | Attempt::Cancelled => (false, None),
                };
                let cancelled = matches!(outcome, Attempt::Cancelled);
                // `should_log`: a cancelled call only with output.
                if cancelled && state.partials_raw.is_empty() {
                    return Ok(Ok(Output::default()));
                }
                if retried && let Some(status) = retry_status.or(log.response_status) {
                    request_attempts.push(request_attempt(status, current_attempt_delay_ms));
                }
                persist_completion_log(
                    call,
                    provider,
                    &mut log,
                    state,
                    (!request_attempts.is_empty()).then(|| Value::Array(request_attempts)),
                    success,
                    started_at,
                    started,
                    ttft,
                )
                .await?;
                if !cancelled {
                    track_failures(call, success).await?;
                }
                return match outcome {
                    Attempt::Success(output) => Ok(Ok(output)),
                    Attempt::Cancelled => Ok(Ok(Output::default())),
                    Attempt::Failed { message, .. } => Ok(Err(CompletionFailed(message))),
                    Attempt::Raised(e) => Err(e),
                };
            }
        }
    }
}

/// A provider's fixed host where the config says it is reached
/// (`Config::auth_provider_hosts`, set by tests only): Bedrock's and
/// Vertex AI's on a stub.
pub fn remap_host(config: &crate::config::Config, url: &str) -> String {
    for (from, to) in &config.auth_provider_hosts {
        if let Some(rest) = url.strip_prefix(from.as_str()) {
            return format!("{to}{rest}");
        }
    }
    url.to_string()
}

/// `request_attempt(status, delay_ms)`
fn request_attempt(status: i32, delay_ms: i64) -> Value {
    json!({ "status": status, "delay_ms": delay_ms })
}

/// One request to the provider.
#[allow(clippy::too_many_arguments)]
async fn attempt<'b>(
    call: &Call<'_>,
    provider: &mut dyn Provider,
    dialect: &Dialect<'_>,
    params: &Params,
    url: &str,
    headers: &[(String, String)],
    body: &str,
    partial: Option<&mut (dyn FnMut(&Partial) + Send + 'b)>,
    log: &mut AuditLog,
    state: &mut AttemptState,
    started: Instant,
    ttft: &mut Option<i64>,
    retry_count_429: usize,
    retry_count_transient: usize,
) -> Attempt {
    let urls = crate::url::Urls {
        config: call.cx.config,
        settings: call.cx.settings,
    };
    let fetcher = crate::final_destination::Fetcher {
        settings: call.cx.settings,
        urls,
    };
    let Some(client) = within(
        call.cancel,
        fetcher.http_client(url, TIMEOUT, STREAM_DEADLINE),
    )
    .await
    else {
        return Attempt::Cancelled;
    };
    let client = match client {
        Ok(crate::final_destination::HttpClient::Ready(c)) => c,
        // SSRFDetector's errors are SocketErrors, retried as the network's.
        Ok(crate::final_destination::HttpClient::Disallowed) => {
            return network_error(
                provider,
                log,
                state,
                "FinalDestination: all resolved IPs were disallowed".into(),
                retry_count_transient,
            );
        }
        Ok(crate::final_destination::HttpClient::LookupFailed) => {
            return network_error(
                provider,
                log,
                state,
                "FinalDestination: lookup failed".into(),
                retry_count_transient,
            );
        }
        Ok(crate::final_destination::HttpClient::BadUri) => {
            return Attempt::Raised(Unsupported("an LLM URL that is not http(s)").into());
        }
        Err(e) => return Attempt::Raised(e),
    };
    let mut request = client.post(url).body(body.to_string());
    request = request.header("User-Agent", crate::schema::user_agent());
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let Some(sent) = within(call.cancel, request.send()).await else {
        return Attempt::Cancelled;
    };
    let mut response = match sent {
        Ok(r) => r,
        Err(e) => {
            let message = network_message(&e, url);
            return network_error(provider, log, state, message, retry_count_transient);
        }
    };
    let max_body_bytes = provider.max_response_bytes();
    let status = response.status().as_u16() as i32;
    log.response_status = Some(status);
    if status != 200 {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let Some(read) = within(call.cancel, read_body(response, max_body_bytes)).await else {
            return Attempt::Cancelled;
        };
        let body = match read {
            Ok(b) => b,
            Err(ReadError::TooLarge(e)) => return Attempt::Raised(e.into()),
            Err(ReadError::Network(e)) => {
                let message = network_message(&e, url);
                return network_error(provider, log, state, message, retry_count_transient);
            }
        };
        let body_text = String::from_utf8_lossy(&body).into_owned();
        let delay = retry_delay_for_response(
            status,
            retry_after.as_deref(),
            provider.retry_delay_from_body(&body_text),
            retry_count_429,
            retry_count_transient,
        );
        // `log_provider_error`, which spam scanning reports elsewhere.
        if call.feature_name != Some("spam_detection") {
            if delay.is_some() {
                tracing::warn!(status, body = %body_text, "LLM provider error");
            } else {
                tracing::error!(status, body = %body_text, "LLM provider error");
            }
        }
        state.response_raw.extend_from_slice(&body);
        return Attempt::Failed {
            message: body_text,
            retry_status: Some(status),
            retry_delay: delay,
        };
    }

    let mut record_first_token = || {
        if ttft.is_none() {
            *ttft = Some((started.elapsed().as_secs_f64() * 1000.0).round() as i64);
        }
    };

    let has_tools = dialect.prompt.has_tools();
    // `build_xml_tool_processor`
    let mut xml = (has_tools && provider.xml_tools_enabled(dialect.native_tool_support()))
        .then(|| XmlToolProcessor::new(call.output.partial_tool_calls, &dialect.prompt.tools));
    // `build_xml_stripper`
    let tags = provider.xml_tags_to_strip(has_tools);
    let stripper = (!tags.is_empty()).then(|| XmlTagStripper::new(tags));
    let prefilled = provider.forced_json_through_prefill();
    let structured = structured_output(params).inspect(|s| {
        // The answer comes without the start of its JSON.
        if prefilled {
            s.lock().prefill();
        }
    });
    let mut handler = Handler::new(stripper, structured);

    let Some(blk) = partial else {
        // `non_streaming_response`
        let Some(read) = within(call.cancel, read_body(response, max_body_bytes)).await else {
            return Attempt::Cancelled;
        };
        let raw = match read {
            Ok(b) => b,
            Err(ReadError::TooLarge(e)) => return Attempt::Raised(e.into()),
            Err(ReadError::Network(e)) => {
                let message = network_message(&e, url);
                return network_error(provider, log, state, message, retry_count_transient);
            }
        };
        state.response_raw.extend_from_slice(&raw);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let mut data = match provider.decode(&text) {
            Ok(d) => d,
            Err(e) => return Attempt::Raised(e),
        };
        if let Some(message) = provider.take_failure() {
            return Attempt::Failed {
                message,
                retry_status: None,
                retry_delay: None,
            };
        }
        data = match store_media(call, data).await {
            Ok(d) => d,
            Err(e) => return Attempt::Raised(e),
        };
        for p in &data {
            state.partials_raw.push_str(&p.to_s());
        }
        if let Some(xml) = xml.as_mut() {
            // Rails keeps what the last partial came to.
            for p in std::mem::take(&mut data) {
                match p {
                    Partial::Text(text) => {
                        data = xml.push(&text);
                        data.extend(xml.finish());
                    }
                    other => data.push(other),
                }
            }
        }
        // What was only stripped text is returned but not visible.
        let mut visible = data.clone();
        let stripping = handler.stripper.is_some();
        if let Some(stripper) = handler.stripper.as_mut() {
            for (p, seen) in data.iter_mut().zip(visible.iter_mut()) {
                if let (Partial::Text(text), Partial::Text(seen)) = (p, seen) {
                    let stripped = stripper.push(text).unwrap_or_default();
                    if !crate::ruby::is_blank(&stripped) {
                        text.clone_from(&stripped);
                    }
                    *seen = stripped;
                }
            }
            data.push(Partial::Text(stripper.finish()));
            visible.push(Partial::Text(stripper.finish_visible()));
        }
        data.retain(|p| !matches!(p, Partial::Text(s) if crate::ruby::is_blank(s)));
        record_first_token();
        if let Some(structured) = handler.collect(&data) {
            state.visible_output = if stripping {
                let mut seen = StructuredOutput::new(&Params::new());
                if prefilled {
                    seen.prefill();
                }
                for p in &visible {
                    if let Partial::Text(text) = p {
                        seen.push(text);
                    }
                }
                seen.finish();
                seen.has_content()
            } else {
                structured.visible()
            };
            return Attempt::Success(Output(vec![structured]));
        }
        state.visible_output = visible.iter().any(Partial::visible);
        return Attempt::Success(Output(data));
    };

    // `streaming_response`
    let mut response_data = String::new();
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let Some(read) = within(call.cancel, response.chunk()).await else {
            return Attempt::Cancelled;
        };
        let chunk = match read {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => {
                let message = network_message(&e, url);
                return network_error(provider, log, state, message, retry_count_transient);
            }
        };
        if state.response_raw.len() + chunk.len() > max_body_bytes {
            return Attempt::Raised(ResponseTooLarge(max_body_bytes).into());
        }
        state.response_raw.extend_from_slice(&chunk);
        let decoded = if provider.binary_stream() {
            provider.decode_chunk_bytes(&chunk)
        } else {
            carry.extend_from_slice(&chunk);
            let text = take_utf8(&mut carry);
            provider.decode_chunk(&text)
        };
        let partials = match decoded {
            Ok(p) => p,
            Err(e) => return Attempt::Raised(e),
        };
        let failure = provider.take_failure();
        let partials = match store_media(call, partials).await {
            Ok(p) => p,
            Err(e) => return Attempt::Raised(e),
        };
        for p in partials {
            state.output_started = true;
            state.read.push(&p);
            state.partials_raw.push_str(&p.to_s());
            if let Partial::Text(s) = &p {
                response_data.push_str(s);
            }
            let read = match (&p, xml.as_mut()) {
                (Partial::Text(text), Some(xml)) => {
                    let read = xml.push(text);
                    if xml.should_cancel() {
                        break;
                    }
                    read
                }
                _ => vec![p],
            };
            for p in read {
                handler.handle(p, state, &mut record_first_token, blk);
            }
        }
        if let Some(message) = failure {
            return Attempt::Failed {
                message,
                retry_status: None,
                retry_delay: None,
            };
        }
    }
    // `finish_streaming_response`
    if let Some(stripper) = handler.stripper.as_ref() {
        // Returned, but never shown as it comes.
        response_data.push_str(&stripper.finish());
        let visible = stripper.finish_visible();
        if let Some(xml) = xml.as_mut().filter(|_| !crate::ruby::is_blank(&visible)) {
            for p in xml.push(&visible) {
                handler.handle(p, state, &mut record_first_token, blk);
            }
        }
    }
    let mut last = xml
        .as_ref()
        .map(XmlToolProcessor::finish)
        .unwrap_or_default();
    last.extend(
        match store_media(call, provider.decode_chunk_finish()).await {
            Ok(p) => p,
            Err(e) => return Attempt::Raised(e),
        },
    );
    for p in last {
        handler.handle(p, state, &mut record_first_token, blk);
    }
    handler.finish(state, &mut record_first_token, blk);
    Attempt::Success(Output(vec![Partial::Text(response_data)]))
}

/// `FinalDestination::ResponseTooLarge`, which is not retried.
#[derive(Debug)]
struct ResponseTooLarge(usize);

impl std::fmt::Display for ResponseTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "response body exceeded {} bytes", self.0)
    }
}

impl std::error::Error for ResponseTooLarge {}

enum ReadError {
    Network(reqwest::Error),
    TooLarge(ResponseTooLarge),
}

/// A whole body of at most that many bytes.
async fn read_body(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>, ReadError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(ReadError::Network)? {
        if body.len() + chunk.len() > max {
            return Err(ReadError::TooLarge(ResponseTooLarge(max)));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// `build_structured_output(model_params)`
pub(super) fn structured_output(params: &Params) -> Option<Structured> {
    let properties = &params.get("response_format")?["json_schema"]["schema"]["properties"];
    let properties = properties.as_object().filter(|p| !p.is_empty())?;
    Some(Structured::new(StructuredOutput::new(properties)))
}

/// `streaming_partial_handler`: the hidden tags stripped, the structured
/// output filled, the first token's time and whether output was visible
/// noted, then the caller's block.
pub(super) struct Handler {
    stripper: Option<XmlTagStripper>,
    structured: Option<Structured>,
}

impl Handler {
    pub(super) fn new(stripper: Option<XmlTagStripper>, structured: Option<Structured>) -> Handler {
        Handler {
            stripper,
            structured,
        }
    }

    pub(super) fn handle(
        &mut self,
        mut p: Partial,
        state: &mut AttemptState,
        record_first_token: &mut impl FnMut(),
        blk: &mut (dyn FnMut(&Partial) + Send),
    ) {
        let first = !matches!(&p, Partial::Text(s) if s.is_empty());
        if let Partial::Text(text) = &mut p {
            if let Some(stripper) = self.stripper.as_mut().filter(|_| !text.is_empty()) {
                match stripper.push(text) {
                    Some(stripped) => *text = stripped,
                    None => return,
                }
            }
            if let Some(structured) = &self.structured {
                if !text.is_empty() {
                    structured.lock().push(text);
                }
                p = Partial::Structured(structured.clone());
            }
        }
        if first {
            record_first_token();
        }
        state.visible_output |= p.visible();
        blk(&p);
    }

    /// `finish_structured_output_streaming`: its end told, by an empty
    /// text when it was not JSON, which a reader then makes the best of.
    pub(super) fn finish(
        &mut self,
        state: &mut AttemptState,
        record_first_token: &mut impl FnMut(),
        blk: &mut (dyn FnMut(&Partial) + Send),
    ) {
        let Some(structured) = self.structured.clone() else {
            return;
        };
        let (content, broken) = {
            let mut output = structured.lock();
            output.finish();
            (output.has_content(), output.broken())
        };
        state.visible_output |= content;
        let last = if broken {
            Partial::Text(String::new())
        } else {
            Partial::Structured(structured)
        };
        self.handle(last, state, record_first_token, blk);
    }

    /// A whole answer's text in the structured output, when one was asked
    /// for: the call then answers with it.
    pub(super) fn collect(&mut self, partials: &[Partial]) -> Option<Partial> {
        let structured = self.structured.clone()?;
        {
            let mut output = structured.lock();
            for p in partials {
                if let Partial::Text(text) = p {
                    output.push(text);
                }
            }
            output.finish();
        }
        Some(Partial::Structured(structured))
    }
}

/// The files in an answer stored as the system user's uploads, their
/// markdown in their place (`inline_data_to_upload_markdown`); one that is
/// no valid upload is dropped.
async fn store_media(call: &Call<'_>, partials: Vec<Partial>) -> Result<Vec<Partial>, AppError> {
    let mut out = Vec::with_capacity(partials.len());
    for partial in partials {
        match partial {
            Partial::Media { mime_type, data } => {
                let markdown = upload_markdown(call, &mime_type, &data).await?;
                out.extend(markdown.map(|m| Partial::Text(format!("\n{m}\n"))));
            }
            Partial::Thoughts(parts) => {
                let mut texts = Vec::new();
                for part in parts {
                    match part {
                        Partial::Media { mime_type, data } => {
                            texts.extend(upload_markdown(call, &mime_type, &data).await?);
                        }
                        other => texts.push(other.to_s()),
                    }
                }
                let message = texts.join("\n\n");
                if !crate::ruby::is_blank(&message) {
                    out.push(Partial::Thinking(Thinking::new(
                        Some(message),
                        false,
                        Params::new(),
                    )));
                }
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

async fn upload_markdown(
    call: &Call<'_>,
    mime_type: &str,
    data: &str,
) -> Result<Option<String>, AppError> {
    // `Base64.decode64`: anything outside the alphabet skipped.
    let clean: String = data
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/'))
        .collect();
    let Ok(bytes) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(clean) else {
        return Ok(None);
    };
    let extension = match mime_type {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "bin",
    };
    let filename = format!("gemini-{}.{extension}", crate::auth::oauth2::random_hex(8));
    let urls = crate::url::Urls {
        config: call.cx.config,
        settings: call.cx.settings,
    };
    let store = crate::file_store::FileStore::for_site(call.cx.config, call.cx.settings)?;
    let mut conn = call.pool().acquire().await?;
    let outcome = crate::uploads::create(
        &mut conn,
        call.cx.settings,
        call.cx.i18n,
        &urls,
        &store,
        &crate::uploads::NewUpload {
            user_id: -1,
            staff: true,
            upload_type: "",
            filename: &filename,
            bytes: &bytes,
            pasted: false,
            for_private_message: false,
            for_export: false,
            for_theme: false,
            skip_validations: false,
            origin: None,
            for_gravatar: false,
        },
    )
    .await?;
    Ok(match outcome {
        crate::uploads::Outcome::Created(upload) => upload["short_url"]
            .as_str()
            .map(|url| format!("![image]({url})")),
        crate::uploads::Outcome::Invalid(_) => None,
    })
}

/// The chunk's text, a character cut at its end kept for the next.
fn take_utf8(carry: &mut Vec<u8>) -> String {
    match std::str::from_utf8(carry) {
        Ok(s) => {
            let s = s.to_string();
            carry.clear();
            s
        }
        Err(e) if e.error_len().is_none() => {
            let valid = e.valid_up_to();
            let s = String::from_utf8_lossy(&carry[..valid]).into_owned();
            carry.drain(..valid);
            s
        }
        Err(_) => String::from_utf8_lossy(&std::mem::take(carry)).into_owned(),
    }
}

/// A network error's message, as Net::HTTP words the common ones.
fn network_message(e: &reqwest::Error, url: &str) -> String {
    let (host, port) = reqwest::Url::parse(url)
        .ok()
        .map(|u| {
            (
                u.host_str().unwrap_or_default().to_string(),
                u.port_or_known_default().unwrap_or(0),
            )
        })
        .unwrap_or_default();
    if e.is_connect() {
        format!(
            "Failed to open TCP connection to {host}:{port} (Connection refused - connect(2) for \"{host}\" port {port})"
        )
    } else if e.is_timeout() {
        "Net::ReadTimeout".into()
    } else {
        e.to_string()
    }
}

/// `rescue *RETRIABLE_NETWORK_ERRORS`: retried unless output had
/// started, while the transient budget lasts.
fn network_error(
    provider: &dyn Provider,
    log: &mut AuditLog,
    state: &AttemptState,
    message: String,
    retry_count_transient: usize,
) -> Attempt {
    tracing::warn!(
        "{}: retryable network error: {message}",
        "DiscourseAi::Completions::Endpoints"
    );
    if generation_started(provider, log, state) {
        return Attempt::Failed {
            message,
            retry_status: None,
            retry_delay: None,
        };
    }
    let delay = TRANSIENT_ERROR_RETRY_DELAYS
        .get(retry_count_transient)
        .map(|d| d + retry_jitter());
    Attempt::Failed {
        message,
        retry_status: Some(NETWORK_ERROR_RETRY_STATUS),
        retry_delay: delay,
    }
}

/// `generation_started?`: output was decoded, or a 200 already counted
/// response tokens.
fn generation_started(provider: &dyn Provider, log: &mut AuditLog, state: &AttemptState) -> bool {
    if state.output_started {
        return true;
    }
    if log.response_status != Some(200) {
        return false;
    }
    provider.final_log_update(log);
    log.response_tokens.unwrap_or(0) > 0
}

/// `retry_jitter`
fn retry_jitter() -> f64 {
    rand::random::<f64>() * RETRY_JITTER_MAX_SECONDS
}

/// `retry_delay_for_response`: rate limits wait 2, 8 then 16 seconds,
/// transient errors half a second then one, each at least what the
/// provider asked for (Retry-After), with jitter, at most a minute.
fn retry_delay_for_response(
    status: i32,
    retry_after: Option<&str>,
    body_delay: Option<f64>,
    retry_count_429: usize,
    retry_count_transient: usize,
) -> Option<f64> {
    let base = if status == 429 {
        RATE_LIMIT_RETRY_DELAYS.get(retry_count_429)
    } else if status == 408 || status == 409 || (500..600).contains(&status) {
        TRANSIENT_ERROR_RETRY_DELAYS.get(retry_count_transient)
    } else {
        None
    }?;
    let asked = match (retry_after_delay(retry_after), body_delay) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let delay = match asked {
        Some(asked) => base.max(asked),
        None => *base,
    };
    Some((delay + retry_jitter()).min(MAX_RETRY_AFTER_SECONDS))
}

/// `retry_after_delay(header)`: seconds, or an HTTP date from now; none
/// when past.
fn retry_after_delay(header: Option<&str>) -> Option<f64> {
    let header = header.filter(|h| !crate::ruby::is_blank(h))?;
    let numeric = regex::Regex::new(r"\A\d+(\.\d+)?\z").ok()?;
    let delay = if numeric.is_match(header) {
        header.parse::<f64>().ok()?
    } else {
        let at = chrono::DateTime::parse_from_rfc2822(header).ok()?;
        (at.timestamp_millis() - chrono::Utc::now().timestamp_millis()) as f64 / 1000.0
    };
    if delay <= 0.0 {
        return None;
    }
    Some(delay.min(MAX_RETRY_AFTER_SECONDS))
}

/// `persist_completion_log!`: the log's last details and row, the usage
/// stat, the quota usage and the credits.
#[allow(clippy::too_many_arguments)]
pub(super) async fn persist_completion_log(
    call: &Call<'_>,
    provider: &dyn Provider,
    log: &mut AuditLog,
    state: AttemptState,
    request_attempts: Option<Value>,
    success: bool,
    started_at: chrono::NaiveDateTime,
    started: Instant,
    ttft: Option<i64>,
) -> Result<(), AppError> {
    log.raw_response_payload = Some(String::from_utf8_lossy(&state.response_raw).into_owned());
    log.request_attempts = request_attempts;
    provider.final_log_update(log);
    // `update_completion_state`
    log.reasoning_tokens = provider.reasoning_tokens();
    log.stop_reason = provider
        .stop_reason()
        .map(|r| r.chars().take(50).collect::<String>())
        .filter(|r| !crate::ruby::is_blank(r));
    if success {
        log.completion_state = Some(if !state.visible_output {
            completion_state::EMPTY
        } else if provider.output_limit_reached() {
            completion_state::TRUNCATED
        } else {
            completion_state::COMPLETE
        });
    }
    if let Some(settling) = call.settling {
        settling.replace(state.read, success);
        settling.settle(log.response_tokens, success);
    }
    if log.response_tokens.is_none() {
        log.response_tokens = Some(call.tokenizer.size(&state.partials_raw) as i64);
    }
    if success && log.response_status.is_none() {
        log.response_status = Some(200);
    }
    let mut conn = call.pool().acquire().await?;
    log.estimated_cost = estimated_cost(
        &mut conn,
        call.model,
        log.request_tokens,
        log.response_tokens,
        log.cache_read_tokens,
        log.cache_write_tokens,
    )
    .await?;
    log.created_at = Some(started_at);
    log.updated_at = Some(crate::clock::now_naive());
    // `(Time.now - start_time) * 1000` into an integer column: truncated.
    log.duration_msecs = Some((started.elapsed().as_secs_f64() * 1000.0) as i64);
    log.time_to_first_token_msecs = ttft;
    let id = log.insert(&mut conn).await?;
    call.audit_log_id
        .store(id, std::sync::atomic::Ordering::SeqCst);
    if let Some(usage) = call.usage {
        usage.add(log, call.feature_name == Some("context_compression"));
    }
    log.record_request_stat(&mut conn, call.model).await?;
    quotas::log_usage(
        &mut conn,
        call.model,
        call.user_id,
        log.request_tokens,
        log.response_tokens,
        log.cache_read_tokens,
        log.cache_write_tokens,
        log.estimated_cost.as_deref(),
    )
    .await?;
    quotas::deduct_credits(
        &mut conn,
        call.model,
        call.feature_name,
        log.request_tokens,
        log.response_tokens,
    )
    .await?;
    Ok(())
}

/// `track_failures(call_status)`: a saved model's failures in a row,
/// counted for an hour; the fifth raises the ai_llm_status problem.
pub(super) async fn track_failures(call: &Call<'_>, success: bool) -> Result<(), AppError> {
    let model = call.model;
    if model.seeded() || model.id == 0 {
        return Ok(());
    }
    let key = format!("ai_llm_status_fast_fail:{}", model.id);
    let mut conn = call.pool().acquire().await?;
    if success {
        crate::owned_schema::cached_del(&mut conn, &key).await?;
        return Ok(());
    }
    let failures = crate::owned_schema::cached_incr(&mut conn, &key, FAIL_TTL_SECONDS).await?;
    if failures < FAIL_THRESHOLD {
        return Ok(());
    }
    crate::plugins::ai::problem_checks::fast_track(
        &mut conn,
        model,
        failures,
        FAIL_TTL_SECONDS / 3600,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delays_follow_the_status() {
        let d = retry_delay_for_response(429, None, None, 0, 0).unwrap();
        assert!((2.0..3.0).contains(&d));
        let d = retry_delay_for_response(429, Some("30"), None, 0, 0).unwrap();
        assert!((30.0..31.0).contains(&d));
        let d = retry_delay_for_response(503, None, None, 0, 1).unwrap();
        assert!((1.0..2.0).contains(&d));
        assert!(retry_delay_for_response(503, None, None, 0, 2).is_none());
        assert!(retry_delay_for_response(429, None, None, 3, 0).is_none());
        assert!(retry_delay_for_response(400, None, None, 0, 0).is_none());
        let d = retry_delay_for_response(429, Some("600"), None, 2, 0).unwrap();
        assert_eq!(d, 60.0);
    }

    #[test]
    fn utf8_cut_across_chunks_waits_for_the_rest() {
        let bytes = "é".as_bytes();
        let mut carry = vec![b'a', bytes[0]];
        assert_eq!(take_utf8(&mut carry), "a");
        carry.push(bytes[1]);
        assert_eq!(take_utf8(&mut carry), "é");
    }
}
