//! Headless mode (DISCOURSE_HEADLESS): discourse-rs as a backend only, for a
//! client of one's own. The JSON API, the message bus, uploads and images
//! are served as always; the pages are not. A page Rails also answers as
//! JSON (routes::json_twin_page, and `/`) answers JSON whatever the Accept
//! header asks for, and any other HTML response becomes Rails' JSON
//! not-found, so a reader never lands on the port's own client. The
//! server-rendered steps a backend still owns are kept: the login
//! protocols (`/auth/` OAuth callbacks, `/session/` SSO, one-time password
//! and second factor, `/user-api-key` authorization), `/finish-installation`
//! for the first admin, and `/embed/` comments on other sites.

use axum::extract::{Request, State};
use axum::http::header::{ACCEPT, CONTENT_TYPE};
use axum::http::{HeaderValue, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Json, Response};
use serde_json::json;

use crate::AppState;

/// Paths whose HTML is kept in headless mode.
const KEPT_PAGES: &[&str] = &[
    "/auth/",
    "/session/",
    "/user-api-key",
    "/finish-installation",
    "/embed/",
];

pub async fn layer(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    if !state.config.headless {
        return next.run(request).await;
    }
    let path = request.uri().path().to_string();
    // The pages' live stream carries HTML fragments only.
    if path == "/live" || path.starts_with("/live/") {
        return crate::routes::not_found_response(&state);
    }
    if (request.method() == Method::GET || request.method() == Method::HEAD)
        && (path == "/" || crate::routes::json_twin_page(&path))
        && !crate::routes::wants_json(request.uri().query(), request.headers())
    {
        request
            .headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("application/json"));
    }
    let response = next.run(request).await;
    if !is_html(&response) || response.status().is_redirection() || kept(&path) {
        return response;
    }
    if response.status().is_server_error() {
        let status = response.status();
        let reason = status.canonical_reason().unwrap_or("Internal Server Error");
        return (status, Json(json!({"errors": [reason]}))).into_response();
    }
    crate::routes::not_found_response(&state)
}

fn is_html(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().starts_with("text/html"))
}

fn kept(path: &str) -> bool {
    KEPT_PAGES.iter().any(|p| path.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_login_protocols_and_embeds() {
        assert!(kept("/auth/github/callback"));
        assert!(kept("/session/sso_provider"));
        assert!(kept("/user-api-key/new"));
        assert!(kept("/finish-installation/register"));
        assert!(kept("/embed/comments"));
        assert!(!kept("/latest"));
        assert!(!kept("/t/some-topic/1"));
        assert!(!kept("/login"));
    }
}
