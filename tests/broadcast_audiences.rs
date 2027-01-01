//! Who hears a live update: no one who could not see what it is about.
//! The recorder does not capture the bus, so these follow Rails' specs.

use crate::common;
use crate::common::chat_client::Client;

use common::{TestDb, bus_messages, config, set_setting, state};
use discourse_rs::config::RailsEnv;
use discourse_rs::site_settings::SiteSettings;
use serde_json::json;

async fn exec(db: &TestDb, sql: &str) {
    sqlx::query(sql).execute(&db.pool).await.unwrap();
}

/// General, for the staff to post in and trust level 4 to read.
async fn restrict_general(db: &TestDb) {
    exec(
        db,
        "UPDATE categories SET read_restricted = TRUE WHERE id = 4",
    )
    .await;
    exec(db, "DELETE FROM category_groups WHERE category_id = 4").await;
    exec(
        db,
        "INSERT INTO category_groups (category_id, group_id, permission_type, created_at, updated_at) \
         VALUES (4, 3, 1, now(), now()), (4, 14, 3, now(), now())",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_whispers_reaction_goes_to_staff_and_its_author() {
    let db = TestDb::new().await;
    set_setting(&db.pool, "discourse_reactions_enabled", 5, "t").await;
    exec(
        &db,
        "INSERT INTO posts (id, topic_id, user_id, post_number, raw, cooked, created_at, updated_at, last_version_at, sort_order, post_type) \
         VALUES (950, 35, 5, 6, 'A whisper.', '<p>A whisper.</p>', now(), now(), now(), 6, 4)",
    )
    .await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    for (post, whisper) in [(950, true), (36, false)] {
        let from = st.bus.now().await.unwrap();
        let (status, body) = admin
            .request(
                "PUT",
                &format!("/discourse-reactions/posts/{post}/custom-reactions/laughing/toggle.json"),
                "",
            )
            .await;
        assert_eq!(status, 200, "{body}");
        let heard = bus_messages(&st, from, &["/topic/35/reactions"]).await;
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert_eq!(heard[0].data["post_id"], post);
        if whisper {
            let audience = heard[0].audience.clone().expect("not everyone");
            assert!(audience.contains(&discourse_rs::bus::user_tag(1)));
            assert!(audience.contains(&discourse_rs::bus::user_tag(5)));
            assert!(!audience.contains(&discourse_rs::bus::user_tag(3)));
        } else {
            assert_eq!(heard[0].audience, None);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_solutions_broadcast_leaves_the_answer_out() {
    let db = TestDb::new().await;
    set_setting(&db.pool, "allow_solved_on_all_topics", 5, "t").await;
    exec(&db, "UPDATE posts SET hidden = TRUE WHERE id = 36").await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    for (action, kind) in [
        ("accept", "accepted_solution"),
        ("unaccept", "unaccepted_solution"),
    ] {
        let from = st.bus.now().await.unwrap();
        let (status, body) = admin
            .request("POST", &format!("/solution/{action}.json"), "id=36")
            .await;
        assert_eq!(status, 200, "{body}");
        let heard = bus_messages(&st, from, &["/topic/35"]).await;
        let heard: Vec<_> = heard.iter().filter(|m| m.data["type"] == kind).collect();
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert_eq!(heard[0].data, json!({ "type": kind }));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_group_does_not_hear_a_channel() {
    let db = TestDb::new().await;
    restrict_general(&db).await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let from = st.bus.now().await.unwrap();
    let (status, body) = admin
        .request("POST", "/chat/2.json", "message=standup")
        .await;
    assert_eq!(status, 200, "{body}");
    // bus_messages holds no restricted category's tags: read by them.
    bus_messages(&st, from, &[]).await;
    let hears = async |group: i32| {
        let filter = pg_bus::Filter {
            channels: vec!["/chat/2".to_string()],
            tags: vec![discourse_rs::bus::chat_restricted_category_tag(group)],
        };
        !st.bus.backlog(from, &filter, 10).await.unwrap().is_empty()
    };
    assert!(hears(3).await);
    assert!(!hears(14).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mention_skips_members_who_lost_the_channel() {
    let db = TestDb::new().await;
    exec(
        &db,
        "INSERT INTO chat_messages (id, chat_channel_id, user_id, created_at, updated_at, message, cooked, cooked_version, last_editor_id) \
         VALUES (1, 2, 1, now(), now(), '@all standup', '<p>@all standup</p>', 1, 1)",
    )
    .await;
    exec(
        &db,
        "INSERT INTO chat_mentions (chat_message_id, type, created_at, updated_at) VALUES (1, 'Chat::AllMention', now(), now())",
    )
    .await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut conn = st.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(&mut conn, &st.site_setting_defs, &st.config.globals)
        .await
        .unwrap();
    for restricted in [true, false] {
        if restricted {
            restrict_general(&db).await;
        } else {
            exec(
                &db,
                "UPDATE categories SET read_restricted = FALSE WHERE id = 4",
            )
            .await;
            exec(&db, "DELETE FROM category_groups WHERE category_id = 4").await;
        }
        discourse_rs::plugins::chat::notify::notify_mentioned(
            &st,
            &mut conn,
            &settings,
            &json!({
                "chat_message_id": 1,
                "to_notify_ids_map": { "global_mentions": [3] },
                "already_notified_user_ids": [],
                "timestamp": "2020-01-01 00:00:00 UTC",
            }),
        )
        .await
        .unwrap();
        let notified: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM notifications WHERE user_id = 3 AND notification_type = 29",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(notified, if restricted { 0 } else { 1 });
    }
}
