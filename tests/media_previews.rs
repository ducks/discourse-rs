//! A link that only turns out to be media once its onebox resolves, in a
//! post by someone whose media is restricted: cooked_post_processor_spec's
//! "with media that only shows once the onebox resolves". The onebox comes
//! from Oneboxer's cache, so nothing is requested.

use serde_json::json;

use crate::common;
use common::{TestDb, config, set_setting, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use discourse_rs::jobs;

const BOOL: i32 = 5;
const INTEGER: i32 = 3;
const GROUP_LIST: i32 = 20;
const TL4: &str = "14";
const URL: &str = "https://onebox.invalid/picture";

/// user1 (id 3)'s reply in topic 35, the onebox of its link cached.
async fn setup() -> (TestDb, AppState, i32) {
    let db = TestDb::new().await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let image = format!(
        "<a href=\"{URL}\" target=\"_blank\" rel=\"noopener\" class=\"onebox\">\
         <img src=\"{URL}\" width=\"100\" height=\"200\"></a>"
    );
    sqlx::query(
        "INSERT INTO discourse_rs.cached_values (key, value, expires_at) \
         VALUES ($1, $2, clock_timestamp() + interval '1 day')",
    )
    .bind(format!("onebox__{URL}"))
    .bind(json!({ "onebox": image, "preview": image }).to_string())
    .execute(&db.pool)
    .await
    .unwrap();
    let post: i32 = sqlx::query_scalar(
        "SELECT id FROM posts WHERE topic_id = 35 AND user_id = 3 ORDER BY id LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE users SET trust_level = 1, admin = false, moderator = false WHERE id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    set_setting(&db.pool, "download_remote_images_to_local", BOOL, "f").await;
    (db, st, post)
}

/// How many images the post has after its oneboxes are processed, the
/// link repeated `links` times.
async fn images(st: &AppState, post: i32, links: usize) -> usize {
    let link = format!("<p><a href=\"{URL}\" class=\"onebox\" target=\"_blank\">{URL}</a></p>");
    sqlx::query("UPDATE posts SET cooked = $2 WHERE id = $1")
        .bind(post)
        .bind(link.repeat(links))
        .execute(&st.pool)
        .await
        .unwrap();
    let mut conn = st.pool.acquire().await.unwrap();
    jobs::enqueue(&mut conn, "process_post", json!({ "post_id": post }))
        .await
        .unwrap();
    drop(conn);
    jobs::drain(st).await.unwrap();
    let failed: Option<String> = sqlx::query_scalar(
        "SELECT last_error FROM discourse_rs.jobs WHERE last_error IS NOT NULL LIMIT 1",
    )
    .fetch_optional(&st.pool)
    .await
    .unwrap();
    assert_eq!(failed, None);
    let html: String = sqlx::query_scalar("SELECT cooked FROM posts WHERE id = $1")
        .bind(post)
        .fetch_one(&st.pool)
        .await
        .unwrap();
    assert!(html.contains(&format!("href=\"{URL}\"")), "{html}");
    html.matches("<img").count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_resolves_to_media_stays_one_for_restricted_writers() {
    let (db, st, post) = setup().await;
    assert_eq!(images(&st, post, 1).await, 1);

    for name in [
        "embedded_media_post_allowed_groups",
        "skip_review_media_groups",
    ] {
        set_setting(&db.pool, name, GROUP_LIST, TL4).await;
        assert_eq!(images(&st, post, 1).await, 0, "{name}");
        // An edit by someone who may embed media lifts nothing.
        sqlx::query("UPDATE posts SET last_editor_id = -1 WHERE id = $1")
            .bind(post)
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(images(&st, post, 1).await, 0, "{name}");
        set_setting(&db.pool, name, GROUP_LIST, "10").await;
        assert_eq!(images(&st, post, 1).await, 1, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_earlier_editor_counts_as_a_writer() {
    let (db, st, post) = setup().await;
    // The author may embed media, user2 (id 4) may not.
    let group: i32 = sqlx::query_scalar(
        "INSERT INTO groups (name, created_at, updated_at) VALUES ('embedders', now(), now()) \
         RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO group_users (group_id, user_id, created_at, updated_at) \
         VALUES ($1, 3, now(), now())",
    )
    .bind(group)
    .execute(&db.pool)
    .await
    .unwrap();
    set_setting(
        &db.pool,
        "embedded_media_post_allowed_groups",
        GROUP_LIST,
        &group.to_string(),
    )
    .await;
    assert_eq!(images(&st, post, 1).await, 1);
    sqlx::query(
        "INSERT INTO post_revisions (user_id, post_id, modifications, number, created_at, updated_at) \
         VALUES (4, $1, '{}', 99, now(), now())",
    )
    .bind(post)
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(images(&st, post, 1).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_user_gets_as_many_as_the_limit() {
    let (db, st, post) = setup().await;
    sqlx::query("UPDATE users SET trust_level = 0 WHERE id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    for limit in [0, 1, 2] {
        set_setting(
            &db.pool,
            "newuser_max_embedded_media",
            INTEGER,
            &limit.to_string(),
        )
        .await;
        assert_eq!(images(&st, post, 3).await, limit, "limit {limit}");
    }
}
