//! `stream_reply` (spec/requests/admin/ai_agents_controller_spec.rb,
//! "#stream_reply"): a question asked over the API in a user's name and the
//! answer as it is written. The model is a stand-in that says what it is
//! told to, in pieces. The tools a caller runs are ai_stream_reply_tools.rs's.

use crate::common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use common::{TestDb, config, set_setting, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

pub const BOT: i32 = -9501;

#[derive(Default)]
pub struct Provider {
    /// The pieces of each answer; none is a failure. `call:id:tool:{...}` is
    /// a tool called.
    pub answers: VecDeque<Vec<&'static str>>,
    pub requests: Vec<Value>,
}

pub type Model = Arc<Mutex<Provider>>;

async fn answer(State(model): State<Model>, body: String) -> Response {
    let mut model = model.lock().unwrap();
    let request: Value = serde_json::from_str(&body).unwrap();
    let streams = request["stream"] == json!(true);
    model.requests.push(request);
    let pieces = model.answers.pop_front().unwrap_or_default();
    if pieces.is_empty() {
        return (StatusCode::BAD_REQUEST, "no").into_response();
    }
    if !streams {
        let message = json!({ "role": "assistant", "content": pieces.concat() });
        return json!({ "choices": [{ "message": message }] })
            .to_string()
            .into_response();
    }
    let mut calls = 0;
    let mut events: String = pieces
        .iter()
        .map(|p| {
            let delta = match p.strip_prefix("call:") {
                None => json!({ "content": p }),
                Some(call) => {
                    let call: Vec<&str> = call.splitn(3, ':').collect();
                    calls += 1;
                    json!({ "tool_calls": [{
                        "index": calls - 1, "id": call[0], "type": "function",
                        "function": { "name": call[1], "arguments": call[2] },
                    }] })
                }
            };
            json!({ "choices": [{ "delta": delta }] })
        })
        .map(|e| format!("data: {e}\n\n"))
        .collect();
    let reason = if calls > 0 { "tool_calls" } else { "stop" };
    let last = json!({ "choices": [{ "delta": {}, "finish_reason": reason }] });
    events.push_str(&format!("data: {last}\n\n"));
    events.push_str("data: [DONE]\n\n");
    events.into_response()
}

pub async fn site() -> (TestDb, AppState, Model) {
    let model = Model::default();
    let app = Router::new()
        .fallback(axum::routing::any(answer))
        .with_state(model.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let db = TestDb::new().await;
    let sql = format!(
        "INSERT INTO users (id, username, username_lower, trust_level, active, approved, created_at, updated_at)
           VALUES (-9501, 'spec_bot', 'spec_bot', 4, true, true, now(), now());
         INSERT INTO user_options (user_id) VALUES (-9501);
         INSERT INTO user_profiles (user_id) VALUES (-9501);
         INSERT INTO user_stats (user_id, new_since) VALUES (-9501, now());
         INSERT INTO llm_models (id, display_name, name, provider, tokenizer, max_prompt_tokens, url, api_key, provider_params, created_at, updated_at)
           VALUES (9501, 'Stand-in', 'stand-in', 'open_ai', 'DiscourseAi::Tokenizer::OpenAiTokenizer', 32000, '{url}', 'sk', '{{}}', now(), now());
         INSERT INTO ai_agents (id, name, description, system_prompt, allowed_group_ids, enabled, tools, allow_personal_messages, user_id, created_at, updated_at)
           VALUES (9501, 'Spec Helper', 'Helps', 'You help.', '{{10}}', true, '[]', true, -9501, now(), now()),
                  (9502, 'No User', 'Helps', 'You help.', '{{10}}', true, '[]', true, NULL, now(), now()),
                  (9503, 'Off', 'Helps', 'You help.', '{{10}}', false, '[]', true, -9501, now(), now());
         INSERT INTO api_keys (user_id, created_by_id, created_at, updated_at, key_hash, truncated_key, scope_mode)
           VALUES (NULL, 1, now(), now(), encode(sha256('all-key'), 'hex'), 'all-', 0);"
    );
    sqlx::raw_sql(&sql).execute(&db.pool).await.unwrap();
    set_setting(&db.pool, "discourse_ai_enabled", 5, "t").await;
    set_setting(&db.pool, "ai_bot_enabled", 5, "t").await;
    set_setting(&db.pool, "ai_bot_allowed_groups", 20, "10").await;
    set_setting(&db.pool, "ai_default_llm_model", 7, "9501").await;
    set_setting(&db.pool, "allowed_internal_hosts", 8, "127.0.0.1").await;
    let state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    (db, state, model)
}

pub async fn ask(st: &AppState, username: &str, params: Value) -> Response {
    ask_for(st, username, params, "identity").await
}

async fn ask_for(st: &AppState, username: &str, params: Value, encoding: &str) -> Response {
    let request = Request::builder()
        .method("POST")
        .uri("/admin/plugins/discourse-ai/ai-agents/stream-reply.json")
        .header(header::HOST, "test.localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT_ENCODING, encoding)
        .header("Api-Key", "all-key")
        .header("Api-Username", username)
        .body(Body::from(params.to_string()))
        .unwrap();
    discourse_rs::app(st.clone())
        .oneshot(request)
        .await
        .unwrap()
}

/// The pieces of a response, and whether it ended as it should.
pub async fn pieces(response: Response) -> (Vec<Value>, bool) {
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let (mut text, mut whole) = (Vec::new(), true);
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => text.extend_from_slice(&frame.into_data().unwrap()),
            Err(error) => {
                eprintln!("cut short: {error}");
                whole = false;
            }
        }
    }
    let pieces = String::from_utf8(text)
        .unwrap()
        .split_terminator("\n\n")
        .map(|piece| serde_json::from_str(piece).unwrap())
        .collect();
    (pieces, whole)
}

pub fn said(pieces: &[Value]) -> String {
    pieces
        .iter()
        .filter_map(|p| p["partial"].as_str())
        .collect()
}

pub async fn refused(st: &AppState, params: Value) -> String {
    let response = ask(st, "admin", params).await;
    assert_eq!(response.status(), 422);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    body["errors"][0].as_str().unwrap().to_string()
}

/// The topic of an answer, as the type the app binds: a statement cached
/// for the same query would refuse a bigint.
pub fn topic_id(told: &[Value]) -> i32 {
    told[0]["topic_id"].as_i64().unwrap().try_into().unwrap()
}

/// (author, raw) of a topic's posts.
pub async fn posts(st: &AppState, topic_id: i32) -> Vec<(i32, String)> {
    sqlx::query_as("SELECT user_id, raw FROM posts WHERE topic_id = $1 ORDER BY post_number")
        .bind(topic_id)
        .fetch_all(&st.pool)
        .await
        .unwrap()
}

pub async fn exec(st: &AppState, sql: &str) {
    sqlx::raw_sql(sql).execute(&st.pool).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_conversation_and_its_next_question() {
    let (_db, st, model) = site().await;
    model.lock().unwrap().answers = [
        vec!["This is", " a test!"],
        vec!["An amazing title"],
        vec!["Still", " fine"],
    ]
    .into();
    let who = json!({ "agent_name": "Spec Helper", "user_unique_id": "site:test:1", "preferred_username": "test_user" });
    let mut question = who.clone();
    question["query"] = json!("how are you today?");
    question["custom_instructions"] = json!("To be appended");
    let response = ask_for(&st, "admin", question, "gzip").await;
    let headers = response.headers().clone();
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(headers["x-accel-buffering"], "no");
    let (told, whole) = pieces(response).await;
    let written: Vec<String> = sqlx::query_scalar("SELECT raw FROM posts ORDER BY id DESC LIMIT 2")
        .fetch_all(&st.pool)
        .await
        .unwrap();
    assert!(whole, "{told:?} {written:?}");
    assert_eq!(said(&told), "This is a test!");
    assert!(told.len() > 2, "in pieces: {told:?}");
    let topic_id = topic_id(&told);
    assert_eq!(
        told[0],
        json!({ "topic_id": topic_id, "bot_user_id": BOT, "agent_id": 9501, "llm_model_id": 9501 })
    );

    let system = model.lock().unwrap().requests[0]["messages"][0]["content"].to_string();
    assert!(system.contains("You help."), "{system}");
    assert!(system.contains("\\nTo be appended"), "{system}");

    let (user_id, username, staged, active): (i32, String, bool, bool) = sqlx::query_as(
        "SELECT u.id, u.username, u.staged, u.active FROM users u \
         JOIN user_custom_fields f ON f.user_id = u.id \
         WHERE f.name = 'ai-stream-conversation-unique-id' AND f.value = 'site:test:1'",
    )
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(
        (username.as_str(), staged, active),
        ("test_user", true, false)
    );
    let first = vec![
        (user_id, "how are you today?".to_string()),
        (BOT, "This is a test!".to_string()),
    ];
    assert_eq!(posts(&st, topic_id).await, first);
    let (title, archetype, members): (String, String, i64) = sqlx::query_as(
        "SELECT title, archetype, (SELECT count(*) FROM topic_allowed_users WHERE topic_id = t.id) \
         FROM topics t WHERE id = $1",
    )
    .bind(topic_id)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(
        (title.as_str(), archetype.as_str(), members),
        ("An amazing title", "private_message", 2)
    );

    let mut next = who;
    next["query"] = json!("and now?");
    next["topic_id"] = json!(topic_id);
    let (told, whole) = pieces(ask(&st, "admin", next).await).await;
    assert!(whole);
    assert_eq!(said(&told), "Still fine");
    let mut all = first;
    all.push((user_id, "and now?".into()));
    all.push((BOT, "Still fine".into()));
    assert_eq!(posts(&st, topic_id).await, all);

    // A staged user's first post has no notice.
    let notices: i64 =
        sqlx::query_scalar("SELECT count(*) FROM post_custom_fields f JOIN posts p ON p.id = f.post_id WHERE p.topic_id = $1 AND f.name = 'notice'")
            .bind(topic_id)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(notices, 0);

    // The question itself starts no other reply.
    let jobs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM discourse_rs.jobs WHERE name = 'create_ai_reply'")
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(jobs, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_message_with_both_of_them_goes_on() {
    let (_db, st, model) = site().await;
    model.lock().unwrap().answers = [vec!["One"], vec!["A title for it"]].into();
    let ask_user1 = |topic: Value| json!({ "agent_id": 9501, "username": "user1", "query": "hello there", "topic_id": topic });
    let (told, _) = pieces(ask(&st, "admin", ask_user1(Value::Null)).await).await;
    let topic_id = topic_id(&told);

    let not_allowed = "The user is not allowed to participate in the topic.";
    let mut other = ask_user1(json!(topic_id));
    other["username"] = json!("user2");
    assert_eq!(refused(&st, other).await, not_allowed);

    exec(&st, "DELETE FROM topic_allowed_users WHERE user_id = -9501").await;
    let asked = ask_user1(json!(topic_id));
    assert_eq!(refused(&st, asked.clone()).await, not_allowed);
    assert_eq!(posts(&st, topic_id).await.len(), 2);
    let missing = ask(&st, "admin", ask_user1(json!(99_999_999))).await;
    assert_eq!(missing.status(), 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_reply_cuts_the_response_short() {
    let (_db, st, _model) = site().await;
    let question = json!({ "agent_id": 9501, "username": "user1", "query": "hello there" });
    let (told, whole) = pieces(ask(&st, "admin", question).await).await;
    assert!(!whole);
    assert_eq!(said(&told), "");
    let topic_id = topic_id(&told);
    let posts = posts(&st, topic_id).await;
    assert_eq!((posts.len(), posts[1].0), (2, BOT));
    assert!(!posts[1].1.trim().is_empty(), "the failure is told");
    assert!(!posts[1].1.contains("disallowed"), "{posts:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn who_stops_listening_still_gets_the_post() {
    let (_db, st, model) = site().await;
    model.lock().unwrap().answers = [vec!["All of it"], vec!["A title for it"]].into();
    let question = json!({ "agent_id": 9501, "username": "user1", "query": "hello there" });
    drop(ask(&st, "admin", question).await);
    for _ in 0..200 {
        let there: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM posts WHERE raw = 'All of it')")
                .fetch_one(&st.pool)
                .await
                .unwrap();
        if there {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let last: Vec<String> = sqlx::query_scalar("SELECT raw FROM posts ORDER BY id DESC LIMIT 2")
        .fetch_all(&st.pool)
        .await
        .unwrap();
    panic!("no reply: {last:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_missing_is_named() {
    let (_db, st, _model) = site().await;
    let q = "hello there";
    for (params, part) in [
        (json!({}), "agent_name"),
        (json!({ "agent_id": 9503, "query": q }), "disabled"),
        (json!({ "agent_id": 9501, "username": "user1" }), "query"),
        (
            json!({ "agent_id": 9502, "query": q, "username": "user1" }),
            "associated",
        ),
        (json!({ "agent_id": 9501, "query": q }), "user_unique_id"),
        (
            json!({ "agent_id": 9501, "query": q, "username": "nobody_here" }),
            "username",
        ),
    ] {
        let error = refused(&st, params.clone()).await;
        assert!(error.contains(part), "{params}: {error}");
    }
    let member = ask(&st, "user1", json!({ "agent_id": 9501, "query": q })).await;
    assert_eq!(member.status(), 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_conversation_hears_no_more_of_the_reply() {
    let (_db, st, model) = site().await;
    for deleted in [false, true] {
        if deleted {
            // Gone by the time the bot's post is there to stream.
            exec(
                &st,
                "CREATE FUNCTION spec_delete_topic() RETURNS trigger LANGUAGE plpgsql AS $$
                   BEGIN UPDATE topics SET deleted_at = now() WHERE id = NEW.topic_id; RETURN NEW; END $$;
                 CREATE TRIGGER spec_delete_topic AFTER INSERT ON posts
                   FOR EACH ROW WHEN (NEW.user_id = -9501) EXECUTE FUNCTION spec_delete_topic();",
            )
            .await;
        }
        model.lock().unwrap().answers = [vec!["All", " of it"], vec!["A title for it"]].into();
        let from = st.bus.now().await.unwrap();
        let question = json!({ "agent_id": 9501, "username": "user1", "query": "hello there" });
        let (told, _) = pieces(ask(&st, "admin", question).await).await;
        let channel = discourse_rs::plugins::ai::ai_bot::playground::reply_channel(topic_id(&told));
        let streamed = common::bus_messages(&st, from, &[&channel]).await;
        assert_eq!(streamed.is_empty(), deleted, "{streamed:?}");
    }
}
