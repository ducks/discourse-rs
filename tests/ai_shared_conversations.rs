//! What parity/writes/ai_bot/share_* can't record of a shared
//! conversation: how long its page is kept, that the page's own files
//! load for a visitor, the limit on sharing and the job that follows.

use crate::common;

use common::chat_client::Client;
use common::{TestDb, config, set_setting, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use discourse_rs::plugins::ai::ai_bot::sharing;
use serde_json::json;

const PATH: &str = "/discourse-ai/ai-bot/shared-ai-conversations";

/// user1's conversation with a bot, which members may share.
async fn site(rate_limits: bool) -> (TestDb, AppState) {
    let db = TestDb::new().await;
    sqlx::raw_sql(
        "INSERT INTO users (id, username, username_lower, trust_level, active, approved, interactive_bot, created_at, updated_at)
           VALUES (-9501, 'spec_bot', 'spec_bot', 4, true, true, true, now(), now());
         INSERT INTO user_options (user_id) VALUES (-9501);
         INSERT INTO user_profiles (user_id) VALUES (-9501);
         INSERT INTO user_stats (user_id, new_since) VALUES (-9501, now());
         INSERT INTO ai_agents (id, name, description, system_prompt, allowed_group_ids, enabled, tools, allow_personal_messages, user_id, created_at, updated_at)
           VALUES (9501, 'Spec Helper', 'Helps', 'You help.', '{10}', true, '[]', true, -9501, now(), now());
         INSERT INTO topics (id, title, fancy_title, slug, user_id, last_post_user_id, archetype, subtype, bumped_at, created_at, updated_at, posts_count, highest_post_number, highest_staff_post_number)
           SELECT 99501, 'A <talk> with the bot', 'A talk', 'a-talk', id, -9501, 'private_message', 'user_to_user', now(), now(), now(), 2, 2, 2 FROM users WHERE username = 'user1';
         INSERT INTO topic_allowed_users (topic_id, user_id, created_at, updated_at)
           SELECT 99501, id, now(), now() FROM users WHERE username = 'user1' OR id = -9501;
         INSERT INTO posts (id, topic_id, user_id, post_number, raw, cooked, created_at, updated_at, last_version_at, sort_order)
           SELECT 99501, 99501, id, 1, 'Hello', '<p>Hello</p>', now(), now(), now(), 1 FROM users WHERE username = 'user1';
         INSERT INTO posts (id, topic_id, user_id, post_number, raw, cooked, created_at, updated_at, last_version_at, sort_order)
           VALUES (99502, 99501, -9501, 2, 'Hi', '<p>Hi <b>there</b></p>', now(), now(), now(), 2);
         INSERT INTO post_custom_fields (post_id, name, value, created_at, updated_at)
           VALUES (99502, 'ai_agent_id', '9501', now(), now());",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    set_setting(&db.pool, "discourse_ai_enabled", 5, "t").await;
    set_setting(&db.pool, "ai_bot_enabled", 5, "t").await;
    set_setting(&db.pool, "ai_bot_allowed_groups", 20, "10").await;
    set_setting(&db.pool, "ai_bot_public_sharing_allowed_groups", 20, "10").await;
    let mut config = config(RailsEnv::Test, &[]);
    config.rate_limits = rate_limits;
    let state = state(db.pool.clone(), config).await;
    (db, state)
}

async fn share(user: &mut Client) -> String {
    let (status, body) = user.request("POST", PATH, "topic_id=99501").await;
    assert_eq!(status, 200, "{body}");
    body["share_key"].as_str().unwrap().to_string()
}

async fn visitor(state: &AppState) -> Client {
    Client::logged_in(state.clone(), "nobody_by_this_name").await
}

/// The path in the first `attribute="` before `end`.
fn link<'a>(html: &'a str, attribute: &str, end: &str) -> &'a str {
    let until = html.find(end).unwrap() + end.len();
    let from = html[..until].rfind(&format!("{attribute}=\"")).unwrap() + attribute.len() + 2;
    &html[from..until]
}

#[tokio::test]
async fn a_visitor_reads_the_page_and_its_files_load() {
    let (_db, st) = site(false).await;
    let mut user = Client::logged_in(st.clone(), "user1").await;
    let key = share(&mut user).await;
    assert_eq!(key.len(), 22);

    let mut visitor = visitor(&st).await;
    let (status, headers, html) = visitor.page_with_headers(&format!("{PATH}/{key}")).await;
    assert_eq!(status, 200);
    assert_eq!(headers["cache-control"], "max-age=60, public");
    assert_eq!(headers["x-robots-tag"], "noindex");
    assert!(html.contains("<p>Hi <b>there</b></p>"));
    assert!(html.contains("Spec Helper"));
    assert!(!html.contains("A <talk>"));

    for (path, kind) in [
        (link(&html, "href", "/share.css"), "text/css; charset=utf-8"),
        (
            link(&html, "src", "/highlight.js"),
            "application/javascript; charset=utf-8",
        ),
    ] {
        let (status, headers, body) = visitor.page_with_headers(path).await;
        assert_eq!(status, 200, "{path}");
        assert_eq!(headers["content-type"], kind);
        assert_eq!(
            headers["cache-control"],
            "max-age=31556952, public, immutable"
        );
        assert!(body.len() > 1000);
    }
    assert_eq!(
        visitor.page(&format!("{PATH}/asset/1/other.js")).await.0,
        404
    );
}

#[tokio::test]
async fn the_files_load_where_the_page_needs_a_login() {
    let (db, st) = site(false).await;
    set_setting(&db.pool, "login_required", 5, "t").await;
    let mut visitor = visitor(&st).await;
    let (status, css) = visitor.page(&format!("{PATH}/asset/1/share.css")).await;
    assert_eq!(status, 200);
    assert!(css.contains("--shadow-header"));
}

#[tokio::test]
async fn sharing_is_limited_to_ten_a_minute() {
    let (_db, st) = site(true).await;
    let mut user = Client::logged_in(st, "user1").await;
    let key = share(&mut user).await;
    for _ in 1..10 {
        assert_eq!(share(&mut user).await, key);
    }
    let (status, body) = user.request("POST", PATH, "topic_id=99501").await;
    assert_eq!((status, &body["error_type"]), (429, &json!("rate_limit")));
}

/// Secure uploads aren't ported: the job has nothing to do without them,
/// and says so where the conversation has some.
#[tokio::test]
async fn the_upload_security_job_refuses_only_secure_uploads() {
    let (db, st) = site(false).await;
    let mut user = Client::logged_in(st.clone(), "user1").await;
    share(&mut user).await;
    let args: serde_json::Value = sqlx::query_scalar(
        "SELECT args FROM discourse_rs.jobs WHERE name = 'shared_conversation_adjust_upload_security'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sharing::adjust_upload_security(&st, &args).await.unwrap();
    let gone = json!({"target_id": 99501, "target_type": "Topic"});
    sharing::adjust_upload_security(&st, &gone).await.unwrap();

    sqlx::raw_sql(
        "INSERT INTO uploads (user_id, original_filename, filesize, url, secure, access_control_post_id, created_at, updated_at)
           VALUES (-1, 'a.png', 1, '/uploads/default/a.png', true, 99502, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    for args in [&args, &gone] {
        assert!(sharing::adjust_upload_security(&st, args).await.is_err());
    }
    let missing = json!({"conversation_id": 0});
    sharing::adjust_upload_security(&st, &missing)
        .await
        .unwrap();
}

/// The activity tab, and `userActivity.sharedAiConversations`' guard.
#[tokio::test]
async fn the_shares_are_in_their_owners_activity() {
    let (db, st) = site(false).await;
    let path = "/u/user1/activity/shared-ai-conversations";
    let tab = "user-nav__activity-shared-conversations";
    let mut user = Client::logged_in(st.clone(), "user1").await;
    let key = share(&mut user).await;
    let (status, _, page) = user.page_with_headers(path).await;
    assert_eq!(status, 200);
    for part in [tab, "id=\"shared-conversations-data\"", "ai-share.js", &key] {
        assert!(page.contains(part), "{part}");
    }

    // An admin has the list without the keys to take shares back.
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, _, page) = admin.page_with_headers(path).await;
    assert_eq!(status, 200);
    assert!(page.contains("\"can_manage\":false") && !page.contains("\"share_key\""));

    for name in ["user2", "nobody_by_this_name"] {
        let mut other = Client::logged_in(st.clone(), name).await;
        let (status, headers, _) = other.page_with_headers(path).await;
        assert_eq!(status, 302, "{name}");
        let to = headers["location"].to_str().unwrap();
        assert!(to.ends_with("/u/user1/activity"), "{to}");
        let (_, _, page) = other.page_with_headers("/u/user1/activity").await;
        assert!(!page.contains(tab), "{name}");
    }

    set_setting(&db.pool, "discourse_ai_enabled", 5, "f").await;
    assert_eq!(user.page_with_headers(path).await.0, 302);
    assert!(
        !user
            .page_with_headers("/u/user1/activity")
            .await
            .2
            .contains(tab)
    );
}

/// AiShareButton is on the bot's posts in a message, for anyone in it;
/// the sidebar's Share only for those who may share publicly.
#[tokio::test]
async fn a_reply_has_the_share_button() {
    let (db, st) = site(false).await;
    let mut user = Client::logged_in(st.clone(), "user1").await;
    let (status, _, page) = user.page_with_headers("/t/a-talk/99501").await;
    assert_eq!(status, 200);
    assert_eq!(page.matches("post-action-menu__share-ai").count(), 1);
    assert!(page.contains("\"may_share\":true"));

    set_setting(&db.pool, "ai_bot_public_sharing_allowed_groups", 20, "").await;
    let (_, _, page) = user.page_with_headers("/t/a-talk/99501").await;
    assert_eq!(page.matches("post-action-menu__share-ai").count(), 1);
    assert!(page.contains("\"may_share\":false"));
    let (_, _, page) = user
        .page_with_headers("/discourse-ai/ai-bot/conversations")
        .await;
    assert!(!page.contains("ai-share.js"));
}
