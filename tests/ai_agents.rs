//! discourse-ai's agents admin past what parity/writes/ai_agents records:
//! the AI users group kept as it should be, and what a refused import
//! leaves behind.

use crate::common;

use common::chat_client::Client;
use common::{TestDb, config, state};
use discourse_rs::config::RailsEnv;

const BASE: &str = "/admin/plugins/discourse-ai/ai-agents";

async fn admin(db: &TestDb) -> Client {
    common::set_setting(&db.pool, "discourse_ai_enabled", 5, "t").await;
    Client::logged_in(
        state(db.pool.clone(), config(RailsEnv::Test, &[])).await,
        "admin",
    )
    .await
}

#[tokio::test]
async fn bot_users_share_one_group_put_back_when_changed() {
    let db = TestDb::new().await;
    let mut admin = admin(&db).await;
    let (status, body) = admin
        .request("POST", &format!("{BASE}/-1/create-user.json"), "")
        .await;
    assert_eq!(status, 200, "{body}");
    sqlx::query(
        "UPDATE groups SET visibility_level = 0, bio_raw = 'Ours' WHERE name = 'discourse_ai_users'",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (status, body) = admin
        .request("POST", &format!("{BASE}/-2/create-user.json"), "")
        .await;
    assert_eq!(status, 200, "{body}");
    let groups: Vec<(i32, String, i64)> = sqlx::query_as(
        "SELECT visibility_level, bio_raw, \
             (SELECT count(*) FROM users u WHERE u.flair_group_id = g.id) \
         FROM groups g WHERE name = 'discourse_ai_users'",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(groups, [(3, "Ours".to_string(), 2)]);
}

#[tokio::test]
async fn a_refused_import_leaves_nothing() {
    let db = TestDb::new().await;
    let mut admin = admin(&db).await;
    // The custom tool is saved before the agent is found invalid.
    let (status, body) = admin
        .request(
            "POST",
            &format!("{BASE}/import.json"),
            "agent[name]=No+text&custom_tools[][tool_name]=fresh&custom_tools[][name]=Fresh\
             &custom_tools[][description]=d&custom_tools[][summary]=s&custom_tools[][script]=x\
             &custom_tools[][parameters][][name]=q&custom_tools[][parameters][][type]=string",
        )
        .await;
    assert_eq!(status, 422, "{body}");
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM ai_tools) + \
             (SELECT count(*) FROM ai_agents WHERE name = 'No text')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn the_file_routes_have_no_actions() {
    let db = TestDb::new().await;
    let mut admin = admin(&db).await;
    let (status, _) = admin.get(&format!("{BASE}/-1/files/status.json")).await;
    assert_eq!(status, 404);
    let (status, _) = admin
        .request(
            "PUT",
            &format!("{BASE}/-1/files/remove.json"),
            "upload_id=1",
        )
        .await;
    assert_eq!(status, 404);
}
