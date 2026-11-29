//! A moderator (staff, not admin) through the pages they use: every page's
//! current user (its reviewable counts), the review queue and the user
//! menu's review tab through `Reviewable.viewable_by`, a topic with
//! queued posts, their own profile and the admin pages Rails lets them
//! see. The queue holds reviewables they may and may not see: one not
//! reviewable by moderators, one in a category only admins see, one in a
//! private message they are not in, and a flagged message they see
//! through its flag.

use crate::common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::{TestDb, config, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

/// user3 made a moderator (with the moderators and staff groups Rails adds
/// them to), a category only admins see, and the reviewables:
/// 9401 a flag on post 52 (General), 9402 a flag on post 37 not
/// reviewable by moderators, 9403 a queued topic in the admins' category,
/// 9404 a queued reply in user2's message to user1, 9405 a queued reply in
/// topic 35, 9406 a flag on the admin's message to user1 and user2, 9407 a
/// queued reply in topic 35 not reviewable by moderators.
const SETUP: [&str; 10] = [
    "UPDATE users SET moderator = true WHERE id = 5",
    "INSERT INTO group_users (group_id, user_id, created_at, updated_at, notification_level) VALUES (2, 5, '2026-10-01 10:00:00', '2026-10-01 10:00:00', 2), (3, 5, '2026-10-01 10:00:00', '2026-10-01 10:00:00', 2)",
    "INSERT INTO categories (id, name, name_lower, slug, color, text_color, user_id, read_restricted, position, created_at, updated_at) VALUES (9401, 'Admins Only', 'admins only', 'admins-only', '0088CC', 'FFFFFF', 1, true, 99, '2026-10-01 10:00:00', '2026-10-01 10:00:00')",
    "INSERT INTO category_groups (category_id, group_id, permission_type, created_at, updated_at) VALUES (9401, 1, 1, '2026-10-01 10:00:00', '2026-10-01 10:00:00')",
    "INSERT INTO post_actions (id, post_id, user_id, post_action_type_id, created_at, updated_at, staff_took_action, targets_topic) VALUES (9401, 52, 3, 4, '2026-10-02 10:00:00', '2026-10-02 10:00:00', FALSE, FALSE), (9402, 37, 3, 4, '2026-10-02 10:01:00', '2026-10-02 10:01:00', FALSE, FALSE), (9406, 50, 4, 4, '2026-10-02 10:06:00', '2026-10-02 10:06:00', FALSE, FALSE)",
    "UPDATE posts SET inappropriate_count = 1 WHERE id IN (52, 37, 50)",
    "INSERT INTO reviewables (id, type, type_source, status, created_by_id, reviewable_by_moderator, category_id, topic_id, score, potential_spam, target_id, target_type, target_created_by_id, payload, version, latest_score, force_review, potentially_illegal, created_at, updated_at) VALUES \
     (9401, 'ReviewableFlaggedPost', 'core', 0, 3, TRUE, 4, 35, 5, FALSE, 52, 'Post', 2, '{\"targets_topic\":false}', 0, '2026-10-02 10:00:00', FALSE, FALSE, '2026-10-02 10:00:00', '2026-10-02 10:00:00'), \
     (9402, 'ReviewableFlaggedPost', 'core', 0, 3, FALSE, 4, 35, 5, FALSE, 37, 'Post', 4, '{\"targets_topic\":false}', 0, '2026-10-02 10:01:00', FALSE, FALSE, '2026-10-02 10:01:00', '2026-10-02 10:01:00'), \
     (9403, 'ReviewableQueuedPost', 'core', 0, 3, TRUE, 9401, NULL, 6, FALSE, NULL, NULL, 3, '{\"raw\": \"A new topic for the admins waiting for approval.\", \"title\": \"A queued topic for admins\"}', 0, '2026-10-02 10:02:00', TRUE, FALSE, '2026-10-02 10:02:00', '2026-10-02 10:02:00'), \
     (9404, 'ReviewableQueuedPost', 'core', 0, 4, TRUE, NULL, 44, 6, FALSE, NULL, NULL, 4, '{\"raw\": \"A queued reply in a message.\"}', 0, '2026-10-02 10:03:00', TRUE, FALSE, '2026-10-02 10:03:00', '2026-10-02 10:03:00'), \
     (9405, 'ReviewableQueuedPost', 'core', 0, 2, TRUE, 4, 35, 6, FALSE, NULL, NULL, 2, '{\"raw\": \"A queued reply moderators review.\"}', 0, '2026-10-02 10:04:00', TRUE, FALSE, '2026-10-02 10:04:00', '2026-10-02 10:04:00'), \
     (9406, 'ReviewableFlaggedPost', 'core', 0, 4, TRUE, NULL, 43, 5, FALSE, 50, 'Post', 1, '{\"targets_topic\":false}', 0, '2026-10-02 10:06:00', FALSE, FALSE, '2026-10-02 10:06:00', '2026-10-02 10:06:00'), \
     (9407, 'ReviewableQueuedPost', 'core', 0, 2, FALSE, 4, 35, 6, FALSE, NULL, NULL, 2, '{\"raw\": \"A queued reply only admins review.\"}', 0, '2026-10-02 10:07:00', TRUE, FALSE, '2026-10-02 10:07:00', '2026-10-02 10:07:00')",
    "INSERT INTO reviewable_scores (id, reviewable_id, user_id, reviewable_score_type, status, score, take_action_bonus, user_accuracy_bonus, created_at, updated_at) VALUES (9401, 9401, 3, 4, 0, 5, 0, 0, '2026-10-02 10:00:00', '2026-10-02 10:00:00'), (9402, 9402, 3, 4, 0, 5, 0, 0, '2026-10-02 10:01:00', '2026-10-02 10:01:00'), (9406, 9406, 4, 4, 0, 5, 0, 0, '2026-10-02 10:06:00', '2026-10-02 10:06:00')",
    "INSERT INTO reviewable_histories (id, reviewable_id, reviewable_history_type, status, created_by_id, created_at, updated_at) VALUES (9401, 9401, 0, 0, 3, '2026-10-02 10:00:00', '2026-10-02 10:00:00'), (9402, 9402, 0, 0, 3, '2026-10-02 10:01:00', '2026-10-02 10:01:00'), (9403, 9403, 0, 0, 3, '2026-10-02 10:02:00', '2026-10-02 10:02:00'), (9404, 9404, 0, 0, 4, '2026-10-02 10:03:00', '2026-10-02 10:03:00'), (9405, 9405, 0, 0, 2, '2026-10-02 10:04:00', '2026-10-02 10:04:00'), (9406, 9406, 0, 0, 4, '2026-10-02 10:06:00', '2026-10-02 10:06:00'), (9407, 9407, 0, 0, 2, '2026-10-02 10:07:00', '2026-10-02 10:07:00')",
    "UPDATE topics SET reviewable_score = 5 WHERE id IN (35, 43)",
];

/// The pending reviewables the moderator sees.
const VISIBLE: [i64; 3] = [9401, 9405, 9406];

struct Client {
    state: AppState,
    cookies: Vec<(String, String)>,
    csrf: Option<String>,
}

impl Client {
    async fn send(
        &mut self,
        method: Method,
        path: &str,
        body: &str,
        xhr: bool,
    ) -> (StatusCode, String) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "test.localhost");
        if xhr {
            request = request.header("x-requested-with", "XMLHttpRequest");
            if let Some(token) = &self.csrf {
                request = request.header("x-csrf-token", token.as_str());
            }
        }
        if !self.cookies.is_empty() {
            let cookies: Vec<String> = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            request = request.header(header::COOKIE, cookies.join("; "));
        }
        if !body.is_empty() {
            request = request.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        let response = discourse_rs::app(self.state.clone())
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        for v in response.headers().get_all(header::SET_COOKIE) {
            let pair = v.to_str().unwrap().split(';').next().unwrap();
            let (name, value) = pair.split_once('=').unwrap();
            self.cookies.retain(|(n, _)| n != name);
            if !value.is_empty() {
                self.cookies.push((name.to_string(), value.to_string()));
            }
        }
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn logged_in(state: AppState, username: &str) -> Client {
        let mut client = Client {
            state,
            cookies: Vec::new(),
            csrf: None,
        };
        let (_, csrf) = client
            .send(Method::GET, "/session/csrf.json", "", true)
            .await;
        let csrf: Value = serde_json::from_str(&csrf).unwrap();
        client.csrf = csrf["csrf"].as_str().map(str::to_string);
        let (status, body) = client
            .send(
                Method::POST,
                "/session",
                &format!("login={username}&password=password"),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        client
    }

    async fn page(&mut self, path: &str) -> (StatusCode, String) {
        self.send(Method::GET, path, "", false).await
    }

    async fn json(&mut self, path: &str) -> (StatusCode, Value) {
        let (status, body) = self.send(Method::GET, path, "", true).await;
        let json = serde_json::from_str(&body).unwrap_or_else(|_| panic!("{status}: {body}"));
        (status, json)
    }

    /// A streamed response's body, such as the page's /live stream.
    async fn open(&self, path: &str) -> Body {
        let cookies: Vec<String> = self
            .cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let response = discourse_rs::app(self.state.clone())
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "test.localhost")
                    .header(header::COOKIE, cookies.join("; "))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        response.into_body()
    }
}

async fn setup() -> (TestDb, AppState) {
    let db = TestDb::new().await;
    for sql in SETUP {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
    }
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    (db, st)
}

fn ids(list: &Value) -> Vec<i64> {
    let mut ids: Vec<i64> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn the_current_user_counts_what_the_moderator_may_review() {
    let (_db, st) = setup().await;
    let mut moderator = Client::logged_in(st.clone(), "user3").await;
    let (status, json) = moderator.json("/session/current.json").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["current_user"]["moderator"], true);
    assert_eq!(json["current_user"]["reviewable_count"], 3);
    assert_eq!(json["current_user"]["unseen_reviewable_count"], 3);
    let mut admin = Client::logged_in(st, "admin").await;
    let (_, json) = admin.json("/session/current.json").await;
    assert_eq!(json["current_user"]["reviewable_count"], 7);
}

#[tokio::test]
async fn the_moderator_loads_latest_their_profile_and_a_topic() {
    let (db, st) = setup().await;
    // Replies need approval, so the topic counts its queued posts for staff.
    common::set_setting(&db.pool, "approve_post_count", 3, "1").await;
    let mut moderator = Client::logged_in(st, "user3").await;
    for path in [
        "/latest",
        "/u/user3",
        "/u/user3/summary",
        "/u/user3/activity",
    ] {
        let (status, html) = moderator.page(path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {html}");
    }
    let (status, html) = moderator
        .page("/t/parity-fixture-replies-and-posters/35")
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let (status, json) = moderator
        .json("/t/parity-fixture-replies-and-posters/35.json")
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    // 9405, not 9407 (not reviewable by moderators).
    assert_eq!(json["queued_posts_count"], 1);
    // The flagged message, through its flag.
    let (status, json) = moderator
        .json("/t/parity-fixture-pm-admin-to-user1-and-user2/43.json")
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    // The message they aren't in and isn't flagged.
    let (status, _) = moderator
        .send(
            Method::GET,
            "/t/parity-fixture-pm-user2-to-user1-archived/44.json",
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_review_queue_lists_what_the_moderator_may_review() {
    let (_db, st) = setup().await;
    let mut moderator = Client::logged_in(st, "user3").await;
    let (status, json) = moderator.json("/review.json").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(ids(&json["reviewables"]), VISIBLE.to_vec());
    assert_eq!(json["meta"]["total_rows_reviewables"], 3);
    assert_eq!(json["meta"]["reviewable_count"], 3);
    // FlaggedUserSerializer for a moderator: the IP address
    // (moderators_view_ips) but no email (moderators_view_emails is off),
    // and an admin's posts aren't theirs to delete.
    let admin = json["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == 1)
        .unwrap();
    assert!(admin.get("email").is_none(), "{admin}");
    assert_eq!(admin["ip_address"], "127.0.0.1");
    assert_eq!(admin["can_delete_all_posts"], false);

    let (status, html) = moderator.page("/review").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("data-reviewable-id=\"9401\""), "{html}");
    assert!(html.contains("data-reviewable-id=\"9406\""));
    assert!(html.contains(
        "<div class=\"review-item reviewable-queued-post\" data-reviewable-id=\"9405\">"
    ));
    assert!(
        html.contains("<div class=\"post-body\"><p>A queued reply moderators review.</p></div>")
    );
    assert!(!html.contains("data-reviewable-id=\"9402\""));
}

#[tokio::test]
async fn the_user_menus_review_tab_for_a_moderator() {
    let (_db, st) = setup().await;
    let mut moderator = Client::logged_in(st, "user3").await;
    let (status, json) = moderator.json("/review/user-menu-list.json").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(ids(&json["reviewables"]), VISIBLE.to_vec());
    assert_eq!(json["reviewable_count"], 3);
    let (status, html) = moderator.page("/user-menu?tab=review-queue").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    for id in VISIBLE {
        assert!(html.contains(&format!("href=\"/review/{id}\"")), "{html}");
    }
    assert!(!html.contains("href=\"/review/9402\""));
    // The all notifications tab carries the pending reviewables too.
    let (status, html) = moderator.page("/user-menu").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let (status, json) = moderator
        .json("/notifications.json?recent=true&limit=30")
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(ids(&json["pending_reviewables"]), VISIBLE.to_vec());
}

#[tokio::test]
async fn the_moderator_acts_on_what_they_may_review() {
    let (_db, st) = setup().await;
    let mut moderator = Client::logged_in(st, "user3").await;
    let (status, body) = moderator
        .send(
            Method::PUT,
            "/review/9401/perform/agree_and_keep?version=0",
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["reviewable_perform_result"]["reviewable_count"], 2);
    // The queued reply they may review: approved, posted as its author.
    let (status, body) = moderator
        .send(
            Method::PUT,
            "/review/9405/perform/approve_post?version=0",
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["reviewable_perform_result"]["reviewable_count"], 1);
    assert_eq!(
        json["reviewable_perform_result"]["created_post_topic_id"],
        35
    );
    let (status, json) = moderator.json("/review.json").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(ids(&json["reviewables"]), vec![9406]);
    // Not reviewable by moderators, in a hidden category, in a hidden
    // message: not found.
    for id in [9402, 9403, 9404] {
        let (status, body) = moderator
            .send(
                Method::PUT,
                &format!("/review/{id}/perform/agree_and_keep?version=0"),
                "",
                true,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
    }
    let (status, body) = moderator
        .send(
            Method::POST,
            "/review/9402/notes",
            "reviewable_note[content]=A+note",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn the_moderator_sees_the_admin_pages_rails_shows_them() {
    let (_db, st) = setup().await;
    let mut moderator = Client::logged_in(st, "user3").await;
    // admin#index is admin only, but check_xhr answers the page load with
    // the app before ensure_admin runs.
    let (status, html) = moderator.page("/admin").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("dashboard general dashboard-next"));
    for path in [
        "/admin/users/list/active",
        "/admin/users/2/user0",
        "/admin/logs/staff_action_logs",
        "/admin/reports",
        "/admin/groups",
    ] {
        let (status, html) = moderator.page(path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {html}");
    }
    // AdminConstraint: the admins' pages are not found for a moderator.
    for path in ["/admin/site_settings", "/admin/backups", "/admin/badges"] {
        let (status, _) = moderator.page(path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

/// The header avatar's toggle button as a page draws it.
fn toggle_button(html: &str) -> &str {
    let start = html
        .find(r#"id="toggle-current-user""#)
        .expect("the avatar's button");
    let end = start + html[start..].find("</button>").unwrap();
    &html[start..end]
}

/// The avatar's badge by Ember's precedence: do not disturb, then new
/// message notifications, new reviewables, unread notifications.
#[tokio::test]
async fn the_header_avatar_badge_shows_the_first_that_applies() {
    let (db, st) = setup().await;
    // Everything the moderator had seen, as nothing new before the test.
    sqlx::query(
        "UPDATE users SET seen_notification_id = COALESCE((SELECT MAX(id) FROM notifications), 0) \
         WHERE id = 5",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let mut moderator = Client::logged_in(st.clone(), "user3").await;

    // The three reviewables they may review, none seen.
    let (_, html) = moderator.page("/latest").await;
    assert!(
        toggle_button(&html).ends_with(
            r##"class="avatar" data-all-unread="0" data-unseen-reviewables="3"><a aria-label="3 new reviewables" class="badge-notification with-icon new-reviewables" href="#" title="3 new reviewables"><svg class="fa d-icon d-icon-flag svg-icon fa-width-auto svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#flag"></use></svg></a>"##
        ),
        "{}",
        toggle_button(&html)
    );
    // The admin's seven.
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (_, html) = admin.page("/latest").await;
    assert!(
        toggle_button(&html).contains(r#"title="7 new reviewables""#),
        "{}",
        toggle_button(&html)
    );

    // A new message notification comes first.
    sqlx::query(
        "INSERT INTO notifications (notification_type, user_id, topic_id, post_number, data, read, \
                                    high_priority, created_at, updated_at) \
         VALUES (6, 5, 43, 1, '{}', FALSE, TRUE, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (_, html) = moderator.page("/latest").await;
    assert!(
        toggle_button(&html).ends_with(
            r##""><a aria-label="1 new message notification" class="badge-notification with-icon new-pms" href="#" title="1 new message notification"><svg class="fa d-icon d-icon-envelope svg-icon fa-width-auto svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#envelope"></use></svg></a>"##
        ),
        "{}",
        toggle_button(&html)
    );

    // Do not disturb before anything.
    sqlx::query(
        "INSERT INTO do_not_disturb_timings (user_id, starts_at, ends_at, scheduled) \
         VALUES (5, now() - interval '1 minute', now() + interval '1 hour', FALSE)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (_, html) = moderator.page("/latest").await;
    assert!(
        toggle_button(&html).ends_with(
            r##"" data-do-not-disturb><div class="do-not-disturb-background" title="Notifications paused"><svg class="fa d-icon d-icon-discourse-dnd svg-icon fa-width-auto svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#discourse-dnd"></use></svg></div>"##
        ),
        "{}",
        toggle_button(&html)
    );
    sqlx::query("DELETE FROM do_not_disturb_timings WHERE user_id = 5")
        .execute(&db.pool)
        .await
        .unwrap();

    // The message read and the reviewables seen: the unread count, of
    // every unread notification past the last seen.
    sqlx::query("UPDATE notifications SET read = TRUE WHERE user_id = 5 AND notification_type = 6")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET last_seen_reviewable_id = 9407 WHERE id = 5")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO notifications (notification_type, user_id, topic_id, post_number, data, read, \
                                    high_priority, created_at, updated_at) \
         VALUES (1, 5, 35, 2, '{}', FALSE, FALSE, now(), now()), \
                (2, 5, 35, 3, '{}', FALSE, FALSE, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (_, html) = moderator.page("/latest").await;
    assert!(
        toggle_button(&html).ends_with(
            r##"class="avatar" data-all-unread="2" data-unseen-reviewables="0"><a aria-label="Notifications" class="badge-notification unread-notifications" href="#" title="2 unseen notifications">2</a>"##
        ),
        "{}",
        toggle_button(&html)
    );

    // Nothing.
    sqlx::query("UPDATE notifications SET read = TRUE WHERE user_id = 5")
        .execute(&db.pool)
        .await
        .unwrap();
    let (_, html) = moderator.page("/latest").await;
    assert!(
        toggle_button(&html)
            .ends_with(r#"class="avatar" data-all-unread="0" data-unseen-reviewables="0">"#),
        "{}",
        toggle_button(&html)
    );
}

/// A flag made and agreed with redraws the moderator's badge and the
/// sidebar's review count live: Jobs::NotifyReviewable's
/// /reviewable_counts, then a new message notification's /notification.
#[tokio::test(flavor = "multi_thread")]
async fn the_header_avatar_badge_follows_flags_live() {
    let (db, st) = setup().await;
    sqlx::query(
        "UPDATE users SET seen_notification_id = COALESCE((SELECT MAX(id) FROM notifications), 0) \
         , last_seen_at = now() WHERE id = 5",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let moderator = Client::logged_in(st.clone(), "user3").await;
    let mut body = moderator.open("/live?sidebar=discovery").await;
    let mut buffer = String::new();
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(
        header.starts_with(r#"<button id="toggle-current-user" hx-swap-oob="innerHTML"><img alt="" width="48" height="48" src=""#),
        "{header}"
    );
    assert!(header.contains(r#"title="3 new reviewables""#), "{header}");
    let list = common::next_sse_event(&mut body, &mut buffer, "list").await;
    assert!(list.contains("3 pending"), "{list}");

    // user1 flags the admin's post: a new reviewable moderators review.
    let mut user1 = Client::logged_in(st.clone(), "user1").await;
    let (status, reply) = user1
        .send(
            Method::POST,
            "/post_actions.json",
            "id=34&post_action_type_id=4&flag_topic=false",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    discourse_rs::jobs::drain(&st).await.unwrap();
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(header.contains(r#"title="4 new reviewables""#), "{header}");
    let list = common::next_sse_event(&mut body, &mut buffer, "list").await;
    assert!(
        list.contains(r#"hx-swap-oob="outerHTML:#d-sidebar li[data-list-item-name='review']""#),
        "{list}"
    );
    assert!(list.contains("4 pending"), "{list}");

    // The moderator agrees with it.
    let id: i64 = sqlx::query_scalar(
        "SELECT id FROM reviewables WHERE target_type = 'Post' AND target_id = 34",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let mut acting = Client::logged_in(st.clone(), "user3").await;
    let (status, reply) = acting
        .send(
            Method::PUT,
            &format!("/review/{id}/perform/agree_and_keep?version=0"),
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    discourse_rs::jobs::drain(&st).await.unwrap();
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(header.contains(r#"title="3 new reviewables""#), "{header}");

    // A new message notification takes the badge.
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO notifications (notification_type, user_id, topic_id, post_number, data, read, \
                                    high_priority, created_at, updated_at) \
         VALUES (6, 5, 43, 1, '{}', FALSE, TRUE, now(), now())",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let settings = discourse_rs::site_settings::SiteSettings::load(
        &mut tx,
        &st.site_setting_defs,
        &st.config.globals,
    )
    .await
    .unwrap();
    discourse_rs::bus::publish_notifications_state(&st.bus, &mut tx, &settings, 5)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(
        header.contains(r##"class="badge-notification with-icon new-pms" href="#" title="1 new message notification""##),
        "{header}"
    );
}

// The topic's pending posts (templates/topic.gjs, TopicView#pending_posts
// and queued_posts_count): the viewer's own queued replies under the
// posts, each with deletePending's button, and for staff the count of
// those they may review with the queue's link. DELETE /review/:id
// (ReviewablesController#destroy) is the author's alone.
#[tokio::test]
async fn a_topic_draws_its_pending_posts_and_their_author_deletes_them() {
    const PATH: &str = "/t/parity-fixture-replies-and-posters/35";
    const LIST: &str = "<div class=\"pending-posts\">";
    const NOTICE: &str = "<div class=\"has-pending-posts\">";
    let (db, st) = setup().await;
    let author: String = sqlx::query_scalar("SELECT username FROM users WHERE id = 2")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let mut author_client = Client::logged_in(st.clone(), &author).await;
    let mut moderator = Client::logged_in(st.clone(), "user3").await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let mut visitor = Client {
        state: st,
        cookies: Vec::new(),
        csrf: None,
    };

    // queued_posts_enabled? is off: nothing in the document or the page.
    let (_, json) = author_client.json(&format!("{PATH}.json")).await;
    assert!(json.get("pending_posts").is_none(), "{json}");
    let (_, html) = author_client.page(PATH).await;
    assert!(!html.contains(LIST) && !html.contains(NOTICE));

    common::set_setting(&db.pool, "approve_post_count", 3, "1").await;
    let (status, json) = author_client.json(&format!("{PATH}.json")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        json["pending_posts"],
        serde_json::json!([
            {"id": 9405, "raw": "A queued reply moderators review.", "created_at": "2026-10-02T10:04:00.000Z"},
            {"id": 9407, "raw": "A queued reply only admins review.", "created_at": "2026-10-02T10:07:00.000Z"},
        ])
    );
    assert!(json.get("queued_posts_count").is_none(), "{json}");
    let (status, html) = author_client.page(PATH).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(html.matches(LIST).count(), 1);
    assert!(!html.contains(NOTICE));
    // First under the posts, before SlowModeInfo and TopicTimerInfo.
    let list = &html[html.find(LIST).unwrap()..];
    let list = &list[..list.find("<div class=\"topic-timer-info\"").unwrap()];
    let first = list.find("data-reviewable-id=\"9405\"").unwrap();
    let second = list.find("data-reviewable-id=\"9407\"").unwrap();
    assert!(first < second, "{list}");
    let item = &list[first..second];
    assert!(
        item.contains("<div class=\"reviewable-meta-data\"><span class=\"reviewable-type\">Awaiting Approval</span><span class=\"created-at\"><span class=\"relative-date\""),
        "{item}"
    );
    assert!(
        item.contains(&format!(
            "<div class=\"post-contents-wrapper\"><div class=\"created-by\"><a aria-label=\"{author}&#x27;s profile\" data-user-card=\"{author}\" href=\"/u/{author}\""
        )) || item.contains(&format!(
            "<div class=\"post-contents-wrapper\"><div class=\"created-by\"><a aria-label=\"{author}'s profile\" data-user-card=\"{author}\" href=\"/u/{author}\""
        )),
        "{item}"
    );
    assert!(
        item.contains("<img alt=\"\" width=\"48\" height=\"48\" src=\""),
        "{item}"
    );
    assert!(
        item.contains(&format!(
            ">{author}</a></span></div><div class=\"post-body\"><div><p>A queued reply moderators review.</p></div></div></div></div><div class=\"reviewable-actions\"><button class=\"btn btn-icon-text btn-danger\" type=\"button\"><svg class=\"fa d-icon d-icon-trash-can "
        )),
        "{item}"
    );
    assert!(
        item.contains("<span class=\"d-button-label\">Delete</span></button></div></div>"),
        "{item}"
    );

    // Staff: none of their own, the count of what they may review.
    for (client, notice) in [
        (
            &mut moderator,
            "This topic has <b>1</b> post pending approval",
        ),
        (&mut admin, "This topic has <b>2</b> posts pending approval"),
    ] {
        let (_, json) = client.json(&format!("{PATH}.json")).await;
        assert_eq!(json["pending_posts"], serde_json::json!([]));
        let (_, html) = client.page(PATH).await;
        assert!(!html.contains(LIST));
        assert!(
            html.contains(&format!(
                "{NOTICE}<div>{notice}</div><a href=\"/review?type=ReviewableQueuedPost&amp;topic_id=35\">view pending</a></div>"
            )),
            "{html}"
        );
    }
    let (_, html) = visitor.page(PATH).await;
    assert!(!html.contains(LIST) && !html.contains(NOTICE));

    // find_by_flagger_or_queued_post_creator: not theirs, so not found,
    // for staff too.
    for client in [&mut moderator, &mut admin] {
        let (status, body) = client.send(Method::DELETE, "/review/9405", "", true).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    let status_of = async |id: i64| -> i32 {
        sqlx::query_scalar("SELECT status FROM reviewables WHERE id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap()
    };
    assert_eq!(status_of(9405).await, 0);
    let (status, body) = author_client
        .send(Method::DELETE, "/review/9405", "", true)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        serde_json::json!({"success": "OK"})
    );
    // Reviewable.statuses[:deleted]
    assert_eq!(status_of(9405).await, 4);
    assert_eq!(status_of(9407).await, 0);
    let (_, html) = author_client.page(PATH).await;
    assert!(!html.contains("data-reviewable-id=\"9405\""));
    assert!(html.contains("data-reviewable-id=\"9407\""));
    let (_, json) = admin.json(&format!("{PATH}.json")).await;
    assert_eq!(json["queued_posts_count"], 1);

    let (status, body) = author_client
        .send(Method::DELETE, "/review/9407", "", true)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(status_of(9407).await, 4);
    let (_, html) = author_client.page(PATH).await;
    assert!(!html.contains(LIST));
    let (_, html) = admin.page(PATH).await;
    assert!(!html.contains(NOTICE));
}
