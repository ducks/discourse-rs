//! discourse-ai's completions through the OpenAI and Anthropic endpoints
//! (spec/lib/completions/endpoints/{open_ai,anthropic}_spec.rb and
//! endpoint_compliance.rb's shared examples), against a provider stub on
//! loopback: what the write cases cannot see (the request's headers, a
//! rate limit's Retry-After, a model that does not stream, the quota and
//! credit rows of a saved model, the failure count).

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
type Answer = (u16, Vec<(String, String)>, String);
/// The same, borrowed, as a test writes it.
type Canned<'a> = (u16, &'a [(&'a str, &'a str)], &'a str);

#[derive(Default)]
struct Stub {
    answers: Vec<Answer>,
    seen: Vec<(HeaderMap, String)>,
}

type Shared = Arc<Mutex<Stub>>;

async fn answer(
    State(stub): State<Shared>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let mut stub = stub.lock().unwrap();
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
        .fallback(axum::routing::post(answer))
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
                body.to_string(),
            )
        })
        .collect();
    s.seen.clear();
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
    // The fifth raises the admin problem, which is not ported.
    let fifth = generate(&state, &m, None, false).await;
    assert!(fifth.is_err_and(|e| e.is_unsupported()));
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
