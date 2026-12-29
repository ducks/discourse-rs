//! The protocol an external bot follows with an API key
//! (external_bot_protocol_spec.rb), over /bus/poll in place of
//! /message-bus, and what core's interactive bots hear
//! (post_alerter_interactive_bot_spec.rb).

use crate::common;

use axum::body::Body;
use axum::http::{Request, header};
use common::{TestDb, bus_messages, config, set_setting, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const BOT: i32 = -9301;

/// A bot with a key of its own, and one of everybody else's for user1.
async fn site(db: &TestDb) -> AppState {
    for sql in [
        "INSERT INTO users (id, username, username_lower, trust_level, active, approved, interactive_bot, created_at, updated_at) \
         VALUES (-9301, 'Helper_bot', 'helper_bot', 2, TRUE, TRUE, TRUE, now(), now())",
        "INSERT INTO user_stats (user_id, new_since) VALUES (-9301, now())",
        "INSERT INTO user_options (user_id) VALUES (-9301)",
        "INSERT INTO user_profiles (user_id) VALUES (-9301)",
        "INSERT INTO group_users (group_id, user_id, created_at, updated_at) SELECT g, -9301, now(), now() FROM unnest(ARRAY[10, 11, 12]) g",
        "INSERT INTO api_keys (user_id, created_by_id, created_at, updated_at, key_hash, truncated_key, scope_mode) \
         VALUES (-9301, 1, now(), now(), encode(sha256('bot-key'), 'hex'), 'bot-', 0), \
                (NULL, 1, now(), now(), encode(sha256('all-key'), 'hex'), 'all-', 0)",
    ] {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
    }
    state(db.pool.clone(), config(RailsEnv::Test, &[])).await
}

/// A JSON request with the key and as the user named.
async fn ask(
    st: &AppState,
    username: &str,
    method: &str,
    path: &str,
    params: Value,
) -> (u16, Value) {
    let key = if username == "Helper_bot" {
        "bot-key"
    } else {
        "all-key"
    };
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "test.localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header("Discourse-Present", "true")
        .header("Api-Key", key)
        .header("Api-Username", username)
        .body(if params.is_null() {
            Body::empty()
        } else {
            Body::from(params.to_string())
        })
        .unwrap();
    let response = discourse_rs::app(st.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn posted(st: &AppState, username: &str, params: Value) -> Value {
    let (status, post) = ask(st, username, "POST", "/posts.json", params).await;
    assert_eq!(status, 200, "{post}");
    post
}

async fn run_jobs(st: &AppState) {
    discourse_rs::jobs::drain(st).await.unwrap();
    let failed: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, last_error FROM discourse_rs.jobs WHERE last_error IS NOT NULL",
    )
    .fetch_all(&st.pool)
    .await
    .unwrap();
    assert!(failed.is_empty(), "{failed:?}");
}

/// The channel's messages as the bot itself polls for them.
async fn poll(st: &AppState, channel: &str, from: pg_bus::Position) -> Vec<Value> {
    let path = format!("/bus/poll?channels={channel}&position={from}");
    let (status, body) = ask(st, "Helper_bot", "GET", &path, Value::Null).await;
    assert_eq!(status, 200, "{body}");
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["data"].clone())
        .collect()
}

/// (type, post number) of what the bot was told, in order.
async fn told(st: &AppState) -> Vec<(i32, i32)> {
    sqlx::query_as(
        "SELECT notification_type, post_number FROM notifications WHERE user_id = $1 ORDER BY id",
    )
    .bind(BOT)
    .fetch_all(&st.pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bot_hears_a_message_and_answers_it() {
    let db = TestDb::new().await;
    let st = site(&db).await;
    let (status, session) = ask(
        &st,
        "Helper_bot",
        "GET",
        "/session/current.json",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{session}");
    assert_eq!(session["current_user"]["id"], BOT);

    // Never seen in a month, and still told.
    sqlx::query("UPDATE users SET last_seen_at = NULL WHERE id = $1")
        .bind(BOT)
        .execute(&db.pool)
        .await
        .unwrap();
    let from = st.bus.now().await.unwrap();
    let original = posted(
        &st,
        "user1",
        json!({
            "title": "A question for the external bot",
            "raw": "Can you help me with my order?",
            "target_recipients": "helper_bot",
            "archetype": "private_message",
        }),
    )
    .await;
    run_jobs(&st).await;
    let alerts = poll(&st, &format!("/notification-alert/{BOT}"), from).await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    let topic_id = &alerts[0]["topic_id"];
    assert_eq!(topic_id, &original["topic_id"]);
    assert_eq!(alerts[0]["post_number"], 1);
    let counts = poll(&st, &format!("/notification/{BOT}"), from).await;
    assert!(!counts.is_empty());

    let (status, topic) = ask(
        &st,
        "Helper_bot",
        "GET",
        &format!("/t/{topic_id}.json?post_number=1"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{topic}");
    assert_eq!(topic["post_stream"]["posts"][0]["username"], "user1");

    let channel = format!("/discourse-presence/reply/{topic_id}");
    let (status, present) = ask(
        &st,
        "Helper_bot",
        "POST",
        "/presence/update",
        json!({ "client_id": "external-bot", "present_channels": [&channel] }),
    )
    .await;
    assert_eq!(status, 200, "{present}");
    assert_eq!(present, json!({ channel: true }));

    let reply = posted(
        &st,
        "Helper_bot",
        json!({ "topic_id": topic_id, "raw": "Yes, I can help with your order." }),
    )
    .await;
    assert_eq!(reply["user_id"], BOT);
    // Its own post tells it nothing.
    run_jobs(&st).await;
    assert_eq!(told(&st).await, [(6, 1)]);
    let emails: i64 = sqlx::query_scalar("SELECT count(*) FROM email_logs WHERE user_id = $1")
        .bind(BOT)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(emails, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bot_hears_a_chat_mention_and_answers_it() {
    let db = TestDb::new().await;
    let st = site(&db).await;
    sqlx::query(
        "INSERT INTO user_chat_channel_memberships (user_id, chat_channel_id, following, muted, notification_level, created_at, updated_at) \
         VALUES (-9301, 2, TRUE, FALSE, 1, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let from = st.bus.now().await.unwrap();
    let (status, sent) = ask(
        &st,
        "user1",
        "POST",
        "/chat/2.json",
        json!({ "message": "@helper_bot can you help with chat?" }),
    )
    .await;
    assert_eq!(status, 200, "{sent}");
    let message_id = &sent["message_id"];
    run_jobs(&st).await;
    let alerts = poll(&st, &format!("/chat/notification-alert/{BOT}"), from).await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0]["channel_id"], 2);
    assert_eq!(&alerts[0]["chat_message_id"], message_id);

    let (status, read) = ask(
        &st,
        "Helper_bot",
        "GET",
        &format!("/chat/api/channels/2/messages?target_message_id={message_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{read}");
    assert!(
        read["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| &m["id"] == message_id && m["user"]["username"] == "user1")
    );
    let (status, reply) = ask(
        &st,
        "Helper_bot",
        "POST",
        "/chat/2.json",
        json!({ "message": "Yes, I can help with chat.", "in_reply_to_id": message_id }),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
}

/// A mention an edit adds is alerted though the bot already has a
/// notification at the post, where a person would hear of it once.
#[tokio::test(flavor = "multi_thread")]
async fn a_mention_added_by_an_edit_is_alerted_again() {
    let db = TestDb::new().await;
    let st = site(&db).await;
    let post = posted(
        &st,
        "user1",
        json!({
            "title": "A question for the external bot",
            "raw": "Can you help me with my order?",
            "target_recipients": "helper_bot",
            "archetype": "private_message",
        }),
    )
    .await;
    run_jobs(&st).await;
    let from = st.bus.now().await.unwrap();
    let (status, body) = ask(
        &st,
        "user1",
        "PUT",
        &format!("/posts/{}.json", post["id"]),
        json!({ "post": { "raw": "Can you help me with my order, @helper_bot?" } }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    run_jobs(&st).await;
    assert_eq!(told(&st).await, [(6, 1), (1, 1)]);
    // Another test's open transaction can hold `from` back to before the
    // message's own alert.
    let alerts = bus_messages(&st, from, &[&format!("/notification-alert/{BOT}")]).await;
    let mentions = alerts
        .iter()
        .filter(|a| a.data["notification_type"] == 1)
        .count();
    assert_eq!(mentions, 1, "{alerts:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bot_has_limits_of_its_own() {
    let db = TestDb::with_clock().await;
    let start = chrono::Utc::now();
    db.pin_clock(Some(start)).await;
    let mut st = site(&db).await;
    let mut cfg = config(RailsEnv::Test, &[]);
    cfg.rate_limits = true;
    st.config = std::sync::Arc::new(cfg);
    set_setting(&db.pool, "max_interactive_bot_posts_per_day", 3, "1").await;
    posted(
        &st,
        "Helper_bot",
        json!({ "topic_id": 35, "raw": "The one post it has for today." }),
    )
    .await;
    // One a second, then the day's.
    let another = json!({ "topic_id": 35, "raw": "Another post on the same day." });
    let (status, refused) = ask(&st, "Helper_bot", "POST", "/posts.json", another.clone()).await;
    assert_eq!(status, 429, "{refused}");
    assert_eq!(
        refused["errors"][0],
        "This bot is posting too quickly. Please wait a few seconds before trying again."
    );
    db.pin_clock(Some(start + chrono::Duration::seconds(2)))
        .await;
    let (status, refused) = ask(&st, "Helper_bot", "POST", "/posts.json", another).await;
    assert_eq!(status, 429, "{refused}");
    assert!(
        refused["extras"]["wait_seconds"].as_i64().unwrap() > 3600,
        "{refused}"
    );
}
