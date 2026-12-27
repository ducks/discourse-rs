//! discourse-ai's completions through its endpoints
//! (spec/lib/completions/endpoints/*_spec.rb and endpoint_compliance.rb's
//! shared examples), against a provider stub on loopback: what the write
//! cases cannot see (the request's headers and Bedrock's signature,
//! Vertex AI's machine token, a rate limit's Retry-After, a model that
//! does not stream, a cancel mid-stream and a deadline, the quota and
//! credit rows of a saved model, the failure count and its fast-tracked
//! problem).

use crate::common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use common::{TestDb, config, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use discourse_rs::plugins::ai::completions::{Cx, GenerateOptions, Llm, Partial, Prompt};
use discourse_rs::plugins::ai::llm_model::LlmModel;
use discourse_rs::site_settings::SiteSettings;
use serde_json::{Value, json};

/// What the stub answers, in turn (the last one again once they run
/// out), and the requests it saw.
/// A status, headers and body.
type Answer = (u16, Vec<(String, String)>, Vec<u8>);
/// The same, borrowed, as a test writes it.
type Canned<'a> = (u16, &'a [(&'a str, &'a str)], &'a str);

#[derive(Default)]
struct Stub {
    answers: Vec<Answer>,
    seen: Vec<(HeaderMap, String)>,
    /// The requests' methods and targets.
    targets: Vec<String>,
}

type Shared = Arc<Mutex<Stub>>;

async fn answer(
    State(stub): State<Shared>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let mut stub = stub.lock().unwrap();
    stub.targets.push(format!("{method} {uri}"));
    stub.seen
        .push((headers, String::from_utf8_lossy(&body).into_owned()));
    let (status, headers, body) = if stub.answers.len() > 1 {
        stub.answers.remove(0)
    } else {
        stub.answers[0].clone()
    };
    let mut response =
        axum::response::Response::builder().status(StatusCode::from_u16(status).unwrap());
    for (k, v) in headers {
        response = response.header(k, v);
    }
    response.body(axum::body::Body::from(body)).unwrap()
}

async fn set(state: &AppState, name: &str, value: &str) {
    let data_type = state.site_setting_defs.get(name).unwrap().data_type as i32;
    common::set_setting(&state.pool, name, data_type, value).await;
}

/// A site with the plugin on, the stub's address allowed, and the stub.
async fn site(db: &TestDb) -> (AppState, Shared, String) {
    let shared: Shared = Arc::default();
    let app = Router::new()
        .fallback(axum::routing::any(answer))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let state = state(db.pool.clone(), config(RailsEnv::Development, &[])).await;
    set(&state, "discourse_ai_enabled", "t").await;
    set(&state, "allowed_internal_hosts", "127.0.0.1").await;
    (state, shared, base)
}

fn reply(stub: &Shared, answers: Vec<Canned<'_>>) {
    let mut s = stub.lock().unwrap();
    s.answers = answers
        .into_iter()
        .map(|(status, headers, body)| {
            (
                status,
                headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                body.as_bytes().to_vec(),
            )
        })
        .collect();
    s.seen.clear();
    s.targets.clear();
}

/// A saved model.
async fn model(
    state: &AppState,
    id: i64,
    provider: &str,
    name: &str,
    url: &str,
    params: Value,
) -> LlmModel {
    let tokenizer = if provider == "anthropic" {
        "DiscourseAi::Tokenizer::AnthropicTokenizer"
    } else {
        "DiscourseAi::Tokenizer::OpenAiTokenizer"
    };
    sqlx::query(
        "INSERT INTO llm_models (id, display_name, name, provider, tokenizer, max_prompt_tokens, \
         url, api_key, provider_params, vision_enabled, created_at, updated_at) \
         VALUES ($1, $3, $3, $2, $4, $7, $5, 'the-key', $6, FALSE, now(), now())",
    )
    .bind(id)
    .bind(provider)
    .bind(name)
    .bind(tokenizer)
    .bind(url)
    .bind(params)
    // Claude's window less the output it reserves (64k for an unknown
    // ceiling) must leave room for the prompt.
    .bind(if provider == "anthropic" {
        200_000
    } else {
        16_000
    })
    .execute(&state.pool)
    .await
    .unwrap();
    let mut conn = state.pool.acquire().await.unwrap();
    LlmModel::find(&mut conn, id).await.unwrap().unwrap()
}

async fn generate(
    state: &AppState,
    model: &LlmModel,
    user_id: Option<i64>,
    stream: bool,
) -> Result<Result<String, String>, discourse_rs::AppError> {
    let mut conn = state.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals)
        .await
        .unwrap();
    drop(conn);
    let cx = Cx {
        pool: &state.pool,
        config: &state.config,
        settings: &settings,
        i18n: &state.i18n,
    };
    let llm = Llm::proxy(model, RailsEnv::Development).unwrap();
    let opts = GenerateOptions {
        user_id,
        feature_name: Some("summarize"),
        ..Default::default()
    };
    let prompt = Prompt::from_text("How much is 1 + 1?");
    let mut streamed = Vec::new();
    let mut collect = |p: &Partial| streamed.push(p.to_s());
    let result = if stream {
        llm.generate(&cx, &prompt, &opts, Some(&mut collect))
            .await?
    } else {
        llm.generate(&cx, &prompt, &opts, None).await?
    };
    Ok(match result {
        Ok(output) if stream => Ok(streamed.concat() + "|" + &output.text()),
        Ok(output) => Ok(output.text()),
        Err(e) => Err(e.0),
    })
}

const OPEN_AI_OK: &str = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"2"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":3}}"#;

async fn audit_logs(state: &AppState) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('llm_id', llm_id, 'user_id', user_id, 'status', response_status, \
           'attempts', request_attempts, 'request_tokens', request_tokens, \
           'response_tokens', response_tokens, 'feature', feature_name) \
         FROM ai_api_audit_logs ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn open_ai_sends_its_key_and_organization_and_counts_the_quota() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let m = model(
        &state,
        900,
        "open_ai",
        "gpt-4.1",
        &format!("{base}/v1/chat/completions"),
        json!({"organization": "Acme"}),
    )
    .await;
    // A quota on a group the admin (user 1) is in.
    let group: i32 =
        sqlx::query_scalar("SELECT group_id FROM group_users WHERE user_id = 1 LIMIT 1")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO llm_quotas (group_id, llm_model_id, max_tokens, duration_seconds, created_at, updated_at) \
         VALUES ($1, 900, 1000, 86400, now(), now())",
    )
    .bind(i64::from(group))
    .execute(&state.pool)
    .await
    .unwrap();
    reply(
        &stub,
        vec![(200, &[("Content-Type", "application/json")], OPEN_AI_OK)],
    );
    assert_eq!(
        generate(&state, &m, Some(1), false).await.unwrap(),
        Ok("2".into())
    );
    let (headers, body) = stub.lock().unwrap().seen[0].clone();
    assert_eq!(headers["authorization"], "Bearer the-key");
    assert_eq!(headers["openai-organization"], "Acme");
    assert_eq!(headers["content-type"], "application/json");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["model"], "gpt-4.1");
    let usage: (i32, i32, i32) = sqlx::query_as(
        "SELECT usages, input_tokens_used, output_tokens_used FROM llm_quota_usages WHERE user_id = 1",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(usage, (1, 10, 3));
    let logs = audit_logs(&state).await;
    assert_eq!(logs[0]["llm_id"], 900);
    assert_eq!(logs[0]["feature"], "summarize");
    let stats: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ai_api_request_stats WHERE llm_id = 900")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(stats, 1);
}

#[tokio::test]
async fn anthropic_sends_its_version_and_key() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let m = model(
        &state,
        901,
        "anthropic",
        "claude-sonnet-4-5",
        &format!("{base}/v1/messages"),
        json!({}),
    )
    .await;
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"content":[{"type":"text","text":"2"}],"stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":1}}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let (headers, body) = stub.lock().unwrap().seen[0].clone();
    assert_eq!(headers["x-api-key"], "the-key");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["max_tokens"], 64000);
    assert_eq!(body["system"], "You are a helpful bot");
}

#[tokio::test]
async fn a_rate_limit_is_retried_after_the_wait() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let m = model(
        &state,
        902,
        "open_ai",
        "gpt-4.1",
        &format!("{base}/v1/chat/completions"),
        json!({}),
    )
    .await;
    reply(
        &stub,
        vec![
            (429, &[("Retry-After", "1")], "slow down"),
            (200, &[("Content-Type", "application/json")], OPEN_AI_OK),
        ],
    );
    let started = std::time::Instant::now();
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    // RATE_LIMIT_RETRY_DELAYS' first wait (2 s, more than Retry-After)
    // and up to a second of jitter.
    assert!(started.elapsed() >= std::time::Duration::from_secs(2));
    assert_eq!(stub.lock().unwrap().seen.len(), 2);
    let logs = audit_logs(&state).await;
    assert_eq!(logs.len(), 1);
    let attempts = logs[0]["attempts"].as_array().unwrap();
    assert_eq!(attempts[0], json!({"status": 429, "delay_ms": 0}));
    assert_eq!(attempts[1]["status"], 200);
    assert!((2000..=3000).contains(&attempts[1]["delay_ms"].as_i64().unwrap()));
}

#[tokio::test]
async fn a_model_that_does_not_stream_has_its_answer_replayed() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let m = model(
        &state,
        903,
        "open_ai",
        "gpt-4.1",
        &format!("{base}/v1/chat/completions"),
        json!({"disable_streaming": true}),
    )
    .await;
    reply(
        &stub,
        vec![(200, &[("Content-Type", "application/json")], OPEN_AI_OK)],
    );
    assert_eq!(
        generate(&state, &m, None, true).await.unwrap(),
        Ok("2|2".into())
    );
    let body: Value = serde_json::from_str(&stub.lock().unwrap().seen[0].1).unwrap();
    assert!(body.get("stream").is_none());
}

#[tokio::test]
async fn a_failing_saved_model_is_counted_until_it_answers() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let m = model(
        &state,
        904,
        "open_ai",
        "gpt-4.1",
        &format!("{base}/v1/chat/completions"),
        json!({}),
    )
    .await;
    reply(&stub, vec![(400, &[], "bad")]);
    for _ in 0..4 {
        assert_eq!(
            generate(&state, &m, None, false).await.unwrap(),
            Err("bad".into())
        );
    }
    let count = |state: &AppState| {
        let pool = state.pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT value FROM discourse_rs.cached_values WHERE key = 'ai_llm_status_fast_fail:904'",
            )
            .fetch_optional(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(count(&state).await.as_deref(), Some("4"));
    // The fifth raises the admin problem at once (fast_track_problem!).
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Err("bad".into())
    );
    let notice: Value = sqlx::query_scalar(
        "SELECT details::jsonb FROM admin_notices WHERE identifier = 'ai_llm_status'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(
        notice,
        json!({"target": "904", "model_name": "gpt-4.1", "failed_calls": 5, "total_calls": 5, "count": 1})
    );
    let tracker: (i32, Option<chrono::NaiveDateTime>) = sqlx::query_as(
        "SELECT blips, next_run_at FROM problem_check_trackers WHERE identifier = 'ai_llm_status' AND target = '904'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(tracker, (1, None));
    reply(
        &stub,
        vec![(200, &[("Content-Type", "application/json")], OPEN_AI_OK)],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    assert_eq!(count(&state).await, None);
}

#[tokio::test]
async fn a_seeded_model_spends_its_daily_credits() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let m = model(
        &state,
        -905,
        "open_ai",
        "gpt-4.1",
        &format!("{base}/v1/chat/completions"),
        json!({}),
    )
    .await;
    sqlx::query(
        "INSERT INTO llm_credit_allocations (llm_model_id, daily_credits, soft_limit_percentage, created_at, updated_at) \
         VALUES (-905, 20, 80, now(), now())",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO llm_feature_credit_costs (llm_model_id, feature_name, credits_per_token, created_at, updated_at) \
         VALUES (-905, 'summarize', 1.5, now(), now())",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    reply(
        &stub,
        vec![(200, &[("Content-Type", "application/json")], OPEN_AI_OK)],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let used: i64 = sqlx::query_scalar(
        "SELECT credits_used FROM llm_credit_daily_usages WHERE llm_model_id = -905",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    // (10 + 3) tokens at 1.5 credits, rounded up.
    assert_eq!(used, 20);
    // The day's 20 credits are spent: refused before the request.
    let refused = generate(&state, &m, None, false).await;
    assert!(refused.is_err_and(|e| e.to_string() == "Credit limit exceeded"));
    assert_eq!(stub.lock().unwrap().seen.len(), 1);
}

/// A site whose fixed provider hosts (Bedrock's, Vertex AI's, the
/// metadata server) are reached on the stub (`Config::auth_provider_hosts`).
async fn site_mapped(db: &TestDb, hosts: &[&str]) -> (AppState, Shared, String) {
    let shared: Shared = Arc::default();
    let app = Router::new()
        .fallback(axum::routing::any(answer))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = config(RailsEnv::Development, &[]);
    config.auth_provider_hosts = hosts
        .iter()
        .map(|h| (h.to_string(), base.clone()))
        .collect();
    let state = state(db.pool.clone(), config).await;
    set(&state, "discourse_ai_enabled", "t").await;
    set(&state, "allowed_internal_hosts", "127.0.0.1").await;
    (state, shared, base)
}

/// A saved model, every column given.
#[allow(clippy::too_many_arguments)]
async fn model_with(
    state: &AppState,
    id: i64,
    provider: &str,
    name: &str,
    url: Option<&str>,
    api_key: Option<&str>,
    tokenizer: &str,
    params: Value,
) -> LlmModel {
    sqlx::query(
        "INSERT INTO llm_models (id, display_name, name, provider, tokenizer, max_prompt_tokens, \
         url, api_key, provider_params, vision_enabled, created_at, updated_at) \
         VALUES ($1, $3, $3, $2, $4, 100000, $5, $6, $7, FALSE, now(), now())",
    )
    .bind(id)
    .bind(provider)
    .bind(name)
    .bind(tokenizer)
    .bind(url)
    .bind(api_key)
    .bind(params)
    .execute(&state.pool)
    .await
    .unwrap();
    let mut conn = state.pool.acquire().await.unwrap();
    LlmModel::find(&mut conn, id).await.unwrap().unwrap()
}

const OPEN_AI_TOKENIZER: &str = "DiscourseAi::Tokenizer::OpenAiTokenizer";

#[tokio::test]
async fn bedrock_signs_its_request_and_reads_event_frames() {
    let db = TestDb::new().await;
    let (state, stub, _) =
        site_mapped(&db, &["https://bedrock-runtime.us-east-1.amazonaws.com"]).await;
    let m = model_with(
        &state,
        910,
        "aws_bedrock",
        "claude-sonnet-4-5",
        None,
        Some("secret-key"),
        "DiscourseAi::Tokenizer::AnthropicTokenizer",
        json!({"access_key_id": "AKIDEXAMPLE", "region": "us-east-1"}),
    )
    .await;
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"id":"m","type":"message","role":"assistant","content":[{"type":"text","text":"2"}],"stop_reason":"end_turn","usage":{"input_tokens":19,"output_tokens":1}}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let (headers, body) = stub.lock().unwrap().seen[0].clone();
    assert_eq!(
        stub.lock().unwrap().targets[0],
        "POST /model/anthropic.claude-sonnet-4-5-20250929-v1:0/invoke"
    );
    let auth = headers["authorization"].to_str().unwrap();
    let date = headers["x-amz-date"].to_str().unwrap();
    assert!(auth.starts_with(&format!(
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/{}/us-east-1/bedrock/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=",
        &date[..8]
    )));
    use sha2::Digest as _;
    let digest: String = sha2::Sha256::digest(body.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(headers["x-amz-content-sha256"], digest.as_str());
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["anthropic_version"], "bedrock-2023-05-31");
    assert!(body.get("model").is_none());

    // The stream: AWS event stream frames, Claude's events inside.
    let frames = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("parity/writes/files/bedrock_claude_stream.bin"),
    )
    .unwrap();
    {
        let mut s = stub.lock().unwrap();
        s.answers = vec![(
            200,
            vec![(
                "Content-Type".into(),
                "application/vnd.amazon.eventstream".into(),
            )],
            frames,
        )];
        s.targets.clear();
    }
    assert_eq!(
        generate(&state, &m, None, true).await.unwrap(),
        Ok("1 + 1 = 2|1 + 1 = 2".into())
    );
    assert!(stub.lock().unwrap().targets[0].ends_with("/invoke-with-response-stream"));
    let raw: String = sqlx::query_scalar(
        "SELECT raw_response_payload FROM ai_api_audit_logs ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert!(raw.starts_with("{\"type\":\"message_start\""));
    assert_eq!(raw.lines().count(), 7);
}

#[tokio::test]
async fn vertex_takes_the_machine_token_without_a_key() {
    let db = TestDb::new().await;
    let (state, stub, _) = site_mapped(
        &db,
        &[
            "http://metadata.google.internal",
            "https://us-central1-aiplatform.googleapis.com",
        ],
    )
    .await;
    let m = model_with(
        &state,
        911,
        "google_vertex_ai",
        "google/gemini-2.5-flash",
        None,
        None,
        OPEN_AI_TOKENIZER,
        json!({"project_id": "my-project-1", "region": "us-central1"}),
    )
    .await;
    reply(
        &stub,
        vec![
            (
                200,
                &[("Content-Type", "application/json")],
                r#"{"access_token":"ya29.machine","expires_in":3599,"token_type":"Bearer"}"#,
            ),
            (
                200,
                &[("Content-Type", "application/json")],
                r#"{"candidates":[{"content":{"parts":[{"text":"2"}],"role":"model"},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":1}}"#,
            ),
        ],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let s = stub.lock().unwrap();
    assert_eq!(
        s.targets[0],
        "GET /computeMetadata/v1/instance/service-accounts/default/token"
    );
    assert_eq!(s.seen[0].0["metadata-flavor"], "Google");
    assert_eq!(
        s.targets[1],
        "POST /v1/projects/my-project-1/locations/us-central1/publishers/google/models/gemini-2.5-flash:generateContent"
    );
    assert_eq!(s.seen[1].0["authorization"], "Bearer ya29.machine");
}

#[tokio::test]
async fn open_router_and_vllm_send_their_headers() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let router = model_with(
        &state,
        912,
        "open_router",
        "anthropic/claude-sonnet-4.5",
        Some(&format!("{base}/v1/chat/completions")),
        Some("sk-or"),
        OPEN_AI_TOKENIZER,
        json!({}),
    )
    .await;
    reply(
        &stub,
        vec![(200, &[("Content-Type", "application/json")], OPEN_AI_OK)],
    );
    assert_eq!(
        generate(&state, &router, None, false).await.unwrap(),
        Ok("2".into())
    );
    let headers = stub.lock().unwrap().seen[0].0.clone();
    assert_eq!(headers["authorization"], "Bearer sk-or");
    assert_eq!(headers["x-title"], "Discourse AI");
    assert_eq!(headers["http-referer"], "https://www.discourse.org/ai");

    // vLLM: the site as the Referer, a blank key no Authorization.
    let vllm = model_with(
        &state,
        913,
        "vllm",
        "Qwen/Qwen3-8B",
        Some(&format!("{base}/v1/chat/completions")),
        Some(""),
        OPEN_AI_TOKENIZER,
        json!({}),
    )
    .await;
    reply(
        &stub,
        vec![(200, &[("Content-Type", "application/json")], OPEN_AI_OK)],
    );
    assert_eq!(
        generate(&state, &vllm, None, false).await.unwrap(),
        Ok("2".into())
    );
    let headers = stub.lock().unwrap().seen[0].0.clone();
    assert!(headers.get("authorization").is_none());
    assert!(headers["referer"].to_str().unwrap().starts_with("http"));
    // No key at all: Rails falls back to a setting the plugin no longer
    // has, and raises.
    let keyless = model_with(
        &state,
        917,
        "vllm",
        "Qwen/Qwen3-8B",
        Some(&format!("{base}/v1/chat/completions")),
        None,
        OPEN_AI_TOKENIZER,
        json!({}),
    )
    .await;
    let err = generate(&state, &keyless, None, false).await.unwrap_err();
    assert!(err.is_unsupported());
}

#[tokio::test]
async fn a_tokenizer_not_vendored_is_named() {
    let db = TestDb::new().await;
    let (state, _stub, base) = site(&db).await;
    let m = model_with(
        &state,
        914,
        "google",
        "gemini-2.5-flash",
        Some(&format!("{base}/v1beta/models/gemini-2.5-flash")),
        Some("AIza"),
        "DiscourseAi::Tokenizer::GeminiTokenizer",
        json!({}),
    )
    .await;
    let err = generate(&state, &m, None, false).await.unwrap_err();
    assert!(err.is_unsupported());
    assert!(err.to_string().contains("GeminiTokenizer"), "{err}");
}

/// A provider that streams its first chunk and then nothing more.
async fn stalling_stub(first: &'static str) -> String {
    use futures_util::StreamExt as _;
    let app = Router::new().fallback(axum::routing::any(move || async move {
        let stream = futures_util::stream::once(async move {
            Ok::<_, std::convert::Infallible>(Bytes::from_static(first.as_bytes()))
        })
        .chain(futures_util::stream::pending());
        axum::response::Response::builder()
            .status(200)
            .header("Content-Type", "text/event-stream")
            .body(axum::body::Body::from_stream(stream))
            .unwrap()
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// A streamed completion under a cancel manager: with a deadline, or
/// cancelled by the caller once output has come (None), as a user stopping
/// a reply cancels it.
async fn generate_until(
    state: &AppState,
    model: &LlmModel,
    deadline: Option<std::time::Duration>,
) -> (String, bool) {
    use discourse_rs::plugins::ai::completions::cancel_manager::CancelManager;
    let mut conn = state.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals)
        .await
        .unwrap();
    drop(conn);
    let cx = Cx {
        pool: &state.pool,
        config: &state.config,
        settings: &settings,
        i18n: &state.i18n,
    };
    let cancel = CancelManager::new(deadline);
    let opts = GenerateOptions {
        feature_name: Some("summarize"),
        cancel_manager: Some(&cancel),
        ..Default::default()
    };
    let llm = Llm::proxy(model, RailsEnv::Development).unwrap();
    let mut streamed = String::new();
    let stop = cancel.clone();
    let mut collect = |p: &Partial| {
        streamed.push_str(&p.to_s());
        if deadline.is_none() {
            stop.cancel();
        }
    };
    let result = llm
        .generate(
            &cx,
            &Prompt::from_text("How much is 1 + 1?"),
            &opts,
            Some(&mut collect),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_blank());
    (streamed, cancel.cancelled())
}

#[tokio::test]
async fn a_cancelled_stream_keeps_what_came_and_its_log() {
    let db = TestDb::new().await;
    let (state, _stub, _) = site(&db).await;
    let base =
        stalling_stub("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"1 + 1\"}}]}\n\n")
            .await;
    let m = model_with(
        &state,
        915,
        "open_ai",
        "gpt-4.1",
        Some(&format!("{base}/v1/chat/completions")),
        Some("sk"),
        OPEN_AI_TOKENIZER,
        json!({}),
    )
    .await;
    let (streamed, cancelled) = generate_until(&state, &m, None).await;
    assert_eq!(streamed, "1 + 1");
    assert!(cancelled);
    let log: (Option<i32>, Option<i32>, i32, String) = sqlx::query_as(
        "SELECT response_status, completion_state, response_tokens, raw_response_payload \
         FROM ai_api_audit_logs WHERE llm_id = 915",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    // A cancelled call is no failed one: no completion state, counted
    // output, and no failure toward the admin problem.
    assert_eq!(log.0, Some(200));
    assert_eq!(log.1, None);
    assert!(log.2 > 0);
    assert!(log.3.contains("1 + 1"));
    let failures: Option<String> = sqlx::query_scalar(
        "SELECT value FROM discourse_rs.cached_values WHERE key = 'ai_llm_status_fast_fail:915'",
    )
    .fetch_optional(&state.pool)
    .await
    .unwrap();
    assert_eq!(failures, None);
}

#[tokio::test]
async fn a_deadline_before_any_output_leaves_no_log() {
    let db = TestDb::new().await;
    let (state, _stub, _) = site(&db).await;
    // An SSE comment: no event, so no output.
    let base = stalling_stub(": keep-alive\n\n").await;
    let m = model_with(
        &state,
        916,
        "open_ai",
        "gpt-4.1",
        Some(&format!("{base}/v1/chat/completions")),
        Some("sk"),
        OPEN_AI_TOKENIZER,
        json!({}),
    )
    .await;
    let (streamed, cancelled) =
        generate_until(&state, &m, Some(std::time::Duration::from_millis(800))).await;
    assert_eq!(streamed, "");
    assert!(cancelled);
    let logs: i64 = sqlx::query_scalar("SELECT count(*) FROM ai_api_audit_logs WHERE llm_id = 916")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(logs, 0);
}

/// A site whose config the test adjusts, the given hosts mapped to the
/// stub.
async fn site_configured(
    db: &TestDb,
    hosts: &[&str],
    tweak: impl FnOnce(&mut discourse_rs::config::Config),
) -> (AppState, Shared, String) {
    let shared: Shared = Arc::default();
    let app = Router::new()
        .fallback(axum::routing::any(answer))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = config(RailsEnv::Development, &[]);
    config.auth_provider_hosts = hosts
        .iter()
        .map(|h| (h.to_string(), base.clone()))
        .collect();
    tweak(&mut config);
    let state = state(db.pool.clone(), config).await;
    set(&state, "discourse_ai_enabled", "t").await;
    set(&state, "allowed_internal_hosts", "127.0.0.1").await;
    (state, shared, base)
}

fn reply_bytes(stub: &Shared, status: u16, content_type: &str, body: Vec<u8>) {
    let mut s = stub.lock().unwrap();
    s.answers = vec![(
        status,
        vec![("Content-Type".into(), content_type.into())],
        body,
    )];
    s.seen.clear();
    s.targets.clear();
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("parity/writes/files")
            .join(name),
    )
    .unwrap()
}

async fn last_log(state: &AppState) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('provider', provider_id, 'status', response_status, \
           'request_tokens', request_tokens, 'response_tokens', response_tokens, \
           'reasoning_tokens', reasoning_tokens, 'stop_reason', stop_reason, \
           'request', raw_request_payload, 'response', raw_response_payload, \
           'attempts', request_attempts) \
         FROM ai_api_audit_logs ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_responses_api_sends_input_and_reads_output_items() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let m = model_with(
        &state,
        920,
        "open_ai",
        "gpt-5-mini",
        Some(&format!("{base}/v1/responses")),
        Some("sk"),
        OPEN_AI_TOKENIZER,
        json!({"reasoning_effort": "low", "reasoning_mode": "standard"}),
    )
    .await;
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"id":"resp_1","status":"completed","output":[{"type":"reasoning","id":"rs_1","summary":[]},{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"2"}]}],"usage":{"input_tokens":20,"output_tokens":5,"input_tokens_details":{"cached_tokens":4},"output_tokens_details":{"reasoning_tokens":3}}}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let (headers, body) = stub.lock().unwrap().seen[0].clone();
    assert_eq!(headers["authorization"], "Bearer sk");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["input"],
        json!([
            {"role": "developer", "content": "You are a helpful bot"},
            {"role": "user", "content": [{"type": "input_text", "text": "How much is 1 + 1?"}]}
        ])
    );
    assert_eq!(
        body["reasoning"],
        json!({"summary": "auto", "effort": "low", "mode": "standard"})
    );
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert!(body.get("messages").is_none());
    assert!(body.get("max_output_tokens").is_none());
    assert!(body.get("max_completion_tokens").is_none());
    let log = last_log(&state).await;
    assert_eq!(log["request_tokens"], 16);
    assert_eq!(log["response_tokens"], 5);
    assert_eq!(log["reasoning_tokens"], 3);
    assert_eq!(log["stop_reason"], "completed");

    let events = [
        r#"{"type":"response.created","response":{"id":"resp_2","status":"in_progress"}}"#,
        r#"{"type":"response.output_text.delta","item_id":"msg_1","delta":"1 + 1"}"#,
        r#"{"type":"response.output_text.delta","item_id":"msg_1","delta":" = 2"}"#,
        r#"{"type":"response.completed","response":{"id":"resp_2","status":"completed","usage":{"input_tokens":21,"output_tokens":6}}}"#,
    ];
    let sse: String = events
        .iter()
        .map(|e| {
            let kind: Value = serde_json::from_str(e).unwrap();
            format!("event: {}\ndata: {e}\n\n", kind["type"].as_str().unwrap())
        })
        .collect();
    reply_bytes(&stub, 200, "text/event-stream", sse.into_bytes());
    assert_eq!(
        generate(&state, &m, None, true).await.unwrap(),
        Ok("1 + 1 = 2|1 + 1 = 2".into())
    );
    let body: Value = serde_json::from_str(&stub.lock().unwrap().seen[0].1).unwrap();
    assert_eq!(body["stream"], true);
    assert!(body.get("stream_options").is_none());
    let log = last_log(&state).await;
    assert_eq!(log["request_tokens"], 21);
    assert_eq!(log["response_tokens"], 6);
}

fn srv(priority: u16, weight: u16, target: &str) -> discourse_rs::plugins::ai::dns_srv::SrvRecord {
    discourse_rs::plugins::ai::dns_srv::SrvRecord {
        priority,
        weight,
        port: 443,
        target: target.into(),
    }
}

#[tokio::test]
async fn an_srv_url_reaches_the_elected_healthy_server() {
    let db = TestDb::new().await;
    let (state, stub, _) =
        site_configured(&db, &["https://a.llm.test", "https://b.llm.test"], |c| {
            c.dns_srv_records = vec![(
                "_vllm._tcp.llm.test".into(),
                vec![
                    srv(1, 5, "a.llm.test"),
                    srv(1, 5, "b.llm.test"),
                    srv(9, 5, "c.llm.test"),
                ],
            )]
        })
        .await;
    let m = model_with(
        &state,
        921,
        "open_ai",
        "gpt-4.1",
        Some("srv://_vllm._tcp.llm.test"),
        Some("sk"),
        OPEN_AI_TOKENIZER,
        json!({}),
    )
    .await;
    reply(
        &stub,
        vec![
            (200, &[("Content-Type", "text/plain")], "ok"),
            (200, &[("Content-Type", "application/json")], OPEN_AI_OK),
        ],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    assert_eq!(
        stub.lock().unwrap().targets,
        vec!["GET /health", "POST /v1/chat/completions"]
    );
    // The election is cached: no health check the second time.
    reply(
        &stub,
        vec![(200, &[("Content-Type", "application/json")], OPEN_AI_OK)],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    assert_eq!(
        stub.lock().unwrap().targets,
        vec!["POST /v1/chat/completions"]
    );
    // A domain without records: Rails' NoMethodError on nil, an error.
    let none = model_with(
        &state,
        922,
        "open_ai",
        "gpt-4.1",
        Some("srv://_none._tcp.llm.test/v1/chat/completions"),
        Some("sk"),
        OPEN_AI_TOKENIZER,
        json!({}),
    )
    .await;
    assert!(generate(&state, &none, None, false).await.is_err());
}

#[tokio::test]
async fn ollama_over_https_is_spoken_to_in_plain_http() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let port = base.rsplit(':').next().unwrap();
    let m = model_with(
        &state,
        923,
        "ollama",
        "llama3.2",
        Some(&format!("https://127.0.0.1:{port}/api/chat")),
        None,
        OPEN_AI_TOKENIZER,
        json!({}),
    )
    .await;
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"model":"llama3.2","message":{"role":"assistant","content":"2"},"done":true}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    assert_eq!(stub.lock().unwrap().targets, vec!["POST /api/chat"]);
}

#[tokio::test]
async fn a_large_vocabulary_is_read_from_the_tokenizers_directory() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    // The fixture directory has Llama 3's file (a tiny one of its format).
    let m = model_with(
        &state,
        924,
        "open_ai",
        "gpt-4.1",
        Some(&format!("{base}/v1/chat/completions")),
        Some("sk"),
        "DiscourseAi::Tokenizer::Llama3Tokenizer",
        json!({}),
    )
    .await;
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"2"},"finish_reason":"stop"}]}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    // No usage reported: the vocabulary counted both sides (its BOS each).
    let log = last_log(&state).await;
    assert_eq!(log["response_tokens"], 1);
    assert!(log["request_tokens"].as_i64().unwrap() > 1);
}

#[tokio::test]
async fn bedrock_nova_writes_its_payload_and_reads_its_events() {
    let db = TestDb::new().await;
    let (state, stub, _) =
        site_mapped(&db, &["https://bedrock-runtime.us-east-1.amazonaws.com"]).await;
    let m = model_with(
        &state,
        925,
        "aws_bedrock",
        "amazon.nova-lite-v1:0",
        None,
        Some("secret-key"),
        OPEN_AI_TOKENIZER,
        json!({"access_key_id": "AKIDEXAMPLE", "region": "us-east-1"}),
    )
    .await;
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"output":{"message":{"content":[{"text":"2"}],"role":"assistant"}},"stopReason":"end_turn","usage":{"inputTokens":14,"outputTokens":1,"totalTokens":15}}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let (headers, body) = stub.lock().unwrap().seen[0].clone();
    assert_eq!(
        stub.lock().unwrap().targets[0],
        "POST /model/amazon.nova-lite-v1:0/invoke"
    );
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .contains("/bedrock/aws4_request")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({
            "system": [{"text": "You are a helpful bot"}],
            "messages": [{"role": "user", "content": [{"text": "How much is 1 + 1?"}]}]
        })
    );
    let log = last_log(&state).await;
    assert_eq!(log["provider"], 2);
    assert_eq!(log["request_tokens"], 14);

    reply_bytes(
        &stub,
        200,
        "application/vnd.amazon.eventstream",
        fixture("bedrock_nova_stream.bin"),
    );
    assert_eq!(
        generate(&state, &m, None, true).await.unwrap(),
        Ok("1 + 1 = 2|1 + 1 = 2".into())
    );
    assert!(stub.lock().unwrap().targets[0].ends_with("/invoke-with-response-stream"));
    let log = last_log(&state).await;
    assert_eq!(log["response_tokens"], 8);
    assert_eq!(log["response"].as_str().unwrap().lines().count(), 6);
}

const STS_OK: &str = "<AssumeRoleResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\"><AssumeRoleResult><Credentials><AccessKeyId>ASIAROLE</AccessKeyId><SecretAccessKey>role-secret</SecretAccessKey><SessionToken>role-session-token</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials><AssumedRoleUser><AssumedRoleId>AROA:x</AssumedRoleId><Arn>arn:aws:sts::1:assumed-role/r/x</Arn></AssumedRoleUser></AssumeRoleResult></AssumeRoleResponse>";

#[tokio::test]
async fn a_bedrock_role_signs_with_the_credentials_sts_gives() {
    let db = TestDb::new().await;
    let (state, stub, _) = site_configured(
        &db,
        &[
            "https://sts.us-east-1.amazonaws.com",
            "https://bedrock-runtime.us-east-1.amazonaws.com",
        ],
        |c| {
            c.aws_environment = discourse_rs::plugins::ai::aws::AwsEnvironment::from_vars([
                ("AWS_ACCESS_KEY_ID", "AKIDENV"),
                ("AWS_SECRET_ACCESS_KEY", "env-secret"),
            ])
        },
    )
    .await;
    let m = model_with(
        &state,
        926,
        "aws_bedrock",
        "claude-sonnet-4-5",
        None,
        None,
        "DiscourseAi::Tokenizer::AnthropicTokenizer",
        json!({"role_arn": "arn:aws:iam::123456789012:role/bedrock-926", "region": "us-east-1"}),
    )
    .await;
    reply(
        &stub,
        vec![
            (200, &[("Content-Type", "text/xml")], STS_OK),
            (
                200,
                &[("Content-Type", "application/json")],
                r#"{"id":"m","type":"message","role":"assistant","content":[{"type":"text","text":"2"}],"stop_reason":"end_turn","usage":{"input_tokens":19,"output_tokens":1}}"#,
            ),
        ],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let s = stub.lock().unwrap().seen.clone();
    let targets = stub.lock().unwrap().targets.clone();
    assert_eq!(targets[0], "POST /");
    assert!(s[0].1.starts_with("Action=AssumeRole&RoleArn=arn%3Aaws%3Aiam%3A%3A123456789012%3Arole%2Fbedrock-926&RoleSessionName=discourse-bedrock-"));
    assert!(
        s[0].0["authorization"]
            .to_str()
            .unwrap()
            .contains("Credential=AKIDENV/")
    );
    assert!(
        s[0].0["authorization"]
            .to_str()
            .unwrap()
            .contains("/us-east-1/sts/aws4_request")
    );
    assert_eq!(s[1].0["x-amz-security-token"], "role-session-token");
    assert!(
        s[1].0["authorization"]
            .to_str()
            .unwrap()
            .contains("Credential=ASIAROLE/")
    );
    assert!(
        s[1].0["authorization"]
            .to_str()
            .unwrap()
            .contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token,")
    );
    // The role's credentials are kept until they near their expiry.
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"id":"m","type":"message","role":"assistant","content":[{"type":"text","text":"2"}],"stop_reason":"end_turn","usage":{"input_tokens":19,"output_tokens":1}}"#,
        )],
    );
    generate(&state, &m, None, false).await.unwrap().unwrap();
    assert_eq!(stub.lock().unwrap().targets.len(), 1);
}

#[tokio::test]
async fn a_bedrock_role_with_no_credentials_anywhere_raises_the_signers_error() {
    let db = TestDb::new().await;
    let (state, stub, _) = site_mapped(&db, &["https://sts.us-east-1.amazonaws.com"]).await;
    let m = model_with(
        &state,
        927,
        "aws_bedrock",
        "claude-sonnet-4-5",
        None,
        None,
        "DiscourseAi::Tokenizer::AnthropicTokenizer",
        json!({"role_arn": "arn:aws:iam::123456789012:role/r", "region": "us-east-1"}),
    )
    .await;
    reply(&stub, vec![(200, &[], "")]);
    let err = generate(&state, &m, None, false).await.unwrap_err();
    assert!(!err.is_unsupported());
    assert!(
        err.to_string().contains(
            "Aws::Errors::MissingCredentialsError: unable to sign request without credentials set"
        ),
        "{err}"
    );
    assert!(stub.lock().unwrap().targets.is_empty());
}

#[tokio::test]
async fn a_bedrock_role_is_assumed_with_ecs_container_credentials() {
    let db = TestDb::new().await;
    let (state, stub, _) = site_configured(
        &db,
        &[
            "http://169.254.170.2",
            "https://sts.us-east-1.amazonaws.com",
            "https://bedrock-runtime.us-east-1.amazonaws.com",
        ],
        |c| {
            c.aws_environment = discourse_rs::plugins::ai::aws::AwsEnvironment::from_vars([(
                "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
                "/v2/credentials/task",
            )])
        },
    )
    .await;
    let m = model_with(
        &state,
        931,
        "aws_bedrock",
        "claude-sonnet-4-5",
        None,
        None,
        "DiscourseAi::Tokenizer::AnthropicTokenizer",
        json!({"role_arn": "arn:aws:iam::123456789012:role/bedrock-931", "region": "us-east-1"}),
    )
    .await;
    reply(
        &stub,
        vec![
            (
                200,
                &[("Content-Type", "application/json")],
                r#"{"AccessKeyId":"ASIATASK","SecretAccessKey":"task-secret","Token":"task-token","Expiration":"2099-01-01T00:00:00Z"}"#,
            ),
            (200, &[("Content-Type", "text/xml")], STS_OK),
            (
                200,
                &[("Content-Type", "application/json")],
                r#"{"id":"m","type":"message","role":"assistant","content":[{"type":"text","text":"2"}],"stop_reason":"end_turn","usage":{"input_tokens":19,"output_tokens":1}}"#,
            ),
        ],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let s = stub.lock().unwrap().seen.clone();
    let targets = stub.lock().unwrap().targets.clone();
    assert_eq!(targets[0], "GET /v2/credentials/task");
    assert_eq!(targets[1], "POST /");
    assert!(
        s[1].0["authorization"]
            .to_str()
            .unwrap()
            .contains("Credential=ASIATASK/")
    );
    assert_eq!(s[1].0["x-amz-security-token"], "task-token");
    assert!(
        s[2].0["authorization"]
            .to_str()
            .unwrap()
            .contains("Credential=ASIAROLE/")
    );
}

#[tokio::test]
async fn a_keyless_converse_model_signs_with_the_shared_credentials_file() {
    let db = TestDb::new().await;
    let dir = std::env::temp_dir().join(format!("rs-converse-credentials-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("credentials");
    std::fs::write(
        &file,
        "[bedrock]\naws_access_key_id = AKIDFILE\naws_secret_access_key = file-secret\n",
    )
    .unwrap();
    let file = file.display().to_string();
    let (state, stub, _) = site_configured(
        &db,
        &["https://bedrock-runtime.us-east-1.amazonaws.com"],
        |c| {
            c.aws_environment = discourse_rs::plugins::ai::aws::AwsEnvironment::from_vars([
                ("AWS_SHARED_CREDENTIALS_FILE", file.as_str()),
                ("AWS_PROFILE", "bedrock"),
                ("AWS_EC2_METADATA_DISABLED", "true"),
            ])
        },
    )
    .await;
    let m = model_with(
        &state,
        932,
        "aws_bedrock_converse",
        "amazon.nova-lite-v1:0",
        None,
        None,
        OPEN_AI_TOKENIZER,
        json!({"region": "us-east-1"}),
    )
    .await;
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"output":{"message":{"content":[{"text":"2"}],"role":"assistant"}},"stopReason":"end_turn","usage":{"inputTokens":9,"outputTokens":1,"totalTokens":10}}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let (headers, _) = stub.lock().unwrap().seen[0].clone();
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("AWS4-HMAC-SHA256 Credential=AKIDFILE/")
    );
}

#[tokio::test]
async fn gemini_interactions_sends_its_steps_and_reads_them_back() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let m = model_with(
        &state,
        928,
        "gemini_interactions",
        "gemini-3-flash-preview",
        Some(&format!("{base}/v1beta/interactions")),
        Some("AIza"),
        OPEN_AI_TOKENIZER,
        json!({"thinking_level": "low"}),
    )
    .await;
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"id":"int_1","status":"completed","steps":[{"type":"thought","signature":"sig1"},{"type":"model_output","content":[{"type":"text","text":"2"}]}],"usage":{"total_input_tokens":12,"total_output_tokens":1,"total_thought_tokens":7}}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let (headers, body) = stub.lock().unwrap().seen[0].clone();
    assert_eq!(headers["x-goog-api-key"], "AIza");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({
            "store": false,
            "model": "gemini-3-flash-preview",
            "input": [{"type": "user_input", "content": [{"type": "text", "text": "How much is 1 + 1?"}]}],
            "system_instruction": "You are a helpful bot",
            "generation_config": {"thinking_level": "low"}
        })
    );
    let log = last_log(&state).await;
    assert_eq!(log["request_tokens"], 12);
    assert_eq!(log["response_tokens"], 8);
    assert_eq!(log["reasoning_tokens"], 7);

    let events = [
        r#"{"event_type":"interaction.start","interaction":{"id":"int_2","status":"in_progress"}}"#,
        r#"{"event_type":"step.start","index":0,"step":{"type":"model_output"}}"#,
        r#"{"event_type":"step.delta","index":0,"delta":{"type":"text","text":"1 + 1"}}"#,
        r#"{"event_type":"step.delta","index":0,"delta":{"type":"text","text":" = 2"}}"#,
        r#"{"event_type":"step.stop","index":0}"#,
        r#"{"event_type":"interaction.completed","interaction":{"id":"int_2","status":"completed","usage":{"total_input_tokens":12,"total_output_tokens":6}}}"#,
    ];
    let sse: String = events
        .iter()
        .map(|e| {
            let kind: Value = serde_json::from_str(e).unwrap();
            format!(
                "event: {}\ndata: {e}\n\n",
                kind["event_type"].as_str().unwrap()
            )
        })
        .collect();
    reply_bytes(&stub, 200, "text/event-stream", sse.into_bytes());
    assert_eq!(
        generate(&state, &m, None, true).await.unwrap(),
        Ok("1 + 1 = 2|1 + 1 = 2".into())
    );
    assert_eq!(last_log(&state).await["response_tokens"], 6);

    // A failed interaction inside a 200.
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"id":"int_3","status":"failed","error":{"message":"quota gone"}}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Err("quota gone".into())
    );
}

#[tokio::test]
async fn bedrock_converse_calls_the_api_as_the_sdk_does() {
    let db = TestDb::new().await;
    let (state, stub, _) =
        site_mapped(&db, &["https://bedrock-runtime.us-east-1.amazonaws.com"]).await;
    let m = model_with(
        &state,
        929,
        "aws_bedrock_converse",
        "anthropic.claude-sonnet-4-5-20250929-v1:0",
        None,
        Some("secret-key"),
        "DiscourseAi::Tokenizer::AnthropicTokenizer",
        json!({"access_key_id": "AKIDEXAMPLE", "region": "us-east-1"}),
    )
    .await;
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"metrics":{"latencyMs":321},"output":{"message":{"content":[{"text":"2"}],"role":"assistant"}},"stopReason":"end_turn","usage":{"inputTokens":19,"outputTokens":1,"totalTokens":20}}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Ok("2".into())
    );
    let (headers, body) = stub.lock().unwrap().seen[0].clone();
    assert_eq!(
        stub.lock().unwrap().targets[0],
        "POST /model/anthropic.claude-sonnet-4-5-20250929-v1%3A0/converse"
    );
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({
            "messages": [{"role": "user", "content": [{"text": "How much is 1 + 1?"}]}],
            "system": [{"text": "You are a helpful bot"}],
            "inferenceConfig": {"maxTokens": 64000}
        })
    );
    let log = last_log(&state).await;
    assert_eq!(log["provider"], 11);
    assert_eq!(log["attempts"], Value::Null);
    assert_eq!(
        log["request"],
        r#"{"model_id":"anthropic.claude-sonnet-4-5-20250929-v1:0","messages":[{"role":"user","content":[{"text":"How much is 1 + 1?"}]}],"system":[{"text":"You are a helpful bot"}],"inference_config":{"max_tokens":64000}}"#
    );
    assert_eq!(
        log["response"],
        r#"{"output":{"message":{"role":"assistant","content":[{"text":"2"}]}},"stop_reason":"end_turn","usage":{"input_tokens":19,"output_tokens":1,"total_tokens":20},"metrics":{"latency_ms":321}}"#
    );
    assert_eq!(log["stop_reason"], "end_turn");

    reply_bytes(
        &stub,
        200,
        "application/vnd.amazon.eventstream",
        fixture("bedrock_converse_stream.bin"),
    );
    assert_eq!(
        generate(&state, &m, None, true).await.unwrap(),
        Ok("1 + 1 = 2|1 + 1 = 2".into())
    );
    assert!(stub.lock().unwrap().targets[0].ends_with("/converse-stream"));
    let log = last_log(&state).await;
    assert_eq!(log["response"], Value::Null);
    assert_eq!(log["response_tokens"], 9);

    // A service error: its message, its status, no retry for a 400.
    reply(
        &stub,
        vec![(
            400,
            &[
                ("Content-Type", "application/json"),
                (
                    "x-amzn-ErrorType",
                    "ValidationException:http://internal.amazon.com/coral/com.amazon.bedrock/",
                ),
            ],
            r#"{"message":"The provided model identifier is invalid."}"#,
        )],
    );
    assert_eq!(
        generate(&state, &m, None, false).await.unwrap(),
        Err("The provided model identifier is invalid.".into())
    );
    assert_eq!(stub.lock().unwrap().targets.len(), 1);
    assert_eq!(last_log(&state).await["status"], 400);

    // A Bedrock API key alone: a bearer token, unsigned.
    let keyed = model_with(
        &state,
        930,
        "aws_bedrock_converse",
        "amazon.nova-lite-v1:0",
        None,
        Some("bedrock-api-key"),
        OPEN_AI_TOKENIZER,
        json!({"region": "us-east-1"}),
    )
    .await;
    reply(
        &stub,
        vec![(
            200,
            &[("Content-Type", "application/json")],
            r#"{"output":{"message":{"content":[{"text":"2"}],"role":"assistant"}},"stopReason":"end_turn","usage":{"inputTokens":9,"outputTokens":1,"totalTokens":10}}"#,
        )],
    );
    assert_eq!(
        generate(&state, &keyed, None, false).await.unwrap(),
        Ok("2".into())
    );
    let (headers, body) = stub.lock().unwrap().seen[0].clone();
    assert_eq!(headers["authorization"], "Bearer bedrock-api-key");
    // Not Claude: no ceiling of Anthropic's, no inference config.
    assert!(
        serde_json::from_str::<Value>(&body)
            .unwrap()
            .get("inferenceConfig")
            .is_none()
    );
}

/// A completion capped at that many tokens of text: what was streamed,
/// what it returned, and whether the caller's cancel manager was tripped.
async fn generate_capped(
    state: &AppState,
    model: &LlmModel,
    stream: bool,
    options: GenerateOptions<'_>,
) -> (String, String, bool) {
    use discourse_rs::plugins::ai::completions::cancel_manager::CancelManager;
    let mut conn = state.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals)
        .await
        .unwrap();
    drop(conn);
    let cx = Cx {
        pool: &state.pool,
        config: &state.config,
        settings: &settings,
        i18n: &state.i18n,
    };
    let cancel = CancelManager::new(None);
    let opts = GenerateOptions {
        cancel_manager: Some(&cancel),
        ..options
    };
    let llm = Llm::proxy(model, RailsEnv::Development).unwrap();
    let prompt = Prompt::from_text("Input");
    let mut streamed = String::new();
    let mut collect = |p: &Partial| streamed.push_str(&p.to_s());
    let output = if stream {
        llm.generate(&cx, &prompt, &opts, Some(&mut collect)).await
    } else {
        llm.generate(&cx, &prompt, &opts, None).await
    };
    let output = output.unwrap().unwrap();
    let text = output.0.iter().map(|p| p.to_s()).collect();
    (streamed, text, cancel.cancelled())
}

#[tokio::test]
async fn an_answer_is_cut_at_its_response_tokens() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let url = format!("{base}/v1/chat/completions");
    let m = model(&state, 917, "open_ai", "gpt-4.1", &url, json!({})).await;
    let whole = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"one two three four five"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#;
    let chunks = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"one two\"}}]}\n\n\
         data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" three four\"}}]}\n\n\
         data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" five\"}}]}\n\n\
         data: [DONE]\n\n";
    let capped = |n| GenerateOptions {
        max_response_tokens: Some(n),
        ..Default::default()
    };
    let cut = json!([2, "max_response_tokens"]);
    let last = async || -> Value {
        sqlx::query_scalar(
            "SELECT jsonb_build_array(completion_state, stop_reason) \
             FROM ai_api_audit_logs ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap()
    };

    reply(&stub, vec![(200, &[], whole)]);
    let (_, text, _) = generate_capped(&state, &m, false, capped(3)).await;
    assert_eq!(text, "one two three");
    assert_eq!(last().await, cut);

    let sse = [("Content-Type", "text/event-stream")];
    reply(&stub, vec![(200, &sse, chunks)]);
    let (streamed, _, cancelled) = generate_capped(&state, &m, true, capped(3)).await;
    assert_eq!(streamed, "one two three");
    assert!(!cancelled);
    assert_eq!(last().await, cut);

    // One within the cap is left as it is.
    reply(&stub, vec![(200, &[], whole)]);
    let (_, text, _) = generate_capped(&state, &m, false, capped(5)).await;
    assert_eq!(text, "one two three four five");
    assert_eq!(last().await, json!([1, "stop"]));

    // The provider's ceiling: the cap with room for thinking, or the
    // caller's own.
    let ceiling = || {
        let body: Value = serde_json::from_str(&stub.lock().unwrap().seen[0].1).unwrap();
        body["max_completion_tokens"]
            .as_i64()
            .or(body["max_tokens"].as_i64())
    };
    assert_eq!(ceiling(), Some(5));
    reply(&stub, vec![(200, &[], whole)]);
    let options = GenerateOptions {
        thinking_effort: Some("high".into()),
        ..capped(10)
    };
    generate_capped(&state, &m, false, options).await;
    assert_eq!(ceiling(), Some(10 + 16_384));
    reply(&stub, vec![(200, &[], whole)]);
    let options = GenerateOptions {
        max_tokens: Some(500),
        ..capped(10)
    };
    generate_capped(&state, &m, false, options).await;
    assert_eq!(ceiling(), Some(500));

    // Structured output is never cut.
    let answer = whole.replace(
        "one two three four five",
        r#"{\"answer\":\"one two three four five\"}"#,
    );
    reply(&stub, vec![(200, &[], &answer)]);
    let options = GenerateOptions {
        response_format: Some(
            json!({"type": "json_schema", "json_schema": {"name": "answer",
            "schema": {"type": "object", "properties": {"answer": {"type": "string"}}}}}),
        ),
        ..capped(3)
    };
    let (_, text, _) = generate_capped(&state, &m, false, options).await;
    assert!(text.contains("four five"), "{text}");
}

#[tokio::test]
async fn an_answer_over_the_byte_limit_is_refused() {
    let db = TestDb::new().await;
    let (state, stub, base) = site(&db).await;
    let url = format!("{base}/v1/chat/completions");
    let m = model(&state, 918, "open_ai", "gpt-4.1", &url, json!({})).await;
    let body = " ".repeat(5 * 1024 * 1024 + 1);
    reply(&stub, vec![(200, &[], &body)]);
    let err = generate(&state, &m, None, false).await.unwrap_err();
    assert_eq!(err.to_string(), "response body exceeded 5242880 bytes");
    // It is not retried.
    assert_eq!(stub.lock().unwrap().seen.len(), 1);
}
