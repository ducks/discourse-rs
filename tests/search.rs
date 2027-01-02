//! Search for anonymous users. The documents are covered by the parity
//! golden files; these pin the search log, the HTML page, and rules the
//! fixtures can't show.

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{TestDb, config, set_setting, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;

const BOOL: i32 = 5;

async fn get_with(
    app_state: &AppState,
    path: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, Vec<(String, String)>, String) {
    let app = discourse_rs::app(app_state.clone());
    let mut request = Request::get(path).header(header::HOST, "test.localhost");
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    let response = app
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

async fn get(pool: &PgPool, path: &str) -> (StatusCode, Vec<(String, String)>, String) {
    get_with(
        &state(pool.clone(), config(RailsEnv::Test, &[])).await,
        path,
        &[],
    )
    .await
}

fn post_ids(body: &str) -> Vec<i64> {
    let json: Value = serde_json::from_str(body).unwrap();
    json["grouped_search_result"]["post_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn logs_searches_and_folds_extensions_of_the_last_term() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let (status, headers, body) = get_with(
        &app_state,
        "/search/query.json?term=fix",
        &[
            ("User-Agent", "Mozilla/5.0 test"),
            ("Discourse-Pageview-Session-Id", "abc123"),
            ("X-Forwarded-For", "10.1.2.3, 127.0.0.1"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "x-robots-tag" && v == "noindex")
    );
    let json: Value = serde_json::from_str(&body).unwrap();
    let id = json["grouped_search_result"]["search_log_id"]
        .as_i64()
        .unwrap();
    let row: (String, i32, String, Option<String>, Option<String>, bool) = sqlx::query_as(
        "SELECT term, search_type, host(ip_address), user_agent, session_id, crawler FROM search_logs WHERE id = $1",
    )
    .bind(id as i32)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    // "Mozilla/5.0 test" names no browser engine, so it counts as a crawler.
    assert_eq!(
        row,
        (
            "fix".into(),
            1,
            "10.1.2.3".into(),
            Some("Mozilla/5.0 test".into()),
            Some("abc123".into()),
            true
        )
    );

    // Same IP within 5 s, term extended: the row is updated, not added.
    let (_, _, body) = get_with(
        &app_state,
        "/search.json?q=fixture",
        &[("X-Forwarded-For", "10.1.2.3")],
    )
    .await;
    let json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["grouped_search_result"]["search_log_id"], id);
    let (term, search_type): (String, i32) =
        sqlx::query_as("SELECT term, search_type FROM search_logs WHERE id = $1")
            .bind(id as i32)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!((term.as_str(), search_type), ("fixture", 1));

    // A different term, or another IP, gets its own row.
    let (_, _, body) = get_with(
        &app_state,
        "/search.json?q=parity",
        &[("X-Forwarded-For", "10.1.2.3")],
    )
    .await;
    let json: Value = serde_json::from_str(&body).unwrap();
    let second = json["grouped_search_result"]["search_log_id"]
        .as_i64()
        .unwrap();
    assert_ne!(second, id);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM search_logs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
    let search_type: i32 = sqlx::query_scalar("SELECT search_type FROM search_logs WHERE id = $1")
        .bind(second as i32)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(search_type, 2, "full page");

    // Too-short terms are logged before validation; exclude_topics never is.
    let (_, _, body) = get_with(
        &app_state,
        "/search.json?q=ab%20cd",
        &[("X-Forwarded-For", "10.9.9.9")],
    )
    .await;
    assert_eq!(body, r#"{"grouped_search_result":null}"#);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM search_logs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 3);
    let (_, _, body) = get_with(
        &app_state,
        "/search/query.json?term=fixture&type_filter=exclude_topics",
        &[("X-Forwarded-For", "10.9.9.8")],
    )
    .await;
    let json: Value = serde_json::from_str(&body).unwrap();
    assert!(json["grouped_search_result"].get("search_log_id").is_none());
}

#[tokio::test]
async fn does_not_log_when_disabled() {
    let db = TestDb::new().await;
    set_setting(&db.pool, "log_search_queries", BOOL, "f").await;
    let (_, _, body) = get(&db.pool, "/search.json?q=fixture").await;
    let json: Value = serde_json::from_str(&body).unwrap();
    assert!(json["grouped_search_result"].get("search_log_id").is_none());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM search_logs")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn secures_and_ranks_results() {
    let db = TestDb::new().await;
    // Topic 38 lives in Sub General; moving it to Staff hides its post.
    // (Sub General's About post stopped matching when a9aa461c25e
    // shortened the category definition template.)
    let (_, _, body) = get(&db.pool, "/search.json?q=subcategory").await;
    assert_eq!(post_ids(&body), vec![42]);
    sqlx::query("UPDATE topics SET category_id = 3 WHERE id = 38")
        .execute(&db.pool)
        .await
        .unwrap();
    let (_, _, body) = get(&db.pool, "/search.json?q=subcategory").await;
    assert_eq!(post_ids(&body), Vec::<i64>::new());

    // Closed and archived topics rank below open ones with the same match.
    let (_, _, body) = get(&db.pool, "/search.json?q=fixture").await;
    let ids = post_ids(&body);
    let pos = |id: i64| ids.iter().position(|x| *x == id).unwrap();
    assert!(pos(35) < pos(40), "open before closed: {ids:?}");
    assert!(pos(40) < pos(46), "closed before archived: {ids:?}");

    // An anonymous search of someone's messages is invalid access.
    let (status, _, _) = get(&db.pool, "/search.json?q=fixture%20personal_messages:user1").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn results_keep_each_topics_tags_and_solved_state() {
    let db = TestDb::new().await;
    set_setting(&db.pool, "discourse_solved_enabled", BOOL, "t").await;
    set_setting(&db.pool, "tagging_enabled", BOOL, "t").await;
    sqlx::raw_sql(
        "INSERT INTO discourse_solved_category_settings (category_id, enable_accepted_answers, empty_box_on_unsolved, created_at, updated_at)
         VALUES (4, true, true, now(), now());
         INSERT INTO discourse_solved_solved_topics (topic_id, answer_post_id, accepter_user_id, created_at, updated_at)
         VALUES (35, 37, 2, now(), now());
         INSERT INTO discourse_solved_topic_answers (solved_topic_id, answer_post_id, accepter_user_id, created_at, updated_at)
         SELECT id, 37, 2, now(), now() FROM discourse_solved_solved_topics WHERE topic_id = 35;
         INSERT INTO tags (name, slug, description, created_at, updated_at)
         VALUES ('search-first', 'search-first', 'First result', now(), now()),
                ('search-second', 'search-second', 'Second result', now(), now());
         DELETE FROM topic_tags WHERE topic_id IN (35, 38);
         INSERT INTO topic_tags (topic_id, tag_id, created_at, updated_at)
         SELECT 35, id, now(), now() FROM tags WHERE name = 'search-first';
         INSERT INTO topic_tags (topic_id, tag_id, created_at, updated_at)
         SELECT 38, id, now(), now() FROM tags WHERE name = 'search-second';",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let (status, _, body) = get(&db.pool, "/search.json?q=fixture").await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_str(&body).unwrap();
    let topics = json["topics"].as_array().unwrap();
    let first = topics.iter().find(|t| t["id"] == 35).unwrap();
    let second = topics.iter().find(|t| t["id"] == 38).unwrap();
    assert_eq!(first["tags"].as_array().unwrap().len(), 1);
    assert_eq!(second["tags"].as_array().unwrap().len(), 1);
    assert_eq!(first["tags"][0]["name"], "search-first");
    assert_eq!(second["tags"][0]["name"], "search-second");
    assert_eq!(first["tags_descriptions"]["search-first"], "First result");
    assert_eq!(
        second["tags_descriptions"]["search-second"],
        "Second result"
    );
    assert_eq!(first["has_accepted_answer"], true);
    assert_eq!(second["has_accepted_answer"], false);
    assert_eq!(first["can_have_answer"], true);
    // Always sent, false without the empty box (5ad3cbd2e3d).
    assert_eq!(second["can_have_answer"], false);
}

#[tokio::test]
async fn renders_a_results_page() {
    let db = TestDb::new().await;
    let (status, headers, html) = get(&db.pool, "/search?q=fixture").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "x-robots-tag" && v == "noindex")
    );
    assert!(
        html.contains("<title>Search results for &#x27;fixture&#x27; - Discourse</title>")
            || html.contains("<title>Search results for &#39;fixture&#x27; - Discourse</title>")
            || html.contains("<title>Search results for &#39;fixture&#39; - Discourse</title>")
            || html.contains("<title>Search results for 'fixture' - Discourse</title>"),
        "{html}"
    );
    assert!(html.contains(r#"href="/t/parity-fixture-replies-and-posters/35""#));
    assert!(html.contains("A topic in a subcategory carrying a tag"));
    assert!(html.contains(r#"value="fixture""#));
    // FullPageSearch's markup: the types, the result count, the entries
    // and the footer, the page's body class.
    assert!(html.contains(r#"class="search-types__type active" data-search-type="topics_posts""#));
    assert!(html.contains(
        r#"<h2 aria-live="polite" class="result-count" id="search-result-count"><span>4 results for</span><span class='term'>fixture</span></h2>"#
    ));
    assert_eq!(
        html.matches(r#"<div role="listitem" class="fps-result">"#)
            .count(),
        4
    );
    assert!(html.contains(r#"<h3 class="search-footer">No more results found.</h3>"#));
    assert!(html.contains("search-page"));
    // The full-page search has no header search button.
    assert!(!html.contains(r#"id="search-button""#));

    let (status, _, html) = get(&db.pool, "/search").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<title>Search results for &#39;&#39; - Discourse</title>"));
    assert!(!html.contains("No results found"));
    assert!(html.contains(r#"<div aria-label="results" class="search-results" role="region">"#));

    let (status, _, html) = get(&db.pool, "/search?q=nothingmatchesatall").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<div class=\"no-results-container\"><h3>No results found.</h3>"));
    assert!(
        html.contains(
            r#"<form action="//google.com/search" class="inline-form" id="google-search">"#
        )
    );

    // The mobile search button's context: the checkbox, off, and no
    // context search without a term.
    let (status, _, html) = get(
        &db.pool,
        "/search?context=topic&context_id=35&skip_context=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(
        r#"<div class="search-context"><label><input name="searchContext" type="checkbox">Search this topic</label></div>"#
    ));
    // With a term the page searches, in the context unless skipped.
    let (status, _, _) = get(
        &db.pool,
        "/search?q=fixture&context=topic&context_id=35&skip_context=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The users type lists the matching users; categories & tags the
    // matching categories.
    let (status, _, html) = get(&db.pool, "/search?q=user1&search_type=users").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"class="search-types__type active" data-search-type="users""#));
    assert!(html.contains(r#"<a class="fps-user-item""#));
    assert!(html.contains(r#"<span class="username">user1</span>"#));
    let (status, _, html) = get(&db.pool, "/search?q=gen&search_type=categories_tags").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"<h4 class="category-heading">Categories</h4>"#));
    assert!(html.contains(r#"fps-category-item" style="#));

    let (status, _, body) = get(&db.pool, "/search?q=ba").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("invalid_parameters"));
}

#[tokio::test]
async fn counts_the_advanced_filters_in_use() {
    let db = TestDb::new().await;
    // A category, an `in:` filter and a status: three of the panel's filters.
    let (status, _, html) = get(
        &db.pool,
        "/search?q=fixture%20%23general%20in:first%20status:open",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"<span class="badge-notification">3</span>Advanced filters"#));
    assert!(html.contains(r#"<script type="application/json" id="search-advanced-data">"#));
    // No results for a visitor: the Google search, no new topic link.
    let (_, _, html) = get(&db.pool, "/search?q=zzzzzz").await;
    assert!(html.contains(
        r#"<div class="no-results-suggestion">Can’t find what you’re looking for? Try searching with Google instead:</div>"#
    ));
}

/// A term over the limits is a 400 wherever it is searched: the message to
/// a request for JSON, the not-found page to a browser.
#[tokio::test]
async fn refuses_a_term_over_the_limits() {
    let db = TestDb::new().await;
    let words: Vec<String> = (1..=51).map(|n| format!("word{n}")).collect();
    let words = words.join("+");
    for path in ["/search.json?q=", "/latest.json?search="] {
        let (status, _, body) = get(&db.pool, &format!("{path}{words}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert!(body.contains("Your search query is too long"), "{body}");
    }
    for path in ["/search?q=", "/latest?search="] {
        let (status, headers, body) = get(&db.pool, &format!("{path}{words}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-type" && v.starts_with("text/html")),
            "{headers:?}"
        );
        assert!(body.contains("<html"), "{path}");
    }
    let (status, _, _) = get(&db.pool, "/search.json?q=word1+word2").await;
    assert_eq!(status, StatusCode::OK);
}
