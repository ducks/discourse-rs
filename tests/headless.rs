//! Headless mode (DISCOURSE_HEADLESS, crate::headless): pages answer as
//! their JSON documents whatever the browser asks for, and nothing else
//! answers HTML.

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{TestDb, config, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

/// What a browser sends for a page load.
const BROWSER_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

struct Reply {
    status: StatusCode,
    content_type: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        assert!(
            self.content_type.starts_with("application/json"),
            "{} {}: {}",
            self.status,
            self.content_type,
            &self.body[..self.body.len().min(200)]
        );
        serde_json::from_str(&self.body).unwrap()
    }
}

async fn browse(st: &AppState, path: &str) -> Reply {
    let request = Request::get(path)
        .header(header::HOST, "test.localhost")
        .header(header::ACCEPT, BROWSER_ACCEPT)
        .body(Body::empty())
        .unwrap();
    let response = discourse_rs::app(st.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        content_type,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

async fn headless(db: &TestDb) -> AppState {
    let mut cfg = config(RailsEnv::Test, &[]);
    cfg.headless = true;
    state(db.pool.clone(), cfg).await
}

fn assert_not_found(reply: &Reply) {
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    assert_eq!(reply.json()["error_type"], "not_found");
}

#[tokio::test]
async fn pages_answer_as_their_json_documents() {
    let db = TestDb::new().await;
    let st = headless(&db).await;

    let latest = browse(&st, "/latest").await;
    assert_eq!(latest.status, StatusCode::OK);
    assert!(latest.json()["topic_list"]["topics"].is_array());

    let front = browse(&st, "/").await;
    assert_eq!(front.status, StatusCode::OK);
    assert!(front.json()["topic_list"].is_object());

    let (id, slug): (i32, String) = sqlx::query_as(
        "SELECT id, slug FROM topics WHERE archetype = 'regular' AND visible \
         AND deleted_at IS NULL ORDER BY id LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let topic = browse(&st, &format!("/t/{slug}/{id}")).await;
    assert_eq!(topic.status, StatusCode::OK);
    let topic = topic.json();
    assert_eq!(topic["id"], id);
    assert!(topic["post_stream"]["posts"].is_array());

    let categories = browse(&st, "/categories").await;
    assert_eq!(categories.status, StatusCode::OK);
    assert!(categories.json()["category_list"].is_object());
}

#[tokio::test]
async fn other_pages_are_not_found() {
    let db = TestDb::new().await;
    let st = headless(&db).await;

    // A page with no JSON document, an unknown path, and the pages' live
    // stream and fragments.
    for path in ["/login", "/no-such-page", "/live", "/user-menu"] {
        assert_not_found(&browse(&st, path).await);
    }
}

#[tokio::test]
async fn the_api_is_unchanged() {
    let db = TestDb::new().await;
    let st = headless(&db).await;

    let site = browse(&st, "/site.json").await;
    assert_eq!(site.status, StatusCode::OK);
    assert!(site.json()["categories"].is_array());

    let status = browse(&st, "/srv/status").await;
    assert_eq!(status.status, StatusCode::OK);
}

#[tokio::test]
async fn pages_are_served_when_not_headless() {
    let db = TestDb::new().await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;

    let latest = browse(&st, "/latest").await;
    assert_eq!(latest.status, StatusCode::OK);
    assert!(
        latest.content_type.starts_with("text/html"),
        "{}",
        latest.content_type
    );
}
