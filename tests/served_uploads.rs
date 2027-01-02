//! GET /uploads/*: what nginx and UploadsController#show serve between
//! them, and the sandbox policy on all of it. The expectations are
//! uploads_controller_spec's "#show", content_security_policy_spec's
//! "sandbox content security policy" and config/nginx.sample.conf.

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{HeaderMap, Request, header};
use http_body_util::BodyExt;
use tower::ServiceExt;

use crate::common;
use common::chat_client::Client;
use common::{TestDb, config, set_setting, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;

const BOOL: i32 = 5;
const PAGE: &str = "<script>alert(document.domain)</script>";

async fn setup(name: &str) -> (TestDb, AppState, PathBuf) {
    let public = std::env::temp_dir().join(format!("served-uploads-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&public);
    std::fs::create_dir_all(public.join("uploads/default/original/1X")).unwrap();
    let db = TestDb::new().await;
    let mut config = config(RailsEnv::Test, &[]);
    config.public_dir = public.clone();
    let st = state(db.pool.clone(), config).await;
    (db, st, public)
}

/// A stored file and its upload, named `filename`; returns its url.
async fn upload(db: &TestDb, public: &std::path::Path, digit: char, filename: &str) -> String {
    let sha1 = digit.to_string().repeat(40);
    let extension = filename.rsplit_once('.').unwrap().1;
    let url = format!("/uploads/default/original/1X/{sha1}.{extension}");
    std::fs::write(public.join(&url[1..]), PAGE).unwrap();
    sqlx::query(
        "INSERT INTO uploads (user_id, original_filename, filesize, url, sha1, extension, \
         created_at, updated_at) VALUES (-1, $1, $2, $3, $4, $5, now(), now())",
    )
    .bind(filename)
    .bind(PAGE.len() as i32)
    .bind(&url)
    .bind(&sha1)
    .bind(extension)
    .execute(&db.pool)
    .await
    .unwrap();
    url
}

async fn get(st: &AppState, path: &str, extra: &[(&str, &str)]) -> (u16, HeaderMap, String) {
    let mut request = Request::get(path).header(header::HOST, "test.localhost");
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let response = discourse_rs::app(st.clone())
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, headers) = (response.status().as_u16(), response.headers().clone());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

fn value<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).map_or("", |v| v.to_str().unwrap())
}

#[tokio::test]
async fn files_are_sandboxed_and_only_safe_ones_are_shown() {
    let (db, st, public) = setup("sandbox").await;
    for (digit, filename, kind, disposition) in [
        ('a', "logo.svg", "image/svg+xml", "attachment"),
        (
            'b',
            "a page.html",
            "text/html",
            "attachment; filename=\"a page.html\"; filename*=UTF-8''a%20page.html",
        ),
        (
            'c',
            "notes.txt",
            "text/plain",
            "attachment; filename=\"notes.txt\"; filename*=UTF-8''notes.txt",
        ),
        (
            'd',
            "small.pdf",
            "application/pdf",
            "inline; filename=\"small.pdf\"; filename*=UTF-8''small.pdf",
        ),
        ('e', "photo.png", "image/png", ""),
    ] {
        let url = upload(&db, &public, digit, filename).await;
        let (status, headers, body) = get(&st, &url, &[]).await;
        assert_eq!((status, body.as_str()), (200, PAGE), "{filename}");
        assert_eq!(
            value(&headers, "content-security-policy"),
            "sandbox;",
            "{filename}"
        );
        assert_eq!(
            value(&headers, "content-disposition"),
            disposition,
            "{filename}"
        );
        assert!(
            value(&headers, "content-type").starts_with(kind),
            "{filename}: {headers:?}"
        );
    }
    let pdf = format!("/uploads/default/original/1X/{}.pdf", "d".repeat(40));
    let (_, headers, _) = get(&st, &format!("{pdf}?dl=1"), &[]).await;
    assert!(value(&headers, "content-disposition").starts_with("attachment;"));
    let (status, _, body) = get(&st, &pdf, &[("range", "bytes=0-7")]).await;
    assert_eq!((status, body.as_str()), (206, &PAGE[..8]));
    // By sha1, whatever the extension.
    let (status, _, _) = get(
        &st,
        &format!("/uploads/default/{}.json", "d".repeat(40)),
        &[],
    )
    .await;
    assert_eq!(status, 200);
    let _ = std::fs::remove_dir_all(public);
}

#[tokio::test]
async fn downloads_need_an_upload_and_who_may_have_it() {
    let (db, st, public) = setup("access").await;
    let pdf = upload(&db, &public, 'a', "small.pdf").await;
    let png = upload(&db, &public, 'b', "photo.png").await;
    let (status, _, body) = get(&st, &pdf, &[("x-requested-with", "XMLHttpRequest")]).await;
    assert_eq!(status, 400);
    assert!(body.contains("XHR not allowed"), "{body}");

    set_setting(&db.pool, "prevent_anons_from_downloading_files", BOOL, "t").await;
    assert_eq!(get(&st, &pdf, &[]).await.0, 404);
    assert_eq!(get(&st, &png, &[]).await.0, 200);
    let mut member = Client::logged_in(st.clone(), "user1").await;
    assert_eq!(member.page(&pdf).await, (200, PAGE.to_string()));

    // A file no upload has: deleted, or never one.
    for path in [
        format!("uploads/default/original/1X/{}.pdf", "c".repeat(40)),
        format!(
            "uploads/tombstone/default/original/1X/{}.pdf",
            "a".repeat(40)
        ),
        "uploads/default/notes.html".to_string(),
    ] {
        let file = public.join(&path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, PAGE).unwrap();
        assert_eq!(member.page(&format!("/{path}")).await.0, 404, "{path}");
    }
    // An upload whose url is nothing stored here.
    sqlx::query("UPDATE uploads SET url = 'invalid-url' WHERE sha1 = $1")
        .bind("a".repeat(40))
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(member.page(&pdf).await.0, 404);
    let _ = std::fs::remove_dir_all(public);
}

#[tokio::test]
async fn a_generated_svg_is_sandboxed_and_a_page_is_not() {
    let (_db, st, public) = setup("generated").await;
    let path = "/discobot/certificate.svg?date=Jan%202%202027&type=new&user_id=3";
    let mut member = Client::logged_in(st.clone(), "user1").await;
    let (status, headers, body) = member.page_with_headers(path).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("<svg"), "{body}");
    assert_eq!(value(&headers, "content-security-policy"), "sandbox;");
    let (status, headers, _) = get(&st, "/latest", &[]).await;
    assert_eq!(status, 200);
    assert!(!headers.contains_key("content-security-policy"));
    let _ = std::fs::remove_dir_all(public);
}
