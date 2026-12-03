//! Admin::UsersController#new_bot and #create_bot (User::CreateBot), from
//! spec/requests/admin/bots_controller_spec.rb and chat's
//! admin_users_bots_spec.rb.

use crate::common;

use common::chat_client::Client;
use common::{TestDb, config, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;

async fn site(db: &TestDb) -> AppState {
    state(db.pool.clone(), config(RailsEnv::Test, &[])).await
}

async fn exec(db: &TestDb, sql: &str) {
    sqlx::query(sql).execute(&db.pool).await.unwrap();
}

async fn count(db: &TestDb, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&db.pool).await.unwrap()
}

const BOT: &str = "bot[name]=Release+helper&bot[username]=release_helper&bot[trust_level]=0";

#[tokio::test]
async fn new_bot_answers_admins_the_form_defaults() {
    let db = TestDb::new().await;
    let st = site(&db).await;
    common::set_setting(&db.pool, "default_trust_level", 3, "2").await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, body) = admin.get("/admin/users/bots/new.json").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        serde_json::json!({"default_trust_level": 2, "name_required": false})
    );
    common::set_setting(&db.pool, "full_name_requirement", 7, "required_at_signup").await;
    let (_, body) = admin.get("/admin/users/bots/new.json").await;
    assert_eq!(body["name_required"], true, "{body}");

    // ensure_admin: a moderator is refused, anyone else not found.
    exec(
        &db,
        "UPDATE users SET moderator = TRUE WHERE username = 'user2'",
    )
    .await;
    let mut moderator = Client::logged_in(st.clone(), "user2").await;
    let (status, body) = moderator.get("/admin/users/bots/new.json").await;
    assert_eq!(status, 403, "{body}");
    let (status, _) = moderator.page("/admin/users/bots/new").await;
    assert_eq!(status, 403);
    let mut member = Client::logged_in(st, "user1").await;
    let (status, _) = member.get("/admin/users/bots/new.json").await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn create_bot_makes_an_unprivileged_account() {
    let db = TestDb::new().await;
    let st = site(&db).await;
    common::set_setting(&db.pool, "default_trust_level", 3, "4").await;
    let before = count(&db, "SELECT min(id)::int8 FROM users").await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let admin_id: i32 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let (status, body) = admin
        .request(
            "POST",
            "/admin/users/bots.json",
            &format!("{BOT}&bot[admin]=true&bot[id]=-9999&id=-9999&username=outside&admin=true"),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    let user = &body["user"];
    let id = user["id"].as_i64().unwrap();
    // BotUser#next_id: below every user and FIRST_ID.
    assert_eq!(id, before.min(-1200) - 1);
    assert_eq!(user["username"], "release_helper");
    assert_eq!(user["trust_level"], 0);
    assert_eq!(user["admin"], false);
    assert_eq!(user["moderator"], false);
    assert_eq!(user["active"], true);
    assert!(body.get("key").is_none(), "{body}");
    let row: (bool, bool, Option<i32>, bool, String) = sqlx::query_as(
        "SELECT u.active, u.approved, u.approved_by_id, u.admin, e.email FROM users u \
         JOIN user_emails e ON e.user_id = u.id WHERE u.id = $1",
    )
    .bind(id as i32)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(row.0 && row.1 && !row.3);
    assert_eq!(row.2, Some(admin_id));
    assert!(
        regex::Regex::new(r"\A[0-9a-f]{32}@does-not-exist\.invalid\z")
            .unwrap()
            .is_match(&row.4),
        "{}",
        row.4
    );
    let floor: String = sqlx::query_scalar(
        "SELECT value FROM plugin_store_rows WHERE plugin_name = 'core' AND key = 'bot_user_id_floor'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(floor, id.to_string());
    // log_bot_creation
    let log: (i32, Option<i32>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT acting_user_id, target_user_id, subject, details FROM user_histories WHERE action = 136",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        log,
        (
            admin_id,
            Some(id as i32),
            Some("release_helper".into()),
            Some("trust_level: 0\ninteractive_bot: false".into())
        )
    );

    // A second bot takes the next id down; a taken username is the
    // model's error and creates nothing.
    let (status, body) = admin.request("POST", "/admin/users/bots.json", BOT).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["errors"][0], "Username must be unique", "{body}");
    let (status, body) = admin
        .request("POST", "/admin/users/bots.json", "bot[username]=second_bot")
        .await;
    assert_eq!(status, 201, "{body}");
    // The failed attempt reserved an id too.
    assert_eq!(body["user"]["id"].as_i64().unwrap(), id - 2);
    // Without a trust level, the site's default.
    assert_eq!(body["user"]["trust_level"], 4);
}

#[tokio::test]
async fn create_bot_refuses_bad_params() {
    let db = TestDb::new().await;
    let st = site(&db).await;
    let users = count(&db, "SELECT count(*) FROM users").await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    // params.expect(bot: ...): no envelope, a string, nothing permitted.
    for body in ["username=outside", "bot=release_helper", "bot[admin]=true"] {
        let (status, json) = admin.request("POST", "/admin/users/bots.json", body).await;
        assert_eq!(status, 400, "{body}: {json}");
    }
    let (status, json) = admin
        .request(
            "POST",
            "/admin/users/bots.json",
            &format!("{BOT}&key=a-key"),
        )
        .await;
    assert_eq!(status, 400, "{json}");
    // The contract.
    let (status, json) = admin
        .request(
            "POST",
            "/admin/users/bots.json",
            "bot[username]=&bot[trust_level]=5",
        )
        .await;
    assert_eq!(status, 422, "{json}");
    assert_eq!(
        json["errors"],
        serde_json::json!([
            "Username can't be blank",
            "Trust level is not included in the list"
        ])
    );
    common::set_setting(&db.pool, "full_name_requirement", 7, "required_at_signup").await;
    let (status, json) = admin
        .request(
            "POST",
            "/admin/users/bots.json",
            "bot[username]=nameless&bot[name]=+",
        )
        .await;
    assert_eq!(status, 422, "{json}");
    assert_eq!(json["errors"], serde_json::json!(["Name can't be blank"]));
    // The model: the username's format.
    let (status, json) = admin
        .request(
            "POST",
            "/admin/users/bots.json",
            "bot[username]=a&bot[name]=A",
        )
        .await;
    assert_eq!(status, 422, "{json}");
    assert!(
        json["errors"][0]
            .as_str()
            .unwrap()
            .starts_with("Username must be at least"),
        "{json}"
    );
    // An archived site.
    common::set_setting(&db.pool, "site_archived", 5, "t").await;
    let (status, json) = admin
        .request(
            "POST",
            "/admin/users/bots.json",
            &format!("{BOT}&bot[name]=A"),
        )
        .await;
    assert_eq!(status, 503, "{json}");
    assert_eq!(json["error_type"], "site_archived");
    assert_eq!(count(&db, "SELECT count(*) FROM users").await, users);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM user_histories WHERE action = 136"
        )
        .await,
        0
    );

    // AdminConstraint: moderators and members have no route.
    exec(
        &db,
        "UPDATE users SET moderator = TRUE WHERE username = 'user2'",
    )
    .await;
    for username in ["user2", "user1"] {
        let mut other = Client::logged_in(st.clone(), username).await;
        let (status, _) = other.request("POST", "/admin/users/bots.json", BOT).await;
        assert_eq!(status, 404, "{username}");
    }
    assert_eq!(count(&db, "SELECT count(*) FROM users").await, users);
}

#[tokio::test]
async fn create_bot_with_an_api_key_and_interactivity() {
    let db = TestDb::new().await;
    let st = site(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, body) = admin
        .request(
            "POST",
            "/admin/users/bots.json",
            &format!(
                "{BOT}&bot[interactive_bot]=true&key[description]=Release+key&key[scope_mode]=granular\
                 &key[scopes][][scope_id]=topics:write&key[scopes][][topic_id]=1"
            ),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    let id = body["user"]["id"].as_i64().unwrap() as i32;
    let key = &body["key"];
    assert_eq!(key["description"], "Release key", "{key}");
    assert_eq!(key["scope_mode"], "granular");
    assert_eq!(key["user"]["id"], id);
    assert_eq!(key["key"].as_str().map(str::len), Some(64), "{key}");
    assert_eq!(
        key["api_key_scopes"][0]["allowed_parameters"],
        serde_json::json!({"topic_id": ["1"]})
    );
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM users WHERE id = {id} AND interactive_bot")
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM api_keys WHERE user_id = {id}")
        )
        .await,
        1
    );

    // Key failures roll the bot back: an unknown scope (400), no scopes
    // for a granular key (422), a missing scope mode (the contract's).
    let users = count(&db, "SELECT count(*) FROM users").await;
    let cases = [
        (
            "key[scope_mode]=granular&key[scopes][][scope_id]=topics:explode",
            400,
            None,
        ),
        (
            "key[scope_mode]=granular",
            422,
            Some("Api key scopes at least one must be selected"),
        ),
        (
            "key[description]=x",
            422,
            Some("Api key scope mode is not included in the list"),
        ),
    ];
    for (n, (key, want, message)) in cases.into_iter().enumerate() {
        let (status, json) = admin
            .request(
                "POST",
                "/admin/users/bots.json",
                &format!("bot[username]=keyed_bot_{n}&{key}"),
            )
            .await;
        assert_eq!(status, want, "{key}: {json}");
        if let Some(m) = message {
            assert_eq!(json["errors"], serde_json::json!([m]), "{key}");
        }
    }
    assert_eq!(count(&db, "SELECT count(*) FROM users").await, users);

    // log_bot_creation records the interactivity.
    let details: String = sqlx::query_scalar(
        "SELECT details FROM user_histories WHERE action = 136 AND target_user_id = $1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(details, "trust_level: 0\ninteractive_bot: true");

    // Unchecked, the bot is not interactive.
    let (status, body) = admin
        .request(
            "POST",
            "/admin/users/bots.json",
            "bot[username]=quiet_bot&bot[interactive_bot]=false",
        )
        .await;
    assert_eq!(status, 201, "{body}");
    let quiet = body["user"]["id"].as_i64().unwrap();
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM users WHERE id = {quiet} AND NOT interactive_bot")
        )
        .await,
        1
    );
}
