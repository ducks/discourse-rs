//! Bot roles past what parity/writes/admin_users/bot_role_* records, from
//! spec/requests/bot_admin_confirmations_controller_spec.rb,
//! spec/requests/bot_role_principal_expiry_spec.rb and
//! spec/jobs/expire_bot_roles_spec.rb.

use crate::common;

use common::chat_client::Client;
use common::{TestDb, config, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use serde_json::Value;

const BOT: i32 = -9101;

async fn exec(db: &TestDb, sql: &str) {
    sqlx::raw_sql(sql).execute(&db.pool).await.unwrap();
}

async fn site(db: &TestDb) -> AppState {
    exec(
        db,
        "INSERT INTO users (id, username, username_lower, trust_level, admin, moderator, active, approved, \
                            interactive_bot, created_at, updated_at) \
         VALUES (-9101, 'role_bot', 'role_bot', 1, false, false, true, true, true, now(), now()); \
         INSERT INTO user_stats (user_id, new_since) VALUES (-9101, now()); \
         INSERT INTO user_emails (user_id, email, \"primary\", created_at, updated_at) \
         VALUES (-9101, 'role-bot@does-not-exist.invalid', true, now(), now())",
    )
    .await;
    state(db.pool.clone(), config(RailsEnv::Test, &[])).await
}

async fn is_admin(db: &TestDb) -> bool {
    sqlx::query_scalar("SELECT admin FROM users WHERE id = $1")
        .bind(BOT)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn ask(admin: &mut Client, params: &str) {
    let (status, body) = admin
        .request(
            "PUT",
            &format!("/admin/users/{BOT}/bot_roles/admin.json"),
            params,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["email_confirmation_required"], true, "{body}");
}

/// The link of the newest confirmation email's job.
async fn link(db: &TestDb) -> String {
    let args: Value = sqlx::query_scalar(
        "SELECT args::jsonb FROM discourse_rs.jobs WHERE name = 'bot_admin_confirmation_email' \
         ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    format!(
        "/u/confirm-bot-admin/{}.json",
        args["token"].as_str().unwrap()
    )
}

#[tokio::test]
async fn the_confirmation_email_links_to_the_page() {
    let db = TestDb::new().await;
    let st = site(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    ask(
        &mut admin,
        "timeframe=custom&expires_at=2199-01-01T09:45:00%2B11:00",
    )
    .await;
    let link = link(&db).await;
    discourse_rs::jobs::drain(&st).await.unwrap();
    let mail = st.mailer.sent().pop().expect("the email");
    let text = format!("{mail:?}");
    assert!(text.contains(link.trim_end_matches(".json")), "{text}");
    assert!(text.contains("2198-12-31 22:45:00 UTC"), "{text}");
    assert!(text.contains("role_bot"), "{text}");
    let logs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM email_logs WHERE email_type = 'bot_admin_confirmation_message'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(logs, 1);
}

#[tokio::test]
async fn only_the_latest_request_counts() {
    let db = TestDb::new().await;
    let mut admin = Client::logged_in(site(&db).await, "admin").await;
    ask(&mut admin, "timeframe=week").await;
    let first = link(&db).await;
    ask(&mut admin, "timeframe=day").await;
    let second = link(&db).await;
    assert_eq!(admin.request("POST", &first, "").await.0, 410);
    assert!(!is_admin(&db).await);
    assert_eq!(admin.request("POST", &second, "").await.0, 200);
    assert!(is_admin(&db).await);
    let timeframe: String = sqlx::query_scalar("SELECT timeframe FROM bot_role_grants")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(timeframe, "day");
}

#[tokio::test]
async fn the_link_is_the_asking_admins_alone() {
    let db = TestDb::new().await;
    let st = site(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    ask(&mut admin, "timeframe=week").await;
    let link = link(&db).await;
    let mut other = Client::logged_in(st, "user1").await;
    assert_eq!(other.request("POST", &link, "").await.0, 403);
    // A new address, then no longer an admin: the link is dead.
    exec(
        &db,
        "UPDATE user_emails SET email = 'moved@example.com' WHERE user_id = 1",
    )
    .await;
    assert_eq!(admin.request("POST", &link, "").await.0, 410);
    ask(&mut admin, "timeframe=week").await;
    let link = self::link(&db).await;
    exec(&db, "UPDATE users SET admin = false WHERE id = 1").await;
    assert_eq!(admin.request("POST", &link, "").await.0, 403);
    assert!(!is_admin(&db).await);
}

#[tokio::test]
async fn a_revoke_cancels_a_pending_change() {
    let db = TestDb::new().await;
    let mut admin = Client::logged_in(site(&db).await, "admin").await;
    ask(&mut admin, "timeframe=day").await;
    let grant = link(&db).await;
    assert_eq!(admin.request("POST", &grant, "").await.0, 200);
    ask(&mut admin, "timeframe=forever").await;
    let change = link(&db).await;
    let path = format!("/admin/users/{BOT}/bot_roles/admin.json");
    assert_eq!(admin.request("DELETE", &path, "").await.0, 204);
    assert_eq!(admin.request("POST", &change, "").await.0, 410);
    assert!(!is_admin(&db).await);
}

#[tokio::test]
async fn a_due_role_is_refused_while_read_only() {
    let db = TestDb::new().await;
    let st = site(&db).await;
    exec(
        &db,
        "UPDATE users SET admin = true WHERE id = -9101; \
         INSERT INTO bot_role_grants (user_id, role, granted_by_id, timeframe, expires_at, created_at, updated_at) \
         VALUES (-9101, 0, 1, 'day', now() - interval '1 minute', now() - interval '1 day', now()); \
         INSERT INTO api_keys (key_hash, truncated_key, user_id, created_by_id, description, scope_mode, created_at, updated_at) \
         VALUES (encode(sha256('bot-key'), 'hex'), 'bot-', -9101, 1, 'bot', 0, now(), now())",
    )
    .await;
    let get = || async {
        use tower::ServiceExt;
        let request = axum::http::Request::builder()
            .uri("/categories.json")
            .header("host", "test.localhost")
            .header("api-key", "bot-key")
            .body(axum::body::Body::empty())
            .unwrap();
        discourse_rs::app(st.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status()
    };
    let mut conn = db.pool.acquire().await.unwrap();
    discourse_rs::readonly::set_key(&mut conn, "readonly_mode:user")
        .await
        .unwrap();
    assert_eq!(get().await, 403);
    assert!(is_admin(&db).await);
    discourse_rs::readonly::disable(&mut conn, &st.bus, "readonly_mode:user")
        .await
        .unwrap();
    assert_eq!(get().await, 200);
    assert!(!is_admin(&db).await);
}
