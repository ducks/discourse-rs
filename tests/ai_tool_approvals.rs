//! A tool its bot waits to use (spec/lib/modules/ai_bot/jobs/regular/
//! resume_ai_tool_approval_spec.rb, spec/models/
//! reviewable_ai_tool_action_spec.rb and spec/lib/agents/tools/
//! close_topic_spec.rb): asked for in a reply, settled from its card or from
//! the queue, and the reply that goes on.

use crate::ai_stream_reply::{BOT, Model, ask, exec, pieces, posts, site, topic_id};
use crate::common::TestDb;

use axum::body::Body;
use axum::http::{Request, header};
use discourse_rs::AppState;
use discourse_rs::plugins::ai::ai_bot::tool_approval;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const USER: &str = "user0";

/// A site whose bot has CloseTopic, asking first when `asks`, a topic of
/// user1's to close, and a moderator, user2.
async fn forum(asks: bool) -> (TestDb, AppState, Model, i32) {
    let (db, st, model) = site().await;
    exec(
        &st,
        &format!(
            "UPDATE ai_agents SET tools = '[[\"CloseTopic\", {{}}, false]]', require_approval = {asks} WHERE id = 9501;
             UPDATE users SET moderator = true WHERE username = 'user2';
             INSERT INTO group_users (group_id, user_id, created_at, updated_at)
               SELECT g, id, now(), now() FROM users, unnest(ARRAY[2, 3]) g WHERE username = 'user2'
               ON CONFLICT DO NOTHING;"
        ),
    )
    .await;
    let topic: i32 = sqlx::query_scalar(
        "INSERT INTO topics (title, fancy_title, slug, user_id, last_post_user_id, category_id, archetype, bumped_at, created_at, updated_at, highest_post_number, posts_count)
         SELECT 'A topic that has run its course', 'A topic that has run its course', 'a-topic-that-has-run-its-course', id, id,
           (SELECT id FROM categories WHERE NOT read_restricted ORDER BY id LIMIT 1), 'regular', now(), now(), now(), 1, 1
         FROM users WHERE username = 'user1' RETURNING id",
    )
    .fetch_one(&st.pool)
    .await
    .unwrap();
    exec(
        &st,
        &format!(
            "INSERT INTO posts (topic_id, user_id, post_number, sort_order, raw, cooked, created_at, updated_at, last_version_at)
             SELECT {topic}, user_id, 1, 1, 'That is all.', '<p>That is all.</p>', now(), now(), now() FROM topics WHERE id = {topic}"
        ),
    )
    .await;
    (db, st, model, topic)
}

fn call(topic: i32, reason: &str) -> &'static str {
    let arguments = json!({ "topic_id": topic, "closed": true, "reason": reason });
    Box::leak(format!("call:c1:close_topic:{arguments}").into_boxed_str())
}

/// The bot is asked to close it: (the conversation, the reply, the
/// reviewable).
async fn requested(st: &AppState, model: &Model, topic: i32, reason: &str) -> (i32, i32, i64) {
    model.lock().unwrap().answers = [
        vec![call(topic, reason)],
        vec!["I have asked."],
        vec!["A title of its own"],
    ]
    .into();
    let question = json!({ "agent_id": 9501, "query": "Close it, please", "username": USER });
    let (told, whole) = pieces(ask(st, "admin", question).await).await;
    assert!(whole, "{told:?}");
    let conversation = topic_id(&told);
    let reply: i32 = sqlx::query_scalar(
        "SELECT id FROM posts WHERE topic_id = $1 ORDER BY post_number DESC LIMIT 1",
    )
    .bind(conversation)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    let id: i64 = sqlx::query_scalar(
        "SELECT id FROM reviewables WHERE type = 'ReviewableAiToolAction' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&st.pool)
    .await
    .unwrap();
    (conversation, reply, id)
}

async fn send(
    st: &AppState,
    username: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (u16, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "test.localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header("Api-Key", "all-key")
        .header("Api-Username", username)
        .body(Body::from(if method == "GET" {
            String::new()
        } else {
            body.to_string()
        }))
        .unwrap();
    let response = discourse_rs::app(st.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

async fn decide(
    st: &AppState,
    who: &str,
    id: i64,
    action: &str,
    post: Option<i32>,
) -> (u16, Value) {
    let version: i32 = sqlx::query_scalar("SELECT version FROM reviewables WHERE id = $1")
        .bind(id)
        .fetch_one(&st.pool)
        .await
        .unwrap();
    let mut body = json!({ "version": version });
    if let Some(post) = post {
        body["post_id"] = json!(post);
    }
    let path = format!("/review/{id}/perform/{action}.json");
    send(st, who, "PUT", &path, body).await
}

/// (status, version, payload)
async fn reviewable(st: &AppState, id: i64) -> (i32, i32, Value) {
    sqlx::query_as("SELECT status, version, payload::jsonb FROM reviewables WHERE id = $1")
        .bind(id)
        .fetch_one(&st.pool)
        .await
        .unwrap()
}

async fn closed(st: &AppState, topic: i32) -> bool {
    sqlx::query_scalar("SELECT closed FROM topics WHERE id = $1")
        .bind(topic)
        .fetch_one(&st.pool)
        .await
        .unwrap()
}

async fn resumes(st: &AppState) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM discourse_rs.jobs WHERE name = 'resume_ai_tool_approval'",
    )
    .fetch_one(&st.pool)
    .await
    .unwrap()
}

async fn resume(st: &AppState, id: i64) {
    tool_approval::resume(st, &json!({ "reviewable_id": id }))
        .await
        .unwrap();
}

async fn raw(st: &AppState, post: i32) -> String {
    sqlx::query_scalar("SELECT raw FROM posts WHERE id = $1")
        .bind(post)
        .fetch_one(&st.pool)
        .await
        .unwrap()
}

/// The last message the model was last sent, as JSON.
fn decision(model: &Model) -> Value {
    let model = model.lock().unwrap();
    let last = model.requests.last().unwrap()["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(last["role"], "user");
    let text = last["content"].as_str().unwrap();
    // The speaker's name may be ahead of what is said.
    serde_json::from_str(&text[text.find('{').unwrap()..]).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn approved_from_its_card_the_tool_runs_and_the_reply_goes_on_once() {
    let (_db, st, model, topic) = forum(true).await;
    let (conversation, reply, id) = requested(&st, &model, topic, "It is over").await;
    assert!(!closed(&st, topic).await);
    let marker = format!("data-ai-tool-approval-reviewable-id='{id}'");
    let said = raw(&st, reply).await;
    assert!(
        said.contains(&marker) && said.contains("I have asked."),
        "{said}"
    );
    let (status, _, payload) = reviewable(&st, id).await;
    assert_eq!(status, 0);
    let requester: i32 = sqlx::query_scalar("SELECT id FROM users WHERE username = $1")
        .bind(USER)
        .fetch_one(&st.pool)
        .await
        .unwrap();
    assert_eq!(payload["agent_name"], "Spec Helper");
    assert_eq!(payload["reason"], "It is over");
    assert_eq!(payload["llm_model_id"], 9501);
    assert_eq!(payload["visibility_user_id"], requester);
    // The model was told that it waits.
    let told = model.lock().unwrap().requests[1].to_string();
    assert!(told.contains("pending_approval"), "{told}");

    let (status, body) = decide(&st, "admin", id, "approve", Some(reply)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["reviewable_perform_result"]["remove_reviewable_ids"],
        json!([id])
    );
    assert!(closed(&st, topic).await);
    assert_eq!(resumes(&st).await, 1);
    let (status, version, payload) = reviewable(&st, id).await;
    assert_eq!((status, version), (1, 1));
    assert_eq!(payload["continuation"]["post_id"], reply);
    // Closed by the bot, as Rails' `acting_user`.
    let by: i32 = sqlx::query_scalar(
        "SELECT user_id FROM posts WHERE topic_id = $1 AND action_code = 'closed.enabled'",
    )
    .bind(topic)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_eq!(by, BOT);

    let before = raw(&st, reply).await;
    model.lock().unwrap().answers = [vec!["The topic", " is closed."]].into();
    let asked = model.lock().unwrap().requests.len();
    resume(&st, id).await;
    resume(&st, id).await;
    assert_eq!(model.lock().unwrap().requests.len(), asked + 1);
    let told = decision(&model);
    assert_eq!(told["tool"], "close_topic");
    assert_eq!(told["decision"], "approved");
    assert_eq!(told["parameters"]["topic_id"], topic);
    assert_eq!(told["result"]["status"], "success");
    let system = model.lock().unwrap().requests[asked]["messages"][0]["content"].to_string();
    assert!(system.contains("do not retry it"), "{system}");
    let now = posts(&st, conversation).await;
    assert_eq!(now.len(), 2);
    assert_eq!(now[1], (BOT, format!("{before}\n\nThe topic is closed.")));
    let prompt: Value = sqlx::query_scalar(
        "SELECT custom_prompt::jsonb FROM post_custom_prompts WHERE post_id = $1",
    )
    .bind(reply)
    .fetch_one(&st.pool)
    .await
    .unwrap();
    let turns = prompt.as_array().unwrap();
    assert!(turns.len() > 2, "{prompt}");
    assert_eq!(turns.last().unwrap()[0], "The topic is closed.");
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_the_tool_does_not_run_and_the_bot_is_told() {
    let (_db, st, model, topic) = forum(true).await;
    let (_, reply, id) = requested(&st, &model, topic, "It is over").await;
    let (status, body) = decide(&st, "admin", id, "reject", Some(reply)).await;
    assert_eq!(status, 200, "{body}");
    assert!(!closed(&st, topic).await);
    let before = raw(&st, reply).await;
    model.lock().unwrap().answers = [vec!["It stays open."]].into();
    resume(&st, id).await;
    let told = decision(&model);
    assert_eq!(told["decision"], "rejected");
    assert_eq!(told["result"], Value::Null);
    assert_eq!(raw(&st, reply).await, format!("{before}\n\nIt stays open."));
    // Settled, it takes no other decision.
    let (status, _) = decide(&st, "admin", id, "approve", Some(reply)).await;
    assert_eq!(status, 403);
    assert!(!closed(&st, topic).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_asked_next_waits_in_its_turn() {
    let (_db, st, model, topic) = forum(true).await;
    let (conversation, reply, first) = requested(&st, &model, topic, "It is over").await;
    decide(&st, "admin", first, "reject", Some(reply)).await;
    model.lock().unwrap().answers = [
        vec![call(topic, "It really is")],
        vec!["I have asked again."],
    ]
    .into();
    resume(&st, first).await;
    let next: i64 = sqlx::query_scalar(
        "SELECT id FROM reviewables WHERE type = 'ReviewableAiToolAction' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&st.pool)
    .await
    .unwrap();
    assert_ne!(next, first);
    let said = raw(&st, reply).await;
    for id in [first, next] {
        assert!(said.contains(&format!("reviewable-id='{id}'")), "{said}");
    }
    let (status, body) = decide(&st, "admin", next, "approve", Some(reply)).await;
    assert_eq!(status, 200, "{body}");
    assert!(closed(&st, topic).await);
    model.lock().unwrap().answers = [vec!["Closed at last."]].into();
    resume(&st, next).await;
    assert_eq!(raw(&st, reply).await, format!("{said}\n\nClosed at last."));
    assert_eq!(posts(&st, conversation).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_that_fails_leaves_it_waiting() {
    let (_db, st, model, topic) = forum(true).await;
    let (_, reply, id) = requested(&st, &model, topic, " ").await;
    let (status, body) = decide(&st, "admin", id, "approve", Some(reply)).await;
    assert_eq!(status, 403);
    let said = body["errors"][0].as_str().unwrap();
    assert!(said.starts_with("Tool execution failed: "), "{said}");
    assert_eq!(resumes(&st).await, 0);
    let (status, version, payload) = reviewable(&st, id).await;
    assert_eq!((status, version), (0, 0));
    assert_eq!(payload.get("continuation"), None);
    // It may still be turned down.
    let (status, _) = decide(&st, "admin", id, "reject", Some(reply)).await;
    assert_eq!(status, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_bots_own_card_and_a_person_settle_it() {
    let (_db, st, model, topic) = forum(true).await;
    let (conversation, reply, id) = requested(&st, &model, topic, "It is over").await;
    let question: i32 =
        sqlx::query_scalar("SELECT id FROM posts WHERE topic_id = $1 AND post_number = 1")
            .bind(conversation)
            .fetch_one(&st.pool)
            .await
            .unwrap();
    // The bot's post without the card, one with it copied by a member, and
    // the bot's in another topic.
    let elsewhere: i32 = sqlx::query_scalar("SELECT id FROM posts WHERE topic_id = $1")
        .bind(topic)
        .fetch_one(&st.pool)
        .await
        .unwrap();
    let marker = format!("<div data-ai-tool-approval-reviewable-id=''{id}''></div>");
    exec(
        &st,
        &format!(
            "UPDATE posts SET raw = '{marker}' WHERE id IN ({question}, {elsewhere});
             UPDATE posts SET user_id = {BOT} WHERE id = {elsewhere};"
        ),
    )
    .await;
    for post in [question, elsewhere, 999_999] {
        let (status, _) = decide(&st, "admin", id, "approve", Some(post)).await;
        assert_eq!(status, 403, "{post}");
    }
    let kept = raw(&st, reply).await;
    exec(
        &st,
        &format!("UPDATE posts SET raw = 'Plain' WHERE id = {reply}"),
    )
    .await;
    let (status, _) = decide(&st, "admin", id, "approve", Some(reply)).await;
    assert_eq!(status, 403);
    sqlx::query("UPDATE posts SET raw = $1 WHERE id = $2")
        .bind(kept)
        .bind(reply)
        .execute(&st.pool)
        .await
        .unwrap();
    // The bot, though it is an admin.
    exec(
        &st,
        &format!("UPDATE users SET admin = true WHERE id = {BOT}"),
    )
    .await;
    let (status, _) = decide(&st, "spec_bot", id, "approve", Some(reply)).await;
    assert_eq!(status, 403);
    // Of no version but the one there is.
    let path = format!("/review/{id}/perform/approve.json");
    let stale = json!({ "version": 7, "post_id": reply });
    let (status, _) = send(&st, "admin", "PUT", &path, stale).await;
    assert_eq!(status, 409);
    // Whoever asked for it does not see the queue.
    let (status, _) = decide(&st, USER, id, "approve", Some(reply)).await;
    assert!(status == 403 || status == 404, "{status}");
    assert!(!closed(&st, topic).await);
    assert_eq!(reviewable(&st, id).await.0, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_reply_goes_on_only_for_who_may_still_read_it() {
    for change in [
        // Whom it was read as is unknown, sees nothing of it, or is a bot.
        "UPDATE reviewables SET payload = (payload::jsonb - 'visibility_user_id')::json WHERE id = $id",
        "UPDATE reviewables SET payload = (payload::jsonb || jsonb_build_object('visibility_user_id', (SELECT id FROM users WHERE username = 'user1')))::json WHERE id = $id",
        "UPDATE reviewables SET payload = (payload::jsonb || '{\"visibility_user_id\": -1}')::json WHERE id = $id",
        // The one who asked is out of the conversation, or whoever sent the
        // question for them is out of the agent's groups.
        "DELETE FROM topic_allowed_users WHERE user_id = (SELECT id FROM users WHERE username = 'user0')",
        "UPDATE ai_agents SET allowed_group_ids = '{}'",
        "UPDATE posts SET deleted_at = now() WHERE id = $reply",
        "UPDATE site_settings SET value = 'f', updated_at = now() WHERE name = 'ai_bot_enabled'",
        "UPDATE reviewables SET status = 0 WHERE id = $id",
    ] {
        let (_db, st, model, topic) = forum(true).await;
        let (_, reply, id) = requested(&st, &model, topic, "It is over").await;
        let (status, _) = decide(&st, "admin", id, "reject", Some(reply)).await;
        assert_eq!(status, 200);
        let sql = change
            .replace("$id", &id.to_string())
            .replace("$reply", &reply.to_string());
        exec(&st, &sql).await;
        let before = raw(&st, reply).await;
        let asked = model.lock().unwrap().requests.len();
        model.lock().unwrap().answers = [vec!["Noted."]].into();
        resume(&st, id).await;
        assert_eq!(model.lock().unwrap().requests.len(), asked, "{change}");
        assert_eq!(raw(&st, reply).await, before, "{change}");
        let payload = reviewable(&st, id).await.2;
        assert_eq!(payload.get("continuation_started_at"), None, "{change}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_queue_shows_it_to_those_who_may_decide() {
    let (_db, st, model, topic) = forum(true).await;
    let (conversation, _, id) = requested(&st, &model, topic, "It is over").await;
    let listed = async |who: &str| -> bool {
        let (status, body) = send(&st, who, "GET", "/review.json", Value::Null).await;
        assert_eq!(status, 200, "{body}");
        let of = body["reviewables"].as_array().unwrap();
        of.iter().any(|r| r["id"] == id)
    };
    let (status, body) = send(
        &st,
        "admin",
        "GET",
        &format!("/review/{id}.json"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 200);
    let r = &body["reviewable"];
    assert_eq!(r["type"], "ReviewableAiToolAction");
    assert_eq!(r["tool_name"], "close_topic");
    assert_eq!(r["tool_parameters"]["reason"], "It is over");
    assert_eq!(r["payload"]["agent_name"], "Spec Helper");
    assert_eq!(r["topic_id"], conversation);
    assert_eq!(r["cooked"], "<p>Close it, please</p>");
    let actions: Vec<&str> = body["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["label"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["Approve", "Reject"]);
    assert!(listed("admin").await);
    // A message is not for a moderator who is not in it.
    assert!(!listed("user2").await);
    exec(
        &st,
        &format!(
            "UPDATE topics SET archetype = 'regular', category_id = (SELECT category_id FROM topics WHERE id = {topic}) WHERE id = {conversation}"
        ),
    )
    .await;
    assert!(listed("user2").await);
    // Nor is a tool that only admins may allow.
    exec(
        &st,
        &format!("UPDATE reviewables SET reviewable_by_moderator = false WHERE id = {id}"),
    )
    .await;
    assert!(!listed("user2").await);
    assert!(listed("admin").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_need_not_ask_closes_what_who_it_answers_may() {
    let (_db, st, model, topic) = forum(false).await;
    for (who, reason, done) in [
        (USER, "Mine to close?", false),
        ("user2", "It is over", true),
    ] {
        model.lock().unwrap().answers = [
            vec![call(topic, reason)],
            vec!["That is that."],
            vec!["A title of its own"],
        ]
        .into();
        let question = json!({ "agent_id": 9501, "query": "Close it, please", "username": who });
        let (_, whole) = pieces(ask(&st, "admin", question).await).await;
        assert!(whole);
        assert_eq!(closed(&st, topic).await, done, "{who}");
    }
    let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM reviewables")
        .fetch_one(&st.pool)
        .await
        .unwrap();
    assert_eq!(waiting, 0);
}

/// The agent is given `class`, and its next call is of `name`.
async fn equip(st: &AppState, model: &Model, class: &str, name: &str, arguments: Value) {
    exec(
        st,
        &format!(
            "UPDATE ai_agents SET tools = '[[\"{class}\", {{}}, false]]', updated_at = now() WHERE id = 9501"
        ),
    )
    .await;
    let call = Box::leak(format!("call:c1:{name}:{arguments}").into_boxed_str());
    model.lock().unwrap().answers = [
        vec![&*call],
        vec!["That is that."],
        vec!["A title of its own"],
    ]
    .into();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_topic_the_bot_may_not_delete_is_not_said_to_be_gone() {
    let (_db, st, model, topic) = forum(true).await;
    exec(
        &st,
        &format!("UPDATE users SET trust_level = 2 WHERE id = {BOT}"),
    )
    .await;
    let arguments = json!({ "topic_id": topic, "deleted": true, "reason": "Spam" });
    equip(&st, &model, "DeleteTopic", "delete_topic", arguments).await;
    let question = json!({ "agent_id": 9501, "query": "Delete it, please", "username": USER });
    let (told, whole) = pieces(ask(&st, "admin", question).await).await;
    assert!(whole, "{told:?}");
    let id: i64 = sqlx::query_scalar("SELECT id FROM reviewables ORDER BY id DESC LIMIT 1")
        .fetch_one(&st.pool)
        .await
        .unwrap();
    let gone = async || -> bool {
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM topics WHERE id = $1")
            .bind(topic)
            .fetch_one(&st.pool)
            .await
            .unwrap()
    };
    let (status, body) = decide(&st, "admin", id, "approve", None).await;
    assert_eq!(status, 403, "{body}");
    assert!(!gone().await);
    assert_eq!(reviewable(&st, id).await.0, 0);
    // Once the bot may, the same request goes through.
    exec(
        &st,
        &format!("UPDATE users SET trust_level = 4 WHERE id = {BOT}"),
    )
    .await;
    let (status, body) = decide(&st, "admin", id, "approve", None).await;
    assert_eq!(status, 200, "{body}");
    assert!(gone().await);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_asking_a_tool_does_what_who_it_answers_may() {
    let (_db, st, model, topic) = forum(false).await;
    exec(
        &st,
        &format!("UPDATE users SET moderator = true WHERE id = {BOT}"),
    )
    .await;
    let post: i32 = sqlx::query_scalar("SELECT id FROM posts WHERE topic_id = $1")
        .bind(topic)
        .fetch_one(&st.pool)
        .await
        .unwrap();
    let raw = "That is all, as the bot has put it.";
    let of_topic = format!("FROM topics WHERE id = {topic}");
    let of_post = format!("FROM posts WHERE id = {post}");
    for (class, name, arguments, done) in [
        (
            "EditPost",
            "edit_post",
            json!({ "post_id": post, "raw": raw, "edit_reason": "Clearer" }),
            format!("SELECT raw = '{raw}' {of_post}"),
        ),
        (
            "LockPost",
            "lock_post",
            json!({ "post_id": post, "locked": true, "reason": "Heated" }),
            format!("SELECT locked_by_id IS NOT NULL {of_post}"),
        ),
        (
            "SetTopicTimer",
            "set_topic_timer",
            json!({ "topic_id": topic, "timer_type": "close", "duration_hours": 2, "reason": "Soon" }),
            format!("SELECT EXISTS (SELECT 1 FROM topic_timers WHERE timerable_id = {topic})"),
        ),
        (
            "SetSlowMode",
            "set_slow_mode",
            json!({ "topic_id": topic, "slow_mode_seconds": 600, "notice": "Calm", "reason": "Heated" }),
            format!(
                "SELECT slow_mode_seconds = 600 AND EXISTS \
                   (SELECT 1 FROM topic_slow_modes WHERE topic_id = {topic} AND notice = 'Calm') {of_topic}"
            ),
        ),
        (
            "MovePosts",
            "move_posts",
            json!({ "topic_id": topic, "post_ids": [post], "new_title": "A discussion of its own",
                    "category_id": 4, "reason": "Off topic" }),
            "SELECT EXISTS (SELECT 1 FROM topics WHERE title = 'A discussion of its own')"
                .to_string(),
        ),
        (
            "UnlistTopic",
            "unlist_topic",
            json!({ "topic_id": topic, "unlisted": true, "reason": "Quiet" }),
            format!("SELECT NOT visible {of_topic}"),
        ),
        (
            "DeleteTopic",
            "delete_topic",
            json!({ "topic_id": topic, "deleted": true, "reason": "Spam" }),
            format!("SELECT deleted_at IS NOT NULL {of_topic}"),
        ),
    ] {
        for (who, may) in [(USER, false), ("user2", true)] {
            equip(&st, &model, class, name, arguments.clone()).await;
            let question = json!({ "agent_id": 9501, "query": "Do it, please", "username": who });
            let (told, whole) = pieces(ask(&st, "admin", question).await).await;
            assert!(whole, "{name}: {told:?}");
            let is: bool = sqlx::query_scalar(&done).fetch_one(&st.pool).await.unwrap();
            assert_eq!(is, may, "{name} for {who}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn suspending_someone_is_always_asked_about_once_it_makes_sense() {
    // An agent that need not ask for its other tools.
    let (_db, st, model, _) = forum(false).await;
    let asked = async |arguments: Value| -> i64 {
        equip(&st, &model, "SuspendUser", "suspend_user", arguments).await;
        let question = json!({ "agent_id": 9501, "query": "Suspend them", "username": "user2" });
        let (told, whole) = pieces(ask(&st, "admin", question).await).await;
        assert!(whole, "{told:?}");
        sqlx::query_scalar("SELECT count(*) FROM reviewables")
            .fetch_one(&st.pool)
            .await
            .unwrap()
    };
    for wrong in [
        json!({ "username": "nobody_here", "duration_days": 3, "reason": "Spam" }),
        json!({ "username": "user1", "duration_days": 3, "reason": " " }),
        json!({ "username": "user1", "duration_days": 0, "reason": "Spam" }),
        json!({ "username": "user1", "duration_days": 36501, "reason": "Spam" }),
    ] {
        assert_eq!(asked(wrong.clone()).await, 0, "{wrong}");
    }
    let right = json!({ "username": "user1", "duration_days": 3, "reason": "Spam" });
    assert_eq!(asked(right).await, 1);
    let suspended: i64 =
        sqlx::query_scalar("SELECT count(*) FROM users WHERE suspended_till IS NOT NULL")
            .fetch_one(&st.pool)
            .await
            .unwrap();
    assert_eq!(suspended, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_could_only_fail_is_answered_and_not_queued() {
    let (_db, st, model, topic) = forum(true).await;
    exec(
        &st,
        "INSERT INTO tags (name, slug, created_at, updated_at) VALUES ('taken', 'taken', now(), now())",
    )
    .await;
    exec(
        &st,
        "UPDATE site_settings SET value = 't', updated_at = now() WHERE name = 'tagging_enabled'",
    )
    .await;
    let asked = async |who: &str, class: &str, name: &str, arguments: Value| -> i64 {
        equip(&st, &model, class, name, arguments).await;
        let question = json!({ "agent_id": 9501, "query": "Do it, please", "username": who });
        let (told, whole) = pieces(ask(&st, "admin", question).await).await;
        assert!(whole, "{told:?}");
        sqlx::query_scalar("SELECT count(*) FROM reviewables")
            .fetch_one(&st.pool)
            .await
            .unwrap()
    };
    let new_tag = json!({ "name": "fresh", "reason": "Wanted" });
    let taken = json!({ "name": "Taken", "reason": "Wanted" });
    let unchanged = json!({ "name": "taken", "reason": "Wanted" });
    let nowhere = json!({ "topic_id": topic, "category_id": 987654, "reason": "Wanted" });
    for (who, class, name, arguments, queued) in [
        // A member may not make tags, and isn't told which there are.
        (USER, "CreateTag", "create_tag", new_tag.clone(), 0),
        ("admin", "CreateTag", "create_tag", taken, 0),
        ("admin", "EditTag", "edit_tag", unchanged, 0),
        (
            "admin",
            "ChangeTopicCategory",
            "change_topic_category",
            nowhere,
            0,
        ),
        ("admin", "CreateTag", "create_tag", new_tag, 1),
    ] {
        assert_eq!(
            asked(who, class, name, arguments.clone()).await,
            queued,
            "{who} {arguments}"
        );
    }
}
