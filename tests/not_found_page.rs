//! The not-found page for browsers: a 404 the handlers answer as JSON
//! becomes the page for a request that does not show JSON errors. Its
//! fragment (topics#show's extras.html) is covered by the write cases.

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{TestDb, config, state};
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use sqlx::PgPool;
use tower::ServiceExt;

async fn get(pool: &PgPool, path: &str, xhr: bool) -> (StatusCode, String, String) {
    let app = discourse_rs::app(state(pool.clone(), config(RailsEnv::Test, &[])).await);
    let mut request = Request::get(path).header(header::HOST, "test.localhost");
    if xhr {
        request = request.header("x-requested-with", "XMLHttpRequest");
    }
    let response = app
        .oneshot(request.body(Body::empty()).unwrap())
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
    (
        status,
        content_type,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[tokio::test]
async fn browsers_get_the_not_found_page() {
    let db = TestDb::new().await;
    let (status, content_type, body) = get(&db.pool, "/t/nope-nope", false).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(content_type.starts_with("text/html"), "{content_type}");
    assert!(body.contains("<title>Page Not Found - "), "{body}");
    assert!(body.contains(r#"<div id="main-outlet" class="wrap not-found-container">"#));
    assert!(body.contains("Oops! That page doesn’t exist or is private."));
    assert!(body.contains(r#"name="q" value="nope nope""#));
    assert!(body.contains(r#"<h2 class="recent-topics-title">Recent topics</h2>"#));

    // A missing topic of a slug and id searches for the slug.
    let (_, _, body) = get(&db.pool, "/t/made-up-topic/999999", false).await;
    assert!(body.contains(r#"value="made up topic""#));

    // Other 404s get the page too, searching for nothing.
    let (status, content_type, body) = get(&db.pool, "/u/nobody-at-all", false).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(content_type.starts_with("text/html"), "{content_type}");
    assert!(body.contains(r#"name="q" value="""#));
}

#[tokio::test]
async fn json_and_xhr_requests_keep_the_json_error() {
    let db = TestDb::new().await;
    for (path, xhr) in [("/t/nope-nope.json", false), ("/t/nope-nope", true)] {
        let (status, content_type, body) = get(&db.pool, path, xhr).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(content_type.starts_with("application/json"), "{path}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["error_type"], "not_found");
        assert!(
            json["extras"]["html"]
                .as_str()
                .unwrap()
                .contains(r#"value="nope nope""#)
        );
    }
}

#[tokio::test]
async fn login_only_pages_are_not_found_for_anonymous_browsers() {
    // Rails rescues NotLoggedIn on a page request as not found; JSON and
    // XHR requests keep the 403.
    let db = TestDb::new().await;
    for path in ["/read", "/new", "/drafts", "/notifications", "/review"] {
        let (status, content_type, body) = get(&db.pool, path, false).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(
            content_type.starts_with("text/html"),
            "{path}: {content_type}"
        );
        assert!(body.contains("<title>Page Not Found - "), "{path}");

        let (status, _, body) = get(&db.pool, path, true).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["error_type"], "not_logged_in", "{path}");
    }
}

async fn send(
    pool: &PgPool,
    method: &str,
    path: &str,
    accept: &str,
) -> (StatusCode, String, String) {
    let app = discourse_rs::app(state(pool.clone(), config(RailsEnv::Test, &[])).await);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "test.localhost")
        .header(header::ACCEPT, accept)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .or_else(|| response.headers().get(header::CONTENT_TYPE))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        location,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

/// Rails has no 405: a method a path has no route for goes on down the
/// route table to `get "*url"` (a GET finds its permalink there), and with
/// no route it is the not-found error, the page for a browser.
#[tokio::test]
async fn a_method_the_path_has_no_route_for_is_no_route() {
    let db = TestDb::new().await;
    const HTML: &str = "text/html";
    const JSON: &str = "application/json";

    // GET of a POST-only path, and an unknown path, alike.
    for path in ["/presence/update", "/do-not-disturb", "/no-such-route"] {
        let (status, content_type, body) = send(&db.pool, "GET", path, HTML).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(
            content_type.starts_with("text/html"),
            "{path}: {content_type}"
        );
        assert!(body.contains("<title>Page Not Found - "), "{path}: {body}");

        let json_path = format!("{path}.json");
        let (status, content_type, body) = send(&db.pool, "GET", &json_path, JSON).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{json_path}");
        assert!(content_type.starts_with("application/json"), "{json_path}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["error_type"], "not_found", "{json_path}");
    }

    // Writes to GET-only paths.
    for (method, path) in [
        ("POST", "/about.json"),
        ("DELETE", "/about.json"),
        ("PUT", "/permalink-check"),
        ("POST", "/no-such-route.json"),
    ] {
        let (status, content_type, body) = send(&db.pool, method, path, JSON).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        assert!(
            content_type.starts_with("application/json"),
            "{method} {path}"
        );
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["error_type"], "not_found", "{method} {path}");
    }

    // HEAD is still GET's.
    let (status, _, body) = send(&db.pool, "HEAD", "/about.json", JSON).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    let (status, _, _) = send(&db.pool, "HEAD", "/presence/update", HTML).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The catch-all's permalink, for a GET of a POST-only path.
    sqlx::query(
        "INSERT INTO permalinks (url, external_url, created_at, updated_at) \
         VALUES ('presence/update', '/latest', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (status, location, _) = send(&db.pool, "GET", "/presence/update", HTML).await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert!(location.ends_with("/latest"), "{location}");
    let (status, _, _) = send(&db.pool, "POST", "/presence/update", JSON).await;
    assert_ne!(status, StatusCode::NOT_FOUND);
}
