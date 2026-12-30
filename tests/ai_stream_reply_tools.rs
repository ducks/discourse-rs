//! `stream_reply` with tools the caller runs
//! (spec/lib/modules/ai_bot/stream_reply_custom_tools_session_spec.rb, and
//! those of spec/requests/admin/ai_agents_controller_spec.rb).

use discourse_rs::AppState;
use serde_json::{Value, json};

use crate::ai_stream_reply::{BOT, Model, ask, exec, pieces, posts, refused, said, site};

const STALE: &str = "The resume_token is invalid or has expired.";

fn question() -> Value {
    json!({
        "agent_id": 9501, "username": "user1", "query": "how is the weather?",
        "custom_tools": [{
            "name": "weather", "description": "The weather in a city",
            "parameters": [{ "name": "city", "description": "Which", "type": "string", "required": true }],
        }],
    })
}

fn answers(model: &Model, answers: &[&[&'static str]]) {
    model.lock().unwrap().answers = answers.iter().map(|a| a.to_vec()).collect();
}

fn asked(model: &Model) -> usize {
    model.lock().unwrap().requests.len()
}

async fn stream(st: &AppState, params: Value) -> Vec<Value> {
    let (told, whole) = pieces(ask(st, "admin", params).await).await;
    assert!(whole, "{told:?}");
    told
}

/// The token of the calls a stream ended with.
fn token(told: &[Value]) -> String {
    let last = told.last().unwrap();
    assert_eq!(last["event"], "tool_calls", "{told:?}");
    last["resume_token"].as_str().unwrap().to_string()
}

fn results(token: &str, results: &[(&str, Value)]) -> Value {
    let results: Vec<Value> = results
        .iter()
        .map(|(id, content)| json!({ "tool_call_id": id, "content": content }))
        .collect();
    json!({ "resume_token": token, "tool_results": results })
}

async fn state(st: &AppState, token: &str) -> Option<String> {
    sqlx::query_scalar("SELECT value FROM discourse_rs.cached_values WHERE key = $1")
        .bind(format!("discourse_ai:stream_reply:custom_tools:{token}"))
        .fetch_optional(&st.pool)
        .await
        .unwrap()
}

/// What the last reply is saved with.
async fn saved(st: &AppState) -> Vec<Value> {
    let prompt: Value = sqlx::query_scalar(
        "SELECT custom_prompt FROM post_custom_prompts ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&st.pool)
    .await
    .unwrap();
    prompt.as_array().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_reply_goes_on_with_what_the_caller_found() {
    let (_db, st, model) = site().await;
    answers(
        &model,
        &[
            &[
                "Let me look.",
                r#"call:one:weather:{"city":"Austin"}"#,
                r#"call:two:weather:{"city":"Oslo"}"#,
            ],
            &[" Warm", " and cold."],
            &["Two cities"],
        ],
    );
    let told = stream(&st, question()).await;
    let topic_id = told[0]["topic_id"].as_i64().unwrap();
    assert_eq!(said(&told), "Let me look.");
    let first = token(&told);
    let calls = &told.last().unwrap()["tool_calls"];
    assert_eq!(
        *calls,
        json!([
            { "id": "one", "name": "weather", "parameters": { "city": "Austin" } },
            { "id": "two", "name": "weather", "parameters": { "city": "Oslo" } },
        ])
    );
    assert_eq!(posts(&st, topic_id).await.len(), 1);
    {
        let model = model.lock().unwrap();
        let tools = model.requests[0]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "weather");
    }

    // In any order, and not only as text.
    let found = results(&first, &[("two", json!("-3")), ("one", json!({ "c": 23 }))]);
    let told = stream(&st, found.clone()).await;
    assert_eq!(told[0]["topic_id"], topic_id);
    assert_eq!(said(&told), " Warm and cold.");
    let written = posts(&st, topic_id).await;
    assert_eq!(written.len(), 2);
    assert_eq!(written[1], (BOT, "Let me look. Warm and cold.".into()));
    let title: String = sqlx::query_scalar("SELECT title FROM topics WHERE id = $1")
        .bind(topic_id)
        .fetch_one(&st.pool)
        .await
        .unwrap();
    assert_eq!(title, "Two cities");
    {
        let model = model.lock().unwrap();
        let messages = model.requests[1]["messages"].as_array().unwrap();
        let found: Vec<(&str, &str)> = messages
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| {
                (
                    m["tool_call_id"].as_str().unwrap(),
                    m["content"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(found, [("one", r#"{"c":23}"#), ("two", "-3")]);
    }
    let kinds: Vec<Value> = saved(&st).await.iter().map(|e| e[2].clone()).collect();
    assert_eq!(
        kinds,
        ["model", "tool_call", "tool", "tool_call", "tool", "model"]
    );

    // A token is good once.
    assert_eq!(state(&st, &first).await, None);
    assert_eq!(refused(&st, found).await, STALE);
    assert_eq!(asked(&model), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_results_leave_the_turn_waiting() {
    let (_db, st, model) = site().await;
    answers(
        &model,
        &[
            &["call:read:weather:{}", "call:confirm:weather:{}"],
            &["call:read:weather:{}"],
            &["Done"],
            &["A title"],
        ],
    );
    let told = stream(&st, question()).await;
    let first = token(&told);
    let waiting = state(&st, &first).await;
    let (read, confirm) = (("read", json!("Read")), ("confirm", json!("Confirmed")));
    for (given, error) in [
        (
            vec![read.clone()],
            "Missing tool results for tool_call_id(s): confirm",
        ),
        (
            vec![read.clone(), confirm.clone(), ("other", json!("x"))],
            "Unexpected tool results for tool_call_id(s): other",
        ),
        (
            vec![read.clone(), confirm.clone(), ("read", json!("Again"))],
            "Duplicate tool results for tool_call_id(s): read",
        ),
    ] {
        let told = stream(&st, results(&first, &given)).await;
        assert_eq!(told, [json!({ "event": "error", "error": error })]);
        assert_eq!(state(&st, &first).await, waiting);
    }

    // It is whose it is.
    exec(
        &st,
        "UPDATE users SET admin = true WHERE username = 'user2'",
    )
    .await;
    let found = results(&first, &[read.clone(), confirm]);
    let (told, _) = pieces(ask(&st, "user2", found.clone()).await).await;
    assert_eq!(told, [json!({ "event": "error", "error": STALE })]);
    assert_eq!(state(&st, &first).await, waiting);
    assert_eq!(asked(&model), 1);

    // Another round has another token, though the call has the same id.
    let next = token(&stream(&st, found).await);
    assert_ne!(next, first);
    let late = results(&first, std::slice::from_ref(&read));
    assert_eq!(refused(&st, late).await, STALE);
    let told = stream(&st, results(&next, &[read])).await;
    assert_eq!(said(&told), "Done");
    assert_eq!(asked(&model), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn results_outlive_a_history_that_changed() {
    let (_db, st, model) = site().await;
    answers(
        &model,
        &[&["Looking", r#"call:one:weather:{"city":"Austin"}"#]],
    );
    let told = stream(&st, question()).await;
    let topic_id = told[0]["topic_id"].as_i64().unwrap();
    let first = token(&told);
    exec(
        &st,
        "UPDATE posts SET raw = 'something else' WHERE raw = 'how is the weather?'",
    )
    .await;
    let told = stream(&st, results(&first, &[("one", json!("It is 23"))])).await;
    assert_eq!(told.len(), 1);
    assert_eq!(told[0]["event"], "error");
    assert_eq!(told[0]["reason"], "history_changed");
    assert_eq!(asked(&model), 1);
    let written = posts(&st, topic_id).await;
    assert_eq!(written.len(), 2);
    assert!(written[1].1.contains("history_changed"), "{written:?}");
    let saved = saved(&st).await;
    let found: Vec<&Value> = saved.iter().filter(|e| e[2] == "tool").collect();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0][0], "It is 23");
    assert!(
        saved.iter().all(|e| e[7]["user_id"].is_number()),
        "{saved:?}"
    );
    assert_eq!(state(&st, &first).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn results_wait_for_a_user_taken_out_of_the_message() {
    let (_db, st, model) = site().await;
    answers(
        &model,
        &[
            &["call:one:weather:{}"],
            &["Recovered answer"],
            &["A title"],
        ],
    );
    let told = stream(&st, question()).await;
    let topic_id = told[0]["topic_id"].as_i64().unwrap();
    let first = token(&told);
    exec(
        &st,
        "CREATE TABLE removed AS SELECT * FROM topic_allowed_users WHERE user_id > 0;
         DELETE FROM topic_allowed_users WHERE user_id > 0;",
    )
    .await;
    let mut spent = None;
    for content in ["The first result", "Another one"] {
        let told = stream(&st, results(&first, &[("one", json!(content))])).await;
        assert_eq!(told[0]["reason"], "history_changed");
        let kept: Value = serde_json::from_str(&state(&st, &first).await.unwrap()).unwrap();
        assert_eq!(
            kept["failed_tool_results"],
            json!([{ "tool_call_id": "one", "content": "The first result" }])
        );
        let used = kept["work_budget"]["used"].as_i64();
        assert_eq!(*spent.get_or_insert(used), used, "counted once");
    }
    assert_eq!(posts(&st, topic_id).await.len(), 1);
    assert_eq!(asked(&model), 1);

    exec(&st, "INSERT INTO topic_allowed_users SELECT * FROM removed").await;
    let told = stream(&st, results(&first, &[("one", json!("Another one"))])).await;
    assert_eq!(said(&told), "Recovered answer");
    let sent = model.lock().unwrap().requests[1].to_string();
    assert!(sent.contains("The first result"), "{sent}");
    assert!(!sent.contains("Another one"), "{sent}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bot_invited_again_does_not_revive_a_token() {
    let (_db, st, model) = site().await;
    answers(&model, &[&["call:one:weather:{}"]]);
    let told = stream(&st, question()).await;
    let topic_id = told[0]["topic_id"].as_i64().unwrap();
    let first = token(&told);
    exec(
        &st,
        &format!(
            "DELETE FROM topic_allowed_users WHERE user_id = -9501 AND topic_id = {topic_id};
             INSERT INTO topic_allowed_users (user_id, topic_id, created_at, updated_at)
               VALUES (-9501, {topic_id}, now(), now());"
        ),
    )
    .await;
    let found = results(&first, &[("one", json!("23"))]);
    let told = stream(&st, found.clone()).await;
    assert_eq!(told, [json!({ "event": "error", "error": STALE })]);
    assert_eq!(state(&st, &first).await, None);
    assert_eq!(refused(&st, found).await, STALE);
    assert_eq!(asked(&model), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn more_calls_than_can_be_answered_are_not_handed_out() {
    let (_db, st, model) = site().await;
    let calls: Vec<&'static str> = (0..21)
        .map(|i| &*format!("call:c{i}:weather:{{}}").leak())
        .collect();
    answers(&model, &[&calls, &["In short"], &["A title"]]);
    let told = stream(&st, question()).await;
    assert!(told.iter().all(|t| t["event"].is_null()), "{told:?}");
    assert_eq!(said(&told), "In short");
    let model = model.lock().unwrap();
    let last = &model.requests[1];
    assert_eq!(last["tool_choice"], "none");
    let declined = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter(|m| m["content"].as_str().unwrap().contains("Not executed"));
    assert_eq!(declined.count(), 21);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spent_turn_is_answered_without_tools() {
    let (_db, st, model) = site().await;
    exec(
        &st,
        "UPDATE ai_agents SET max_turn_tokens = 60 WHERE id = 9501",
    )
    .await;
    answers(
        &model,
        &[&["call:one:weather:{}"], &["In short"], &["A title"]],
    );
    let first = token(&stream(&st, question()).await);
    let long = "warm and sunny ".repeat(40);
    let told = stream(&st, results(&first, &[("one", json!(long))])).await;
    assert_eq!(said(&told), "In short");
    let last = model.lock().unwrap().requests[1].clone();
    assert_eq!(last["tool_choice"], "none");
    assert!(last.to_string().contains("work allowance has been reached"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_has_ten_rounds() {
    let (_db, st, model) = site().await;
    answers(&model, &[&["call:one:weather:{}"] as &[_]; 11]);
    let mut told = stream(&st, question()).await;
    for _ in 0..10 {
        let found = results(&token(&told), &[("one", json!("23"))]);
        told = stream(&st, found).await;
    }
    let last = told.last().unwrap();
    assert_eq!(
        last["error"],
        "Reached maximum custom tool resume rounds (10)."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_model_is_told_in_the_stream() {
    let (_db, st, _model) = site().await;
    let told = stream(&st, question()).await;
    assert_eq!(told.len(), 2);
    assert_eq!(
        told[1],
        json!({ "event": "error", "error": "An unexpected error occurred while streaming the reply." })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_caller_sends_is_checked() {
    let (_db, st, _model) = site().await;
    let tool = |name: &str| json!({ "name": name, "description": "d", "parameters": [] });
    let many: Vec<Value> = (0..21).map(|i| tool(&format!("t{i}"))).collect();
    let long = json!({ "name": "long", "description": "d".repeat(10_000), "parameters": [] });
    let result = json!({ "tool_call_id": "one", "content": "23" });
    for (params, part) in [
        (json!({ "custom_tools": "weather" }), "expected an array"),
        (json!({ "custom_tools": ["weather"] }), "expected an object"),
        (json!({ "custom_tools": many }), "at most 20 tools"),
        (json!({ "custom_tools": [long] }), "at most 10000 bytes"),
        (
            json!({ "custom_tools": [tool("a"), tool("b"), tool("a")] }),
            "duplicate tool names: a",
        ),
        (
            json!({ "custom_tools": [{ "name": "a", "description": "d", "nope": 1 }] }),
            "Unexpected keys",
        ),
        (
            json!({ "tool_results": [result], "tool_result": result }),
            "not both",
        ),
        (
            json!({ "tool_result": { "tool_call_id": "one", "id": "two", "content": "23" } }),
            "tool_call_id",
        ),
        (json!({ "tool_result": { "id": "one" } }), "content"),
        (
            json!({ "tool_result": { "id": "one", "content": "d".repeat(100 * 1024 + 1) } }),
            "at most 102400 bytes",
        ),
        (json!({ "tool_results": vec![&result; 21] }), "at most 20"),
        (
            json!({ "resume_token": "nope", "tool_results": [result] }),
            STALE,
        ),
    ] {
        let error = refused(&st, params.clone()).await;
        assert!(error.contains(part), "{part}: {error}");
    }
    exec(
        &st,
        "INSERT INTO discourse_rs.cached_values (key, value, expires_at)
         VALUES ('discourse_ai:stream_reply:custom_tools:here', '{}', now() + interval '1 hour')",
    )
    .await;
    let error = refused(&st, json!({ "resume_token": "here" })).await;
    assert!(
        error.contains("tool_results parameter is required"),
        "{error}"
    );
}
