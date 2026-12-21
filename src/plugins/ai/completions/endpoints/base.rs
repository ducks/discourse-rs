//! `DiscourseAi::Completions::Endpoints::Base` (endpoints/base.rb): the
//! request every provider endpoint makes, retried when the provider is
//! rate limited (429) or briefly failing (408, 409, 5xx, network errors),
//! each call recorded as an AiApiAuditLog row (with the attempts when it
//! was retried, its tokens, cost, timing and completion state), an
//! AiApiRequestStat, the user's quota usage and a seeded model's credits;
//! a saved model's failures counted toward the "LLM failing" admin
//! problem.
//!
//! Not ported here: the XML tool processor and tag stripper (tools come
//! with the AI bot), structured output (`response_format`), execution
//! contexts and their loggers, and `LlmMetric`, which reports
//! to Prometheus only where discourse-prometheus runs.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::PgPool;

use super::super::cancel_manager::{CancelManager, within};
use super::super::dialects::Dialect;
use super::super::partials::{Output, Partial};
use super::super::{CompletionFailed, Cx};
use super::{Params, Provider, provider_model_params};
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
    let translated = dialect.translate();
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
        dialect.native_tool_support(),
        streaming,
    )?;
    let request_body = serde_json::to_string(&payload)?;
    let mut log = AuditLog {
        provider_id: provider.provider_id(),
        user_id: call.user_id,
        raw_request_payload: request_body.clone(),
        request_tokens: Some(provider.prompt_size(&translated) as i64),
        feature_name: call.feature_name.map(str::to_string),
        llm_id: (call.model.id != 0).then_some(call.model.id),
        language_model: call.model.name.clone(),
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
    let status = response.status().as_u16() as i32;
    log.response_status = Some(status);
    if status != 200 {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let Some(read) = within(call.cancel, response.bytes()).await else {
            return Attempt::Cancelled;
        };
        let body = match read {
            Ok(b) => b.to_vec(),
            Err(e) => {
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

    let Some(blk) = partial else {
        // `non_streaming_response`
        let Some(read) = within(call.cancel, response.bytes()).await else {
            return Attempt::Cancelled;
        };
        let raw = match read {
            Ok(b) => b.to_vec(),
            Err(e) => {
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
        for p in &data {
            state.partials_raw.push_str(&p.to_s());
        }
        data.retain(|p| !matches!(p, Partial::Text(s) if crate::ruby::is_blank(s)));
        state.visible_output = data.iter().any(Partial::visible);
        record_first_token();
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
        for p in partials {
            state.output_started = true;
            state.partials_raw.push_str(&p.to_s());
            if let Partial::Text(s) = &p {
                response_data.push_str(s);
            }
            handle_partial(&p, state, &mut record_first_token, blk);
        }
        if let Some(message) = failure {
            return Attempt::Failed {
                message,
                retry_status: None,
                retry_delay: None,
            };
        }
    }
    for p in provider.decode_chunk_finish() {
        handle_partial(&p, state, &mut record_first_token, blk);
    }
    Attempt::Success(Output(vec![Partial::Text(response_data)]))
}

/// `streaming_partial_handler`: the first token's time, whether output
/// was visible, then the caller's block.
fn handle_partial(
    p: &Partial,
    state: &mut AttemptState,
    record_first_token: &mut impl FnMut(),
    blk: &mut (dyn FnMut(&Partial) + Send),
) {
    if !matches!(p, Partial::Text(s) if s.is_empty()) {
        record_first_token();
    }
    state.visible_output |= p.visible();
    blk(p);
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
    log.insert(&mut conn).await?;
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
