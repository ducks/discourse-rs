//! What Discourse's December 2026 tag and hashtag visibility fixes
//! (3a907f44d24, 87173b82dd7, 93a1cd78577, 680364e5401, daf69b6f13e,
//! 65db4f605a3) keep from the people who can't see a tag or category,
//! beyond what the recorded write cases reach: the specs of those commits,
//! against the seed.

use crate::common;

use axum::body::Body;
use axum::http::{Request, header};
use common::chat_client::Client;
use common::{TestDb, config, set_setting, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;

const INTEGER: i32 = 3;
const ENUM: i32 = 7;

/// `Group::AUTO_GROUPS[:anonymous_users]`: a group nobody is in, so a tag
/// only it may use is hidden from everyone but admins.
const NOBODY: i32 = 4;
/// Seeded tags: howto (1) on 38 and 41, guide (2) on 35 and 41.
const HOWTO: i32 = 1;
const GUIDE: i32 = 2;
/// Seeded topics: 35 by user0 in General, tagged guide; 41 in General,
/// tagged howto and guide; 37 untagged; 42 a message from user1 to user0;
/// 43 a message from admin to user1 and user2.
const TOPIC: i32 = 35;
const BOTH_TAGS: i32 = 41;
const PM_USER1_TO_USER0: i32 = 42;
const PM_ADMIN: i32 = 43;

async fn site(db: &TestDb) -> AppState {
    state(db.pool.clone(), config(RailsEnv::Test, &[])).await
}

async fn get(state: AppState, path: &str) -> Value {
    let response = discourse_rs::app(state)
        .oneshot(
            Request::get(path)
                .header(header::HOST, "test.localhost")
                .header(header::ACCEPT, "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// A tag group holding the tags that only `group_id` may use.
async fn restrict(pool: &PgPool, tag_ids: &[i32], group_id: i32) -> i32 {
    let group: i32 = sqlx::query_scalar(
        "INSERT INTO tag_groups (name, created_at, updated_at) \
         VALUES ('restricted ' || gen_random_uuid(), now(), now()) RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    for tag in tag_ids {
        sqlx::query(
            "INSERT INTO tag_group_memberships (tag_id, tag_group_id, created_at, updated_at) \
             VALUES ($1, $2, now(), now())",
        )
        .bind(tag)
        .bind(group)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO tag_group_permissions (tag_group_id, group_id, permission_type, created_at, updated_at) \
         VALUES ($1, $2, 1, now(), now())",
    )
    .bind(group)
    .bind(group_id)
    .execute(pool)
    .await
    .unwrap();
    group
}

async fn new_tag(pool: &PgPool, name: &str) -> i32 {
    sqlx::query_scalar(
        "INSERT INTO tags (name, slug, created_at, updated_at) VALUES ($1, $1, now(), now()) RETURNING id",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn tag_topic(pool: &PgPool, topic_id: i32, tag_id: i32) {
    sqlx::query(
        "INSERT INTO topic_tags (topic_id, tag_id, created_at, updated_at) VALUES ($1, $2, now(), now())",
    )
    .bind(topic_id)
    .bind(tag_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn topic_tag_names(pool: &PgPool, topic_id: i32) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT tags.name FROM topic_tags JOIN tags ON tags.id = topic_tags.tag_id \
         WHERE topic_id = $1 ORDER BY tags.name",
    )
    .bind(topic_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// user3 (5) as a moderator, in the moderators and staff groups.
async fn moderator(pool: &PgPool) {
    sqlx::query("UPDATE users SET moderator = true WHERE id = 5")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO group_users (group_id, user_id, created_at, updated_at, notification_level) \
         VALUES (2, 5, now(), now(), 2), (3, 5, now(), now(), 2)",
    )
    .execute(pool)
    .await
    .unwrap();
}

fn topic_ids(body: &Value) -> Vec<i64> {
    body["topic_list"]["topics"]
        .as_array()
        .map(|topics| topics.iter().filter_map(|t| t["id"].as_i64()).collect())
        .unwrap_or_default()
}

async fn cooked_of_last_post(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT cooked FROM posts ORDER BY id DESC LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

// 3a907f44d24: hashtags cook for the destination's readers.

/// A reply in a public topic keeps a restricted category's hashtag raw;
/// a topic in that category resolves it.
#[tokio::test]
async fn post_hashtags_resolve_for_the_topics_readers() {
    let db = TestDb::new().await;
    let mut admin = Client::logged_in(site(&db).await, "admin").await;
    let (status, body) = admin
        .request(
            "POST",
            "/posts.json",
            &format!(
                "topic_id={TOPIC}&raw=A%20reply%20naming%20%23staff%20and%20%23general%20here."
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let cooked = cooked_of_last_post(&db.pool).await;
    assert!(
        cooked.contains(r#"<span class="hashtag-raw">#staff</span>"#),
        "{cooked}"
    );
    assert!(cooked.contains(r#"data-slug="general""#), "{cooked}");

    let (status, body) = admin
        .request(
            "POST",
            "/posts.json",
            "category=3&title=A%20staff%20topic%20naming%20categories\
             &raw=The%20first%20post%20names%20%23staff%20and%20%23general%20for%20staff.",
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let cooked = cooked_of_last_post(&db.pool).await;
    assert!(cooked.contains(r#"data-slug="staff""#), "{cooked}");
    assert!(cooked.contains(r#"data-slug="general""#), "{cooked}");
}

/// In a message every member has to see what a hashtag names: admin's
/// reply to user1 and user2 leaves the staff category raw.
#[tokio::test]
async fn message_hashtags_resolve_for_every_member() {
    let db = TestDb::new().await;
    let mut admin = Client::logged_in(site(&db).await, "admin").await;
    let (status, body) = admin
        .request(
            "POST",
            "/posts.json",
            &format!(
                "topic_id={PM_ADMIN}&raw=A%20message%20reply%20naming%20%23staff%20and%20%23general."
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let cooked = cooked_of_last_post(&db.pool).await;
    assert!(
        cooked.contains(r#"<span class="hashtag-raw">#staff</span>"#),
        "{cooked}"
    );
    assert!(cooked.contains(r#"data-slug="general""#), "{cooked}");
}

/// A chat message resolves hashtags for the channel's readers: the staff
/// channel's own members see the staff category, General's don't.
#[tokio::test]
async fn chat_hashtags_resolve_for_the_channels_readers() {
    let db = TestDb::new().await;
    let mut admin = Client::logged_in(site(&db).await, "admin").await;
    let cooked = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>("SELECT cooked FROM chat_messages ORDER BY id DESC LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let (status, body) = admin
        .request(
            "POST",
            "/chat/2",
            "message=See%20%23staff%3A%3Acategory%20here",
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let general = cooked(db.pool.clone()).await;
    assert!(general.contains("hashtag-raw"), "{general}");
    assert!(!general.contains("hashtag-cooked"), "{general}");

    let (status, body) = admin
        .request(
            "POST",
            "/chat/1",
            "message=See%20%23staff%3A%3Acategory%20here",
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let staff = cooked(db.pool.clone()).await;
    assert!(staff.contains(r#"data-type="category""#), "{staff}");
}

/// Every audience lookup works on a connection that has already run the
/// port's i32 lookups of the same rows, and leaves those working: sqlx
/// reuses a prepared statement, parameter types included, by its text.
#[tokio::test]
async fn audience_lookups_share_a_connection_with_other_queries() {
    use discourse_rs::pretty_text::hashtag_audience::{HashtagDestination, for_destination};
    let db = TestDb::new().await;
    let config = config(RailsEnv::Test, &[]);
    let defs = site(&db).await.site_setting_defs.clone();
    let mut conn = db.pool.acquire().await.unwrap();
    let settings =
        discourse_rs::site_settings::SiteSettings::load(&mut conn, &defs, &config.globals)
            .await
            .unwrap();
    for _ in 0..2 {
        for sql in [
            "SELECT read_restricted FROM categories WHERE id = $1",
            "SELECT topic_id FROM posts WHERE id = $1",
        ] {
            sqlx::query(sql)
                .bind(1_i32)
                .fetch_optional(&mut *conn)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for destination in [
            HashtagDestination::ChatChannel(2),
            HashtagDestination::Post(1),
            HashtagDestination::Topic(i64::from(TOPIC)),
            HashtagDestination::Topic(i64::from(PM_ADMIN)),
        ] {
            for_destination(&mut conn, &settings, &destination)
                .await
                .unwrap_or_else(|e| panic!("{destination:?}: {e:?}"));
        }
    }
}

// 87173b82dd7: tag names the editor can't see stay out of errors.

/// A tag id the editor can't see is refused without its name, and a
/// one-per-topic conflict with a hidden tag names only the visible ones.
#[tokio::test]
async fn tagging_errors_leave_out_hidden_tags() {
    let db = TestDb::new().await;
    moderator(&db.pool).await;
    let secret = new_tag(&db.pool, "secret-tag").await;
    restrict(&db.pool, &[secret], NOBODY).await;
    let mut editor = Client::logged_in(site(&db).await, "user3").await;
    let put = |id: &str| format!("tags%5B%5D%5Bid%5D={id}");

    let (status, body) = editor
        .request(
            "PUT",
            &format!("/t/{TOPIC}/tags.json"),
            &put(&secret.to_string()),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert!(!body.to_string().contains("secret-tag"), "{body}");
    assert_eq!(
        body["errors"],
        serde_json::json!(["The tag you selected cannot be used"])
    );
    assert_eq!(topic_tag_names(&db.pool, TOPIC).await, vec!["guide"]);

    // One per topic: the hidden tag and howto, guide visible through a
    // group everyone may use.
    let pick_one = restrict(&db.pool, &[HOWTO, GUIDE, secret], NOBODY).await;
    sqlx::query("UPDATE tag_groups SET one_per_topic = true WHERE id = $1")
        .bind(pick_one)
        .execute(&db.pool)
        .await
        .unwrap();
    restrict(&db.pool, &[HOWTO, GUIDE], 0).await;
    sqlx::query("DELETE FROM topic_tags WHERE topic_id = $1")
        .bind(TOPIC)
        .execute(&db.pool)
        .await
        .unwrap();
    tag_topic(&db.pool, TOPIC, secret).await;

    let (status, body) = editor
        .request(
            "PUT",
            &format!("/t/{TOPIC}/tags.json"),
            &put(&HOWTO.to_string()),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(
        body["errors"],
        serde_json::json!(["Some of the tags on this topic cannot be used simultaneously."])
    );

    let (status, body) = editor
        .request(
            "PUT",
            &format!("/t/{TOPIC}/tags.json"),
            &format!("tags%5B%5D%5Bid%5D={HOWTO}&tags%5B%5D%5Bid%5D={GUIDE}"),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(
        body["errors"],
        serde_json::json!([
            "The tags guide, howto cannot be used simultaneously. Please include only one of them."
        ])
    );
    assert!(!body.to_string().contains("secret-tag"), "{body}");
    assert_eq!(topic_tag_names(&db.pool, TOPIC).await, vec!["secret-tag"]);
}

/// Bulk tag changes: an id the user can't see refuses change_tags
/// (without the name), and manage_tags ignores it, keeping the hidden tag.
#[tokio::test]
async fn bulk_tag_ids_resolve_to_visible_tags() {
    let db = TestDb::new().await;
    moderator(&db.pool).await;
    let secret = new_tag(&db.pool, "secret-tag").await;
    restrict(&db.pool, &[secret], NOBODY).await;
    tag_topic(&db.pool, TOPIC, secret).await;
    let mut mod_user = Client::logged_in(site(&db).await, "user3").await;

    let (status, body) = mod_user
        .request(
            "PUT",
            "/topics/bulk.json",
            &format!(
                "topic_ids%5B%5D={TOPIC}&operation%5Btype%5D=change_tags&operation%5Btag_ids%5D%5B%5D={secret}"
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["topic_ids"], serde_json::json!([]), "{body}");
    assert!(!body.to_string().contains("secret-tag"), "{body}");
    assert_eq!(
        topic_tag_names(&db.pool, TOPIC).await,
        vec!["guide", "secret-tag"]
    );

    let (status, body) = mod_user
        .request(
            "PUT",
            "/topics/bulk.json",
            &format!(
                "topic_ids%5B%5D={TOPIC}&operation%5Btype%5D=manage_tags\
                 &operation%5Bremove_tag_ids%5D%5B%5D={GUIDE}&operation%5Bremove_tag_ids%5D%5B%5D={secret}\
                 &operation%5Badd_tag_ids%5D%5B%5D={HOWTO}"
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["topic_ids"], serde_json::json!([TOPIC]), "{body}");
    assert_eq!(
        topic_tag_names(&db.pool, TOPIC).await,
        vec!["howto", "secret-tag"]
    );
}

// 93a1cd78577 and 680364e5401: the review queue and tag permissions.

/// A queued topic by user1 (3) in General, its payload as given.
async fn queued_topic(pool: &PgPool, payload: &str) {
    for sql in [
        format!(
            "INSERT INTO reviewables (id, type, type_source, status, created_by_id, reviewable_by_moderator, \
               category_id, topic_id, score, potential_spam, target_id, target_type, target_created_by_id, \
               payload, version, latest_score, force_review, potentially_illegal, created_at, updated_at) \
             VALUES (9801, 'ReviewableQueuedPost', 'core', 0, -1, TRUE, 4, NULL, 6, FALSE, NULL, NULL, 3, \
               '{payload}', 0, now(), TRUE, FALSE, now(), now())"
        ),
        "INSERT INTO reviewable_scores (reviewable_id, user_id, reviewable_score_type, status, score, \
           take_action_bonus, user_accuracy_bonus, reason, created_at, updated_at) \
         VALUES (9801, -1, 9, 0, 6, 0, 0, 'fast_typer', now(), now())"
            .to_string(),
        "INSERT INTO reviewable_histories (reviewable_id, reviewable_history_type, status, created_by_id, \
           created_at, updated_at) VALUES (9801, 0, 0, -1, now(), now())"
            .to_string(),
    ] {
        sqlx::query(&sql).execute(pool).await.unwrap();
    }
}

async fn stored_payload_tags(pool: &PgPool) -> Value {
    sqlx::query_scalar("SELECT payload->'tags' FROM reviewables WHERE id = 9801")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Editing a queued topic's tags keeps the author's tags hidden from the
/// reviewer, answers with the visible ones only, and refuses a hidden tag
/// by id without its name; the queue lists the visible ones too.
#[tokio::test]
async fn queued_topic_tags_go_through_the_reviewers_permissions() {
    let db = TestDb::new().await;
    moderator(&db.pool).await;
    let secret = new_tag(&db.pool, "secret-tag").await;
    restrict(&db.pool, &[secret], NOBODY).await;
    queued_topic(
        &db.pool,
        r#"{"raw": "Queued post body for review.", "title": "Queued topic title for review", "tags": ["secret-tag"]}"#,
    )
    .await;
    let mut mod_user = Client::logged_in(site(&db).await, "user3").await;

    let (status, body) = mod_user.get("/review.json").await;
    assert_eq!(status, 200, "{body}");
    let listed = body["reviewables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == 9801)
        .cloned()
        .unwrap();
    assert_eq!(listed["payload"]["tags"], serde_json::json!([]), "{listed}");

    let (status, body) = mod_user
        .request(
            "PUT",
            "/review/9801.json",
            "version=0&reviewable%5Bpayload%5D%5Btags%5D%5B%5D=howto",
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["payload"]["tags"], serde_json::json!(["howto"]));
    let mut stored: Vec<String> =
        serde_json::from_value(stored_payload_tags(&db.pool).await).unwrap();
    stored.sort();
    assert_eq!(stored, vec!["howto", "secret-tag"]);

    let (status, body) = mod_user
        .request(
            "PUT",
            "/review/9801.json",
            &format!("version=1&reviewable%5Bpayload%5D%5Btags%5D%5B%5D%5Bid%5D={secret}"),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert!(!body.to_string().contains("secret-tag"), "{body}");
    let mut stored: Vec<String> =
        serde_json::from_value(stored_payload_tags(&db.pool).await).unwrap();
    stored.sort();
    assert_eq!(stored, vec!["howto", "secret-tag"]);
}

/// A flagged post's topic tags in the queue: only those the reviewer sees.
#[tokio::test]
async fn review_queue_topic_tags_leave_out_hidden_tags() {
    let db = TestDb::new().await;
    moderator(&db.pool).await;
    let secret = new_tag(&db.pool, "secret-tag").await;
    restrict(&db.pool, &[secret], NOBODY).await;
    tag_topic(&db.pool, TOPIC, secret).await;
    let post: i32 =
        sqlx::query_scalar("SELECT id FROM posts WHERE topic_id = $1 AND post_number = 1")
            .bind(TOPIC)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    for sql in [
        format!(
            "INSERT INTO reviewables (id, type, type_source, status, created_by_id, reviewable_by_moderator, \
               category_id, topic_id, score, potential_spam, target_id, target_type, target_created_by_id, \
               payload, version, latest_score, force_review, potentially_illegal, created_at, updated_at) \
             VALUES (9802, 'ReviewableFlaggedPost', 'core', 0, 4, TRUE, 4, {TOPIC}, 5, FALSE, {post}, 'Post', 2, \
               '{{\"targets_topic\":false}}', 0, now(), FALSE, FALSE, now(), now())"
        ),
        "INSERT INTO reviewable_scores (reviewable_id, user_id, reviewable_score_type, status, score, \
           take_action_bonus, user_accuracy_bonus, created_at, updated_at) \
         VALUES (9802, 4, 4, 0, 5, 0, 0, now(), now())"
            .to_string(),
        "INSERT INTO reviewable_histories (reviewable_id, reviewable_history_type, status, created_by_id, \
           created_at, updated_at) VALUES (9802, 0, 0, 4, now(), now())"
            .to_string(),
    ] {
        sqlx::query(&sql).execute(&db.pool).await.unwrap();
    }
    let mut mod_user = Client::logged_in(site(&db).await, "user3").await;
    let (status, body) = mod_user.get("/review.json").await;
    assert_eq!(status, 200, "{body}");
    let flagged = body["reviewables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == 9802)
        .cloned()
        .unwrap();
    let names: Vec<&str> = flagged["topic_tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(names, vec!["guide"], "{flagged}");
}

// daf69b6f13e: oversized input is refused before cooking.

/// A reply past max_post_length is refused with its length; an admin's
/// reply in a static doc topic isn't.
#[tokio::test]
async fn oversized_replies_are_refused_on_their_length() {
    let db = TestDb::new().await;
    set_setting(&db.pool, "max_post_length", INTEGER, "40").await;
    let raw = "This reply runs well past the forty characters allowed here.";
    let mut user1 = Client::logged_in(site(&db).await, "user1").await;
    let (status, body) = user1
        .request(
            "POST",
            "/posts.json",
            &format!("topic_id={TOPIC}&raw={}", raw.replace(' ', "%20")),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["action"], "created_post");
    assert_eq!(
        body["errors"],
        serde_json::json!([format!(
            "Body is limited to 40 characters; you entered {}.",
            raw.len()
        )])
    );

    set_setting(&db.pool, "guidelines_topic_id", INTEGER, &TOPIC.to_string()).await;
    let mut admin = Client::logged_in(site(&db).await, "admin").await;
    let (status, body) = admin
        .request(
            "POST",
            "/posts.json",
            &format!("topic_id={TOPIC}&raw={}", raw.replace(' ', "%20")),
        )
        .await;
    assert_eq!(status, 200, "{body}");
}

/// A blank oversized reply to a message the user can't see reads as one
/// to a topic that doesn't exist.
#[tokio::test]
async fn oversized_replies_do_not_tell_hidden_messages_apart() {
    let db = TestDb::new().await;
    set_setting(&db.pool, "max_post_length", INTEGER, "20").await;
    let mut user2 = Client::logged_in(site(&db).await, "user2").await;
    let blank = "%20".repeat(25);
    let (status, hidden) = user2
        .request(
            "POST",
            "/posts.json",
            &format!("topic_id={PM_USER1_TO_USER0}&raw={blank}"),
        )
        .await;
    assert_eq!(status, 422, "{hidden}");
    let (status, missing) = user2
        .request(
            "POST",
            "/posts.json",
            &format!("topic_id=999999&raw={blank}"),
        )
        .await;
    assert_eq!(status, 422, "{missing}");
    assert_eq!(hidden["errors"], missing["errors"]);
}

/// A title past max_topic_title_length gets its length error only, its
/// emoji not counted.
#[tokio::test]
async fn overlong_titles_skip_the_emoji_count() {
    let db = TestDb::new().await;
    set_setting(&db.pool, "max_emojis_in_title", INTEGER, "1").await;
    let mut user1 = Client::logged_in(site(&db).await, "user1").await;
    let title = format!(
        "{}%3Asmile%3A%20%3Asmile%3A%20%3Asmile%3A",
        "The%20quick%20brown%20fox%20jumps%20over%20the%20lazy%20dog%20near%20the%20river%20bank.%20"
            .repeat(5)
    );
    let (status, body) = user1
        .request(
            "POST",
            "/posts.json",
            &format!(
                "category=4&title={title}&raw=A%20first%20post%20long%20enough%20to%20pass%20its%20checks."
            ),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    let errors = body["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{body}");
    assert!(
        errors[0].as_str().unwrap().contains("is too long"),
        "{body}"
    );
}

// 65db4f605a3: tag filters go by the tags the viewer sees.

/// Lists: no_tags counts a topic with only hidden tags as untagged, and
/// excluding a hidden tag excludes nothing.
#[tokio::test]
async fn list_tag_filters_ignore_hidden_tags() {
    let db = TestDb::new().await;
    let secret = new_tag(&db.pool, "secret-tag").await;
    restrict(&db.pool, &[secret], NOBODY).await;
    let only_secret: i32 = 37;
    tag_topic(&db.pool, only_secret, secret).await;
    let mut user0 = Client::logged_in(site(&db).await, "user0").await;

    let (_, untagged) = user0.get("/latest.json?no_tags=true").await;
    let untagged = topic_ids(&untagged);
    assert!(untagged.contains(&i64::from(only_secret)), "{untagged:?}");
    assert!(!untagged.contains(&i64::from(TOPIC)), "{untagged:?}");

    let (_, all) = user0.get("/latest.json").await;
    let (_, excluding) = user0.get("/latest.json?exclude_tag=secret-tag").await;
    assert_eq!(topic_ids(&excluding), topic_ids(&all));
}

/// Muting under only_muted: a topic whose other tags are hidden counts as
/// muted, one with only hidden muted tags doesn't, and a hidden tag the
/// user tracks doesn't make a topic tracked.
#[tokio::test]
async fn muted_and_tracked_tags_go_by_visible_tags() {
    let db = TestDb::new().await;
    set_setting(
        &db.pool,
        "remove_muted_tags_from_latest",
        ENUM,
        "only_muted",
    )
    .await;
    let secret = new_tag(&db.pool, "secret-tag").await;
    restrict(&db.pool, &[secret], NOBODY).await;
    // 37 has only the hidden tag, 35 guide and the hidden one, 41 howto
    // and guide.
    tag_topic(&db.pool, 37, secret).await;
    tag_topic(&db.pool, TOPIC, secret).await;
    sqlx::query(
        "INSERT INTO tag_users (tag_id, user_id, notification_level, created_at, updated_at) \
         VALUES ($1, 2, 0, now(), now()), ($2, 2, 0, now(), now())",
    )
    .bind(GUIDE)
    .bind(secret)
    .execute(&db.pool)
    .await
    .unwrap();
    let mut user0 = Client::logged_in(site(&db).await, "user0").await;
    let (_, latest) = user0.get("/latest.json").await;
    let latest = topic_ids(&latest);
    assert!(latest.contains(&37), "{latest:?}");
    assert!(!latest.contains(&i64::from(TOPIC)), "{latest:?}");
    assert!(latest.contains(&i64::from(BOTH_TAGS)), "{latest:?}");

    sqlx::query("DELETE FROM tag_users")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO tag_users (tag_id, user_id, notification_level, created_at, updated_at) \
         VALUES ($1, 2, 2, now(), now())",
    )
    .bind(secret)
    .execute(&db.pool)
    .await
    .unwrap();
    let (_, tracked) = user0.get("/latest.json?f=tracked").await;
    let tracked = topic_ids(&tracked);
    assert!(!tracked.contains(&37), "{tracked:?}");
}

/// Search's in:tagged and in:untagged go by the tags the searcher sees.
#[tokio::test]
async fn search_tagged_filters_ignore_hidden_tags() {
    let db = TestDb::new().await;
    // guide, on 35 alone and on 41 with howto, hidden from everyone.
    restrict(&db.pool, &[GUIDE], NOBODY).await;
    let st = site(&db).await;
    let ids = |body: &Value| -> Vec<i64> {
        body["topics"]
            .as_array()
            .map(|t| t.iter().filter_map(|t| t["id"].as_i64()).collect())
            .unwrap_or_default()
    };
    let untagged = ids(&get(st.clone(), "/search.json?q=fixture%20in%3Auntagged").await);
    assert!(untagged.contains(&i64::from(TOPIC)), "{untagged:?}");
    assert!(!untagged.contains(&i64::from(BOTH_TAGS)), "{untagged:?}");
    let tagged = ids(&get(st, "/search.json?q=fixture%20in%3Atagged").await);
    assert!(!tagged.contains(&i64::from(TOPIC)), "{tagged:?}");
    assert!(tagged.contains(&i64::from(BOTH_TAGS)), "{tagged:?}");
}

/// The categories page's tag filter: a hidden tag matches no featured
/// topic, and among visible ones it counts for nothing.
#[tokio::test]
async fn categories_tag_filter_ignores_hidden_tags() {
    let db = TestDb::new().await;
    let secret = new_tag(&db.pool, "secret-tag").await;
    restrict(&db.pool, &[secret], NOBODY).await;
    tag_topic(&db.pool, 37, secret).await;
    let st = site(&db).await;
    let featured = |body: &Value| -> Vec<i64> {
        body["category_list"]["categories"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|c| c["topics"].as_array().cloned().unwrap_or_default())
            .filter_map(|t| t["id"].as_i64())
            .collect()
    };
    let hidden = featured(
        &get(
            st.clone(),
            "/categories.json?include_topics=true&tag=secret-tag",
        )
        .await,
    );
    assert_eq!(hidden, Vec::<i64>::new());
    let mixed = featured(
        &get(
            st,
            "/categories.json?include_topics=true&tag%5B%5D=secret-tag&tag%5B%5D=guide",
        )
        .await,
    );
    assert!(!mixed.contains(&37), "{mixed:?}");
    assert!(mixed.contains(&i64::from(TOPIC)), "{mixed:?}");
    assert!(mixed.contains(&i64::from(BOTH_TAGS)), "{mixed:?}");
}

/// Dismissing unread posts by a hidden tag_name dismisses nothing.
#[tokio::test]
async fn bulk_dismiss_by_a_hidden_tag_name_matches_nothing() {
    let db = TestDb::new().await;
    let secret = new_tag(&db.pool, "secret-tag").await;
    restrict(&db.pool, &[secret], NOBODY).await;
    tag_topic(&db.pool, TOPIC, secret).await;
    // user1 tracks the topic and has read its first post only.
    sqlx::query("DELETE FROM topic_users WHERE user_id = 3 AND topic_id = $1")
        .bind(TOPIC)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO topic_users (user_id, topic_id, notification_level, last_read_post_number) \
         VALUES (3, $1, 2, 1)",
    )
    .bind(TOPIC)
    .execute(&db.pool)
    .await
    .unwrap();
    let mut user1 = Client::logged_in(site(&db).await, "user1").await;
    let (status, body) = user1
        .request(
            "PUT",
            "/topics/bulk.json",
            "tag_name=secret-tag&filter=unread&operation%5Btype%5D=dismiss_posts",
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["topic_ids"], serde_json::json!([]));
    // The tag it shares with a visible one dismisses it.
    let (status, body) = user1
        .request(
            "PUT",
            "/topics/bulk.json",
            "tag_name=guide&filter=unread&operation%5Btype%5D=dismiss_posts",
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["topic_ids"], serde_json::json!([TOPIC]));
}
