//! GET /uploads/*: the local store's files. Rails splits them between nginx
//! (config/nginx.sample.conf), which serves images, fonts, thumbnails and
//! stylesheets as they are, and UploadsController#show, which serves the
//! rest to who may download them. Every one is sandboxed
//! (ContentSecurityPolicy.sandbox!): opened as a page of its own, a file
//! someone uploaded runs nothing on the forum's origin.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tower::ServiceExt;
use tower_http::services::{ServeDir, ServeFile};

use crate::file_store::{self, FileStore};
use crate::guardian::Guardian;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported};

const SANDBOX: HeaderValue = HeaderValue::from_static("sandbox;");

/// What nginx serves without asking Rails.
const STATIC_EXTENSIONS: [&str; 15] = [
    "gif", "png", "jpg", "jpeg", "bmp", "tif", "tiff", "ico", "webp", "avif", "eot", "ttf", "woff",
    "woff2", "otf",
];

/// `ContentSecurityPolicy.sandbox!` for an SVG, whatever made it: a policy
/// the response already has stays.
pub async fn sandbox_svg(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let svg = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("image/svg+xml"));
    if svg {
        headers
            .entry(header::CONTENT_SECURITY_POLICY)
            .or_insert(SANDBOX);
    }
    response
}

/// GET /uploads/{*path}
pub async fn show(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    request: Request,
) -> Result<Response, AppError> {
    let path = request.uri().path().to_string();
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let is_static = STATIC_EXTENSIONS.contains(&extension.as_str())
        || path.contains("/stylesheet-cache/")
        || path.contains("/optimized/")
        || path.contains("/_optimized/");
    let mut response = if extension == "svg" || is_static {
        let mut response = ServeDir::new(&state.config.public_dir)
            .append_index_html_on_directories(false)
            .oneshot(request)
            .await
            .unwrap_or_else(|e| match e {})
            .into_response();
        if extension == "svg" {
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment"),
            );
        }
        response
    } else {
        download(&state, &guardian, &path, request).await?
    };
    response
        .headers_mut()
        .insert(header::CONTENT_SECURITY_POLICY, SANDBOX);
    Ok(response)
}

/// `UploadsController#show`. Another site's files (`:site`) are not found
/// here: that site's own address serves them.
async fn download(
    state: &AppState,
    guardian: &Guardian,
    path: &str,
    request: Request,
) -> Result<Response, AppError> {
    // "do not serve uploads requested via XHR to prevent XSS"
    if is_xhr(request.headers()) {
        return Ok(super::search::invalid_parameters(state, "XHR not allowed"));
    }
    let not_found = || Ok(StatusCode::NOT_FOUND.into_response());
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if settings
        .get("prevent_anons_from_downloading_files")?
        .truthy()
        && !guardian.is_authenticated()
    {
        return not_found();
    }
    let store = FileStore::for_site(&state.config, &settings)?;
    let Some(Requested { site, sha1, id }) = requested(path) else {
        return not_found();
    };
    if site != store.db() {
        return not_found();
    }
    let upload: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT url, original_filename, secure FROM uploads \
         WHERE sha1 = $1 OR (id = $2 AND url = $3) ORDER BY (sha1 = $1) DESC NULLS LAST, id LIMIT 1",
    )
    .bind(sha1)
    .bind(id)
    .bind(path)
    .fetch_optional(&mut *conn)
    .await?;
    drop(conn);
    let Some((url, filename, secure)) = upload else {
        return not_found();
    };
    if secure && settings.get("secure_uploads")?.truthy() {
        return Err(Unsupported("secure uploads").into());
    }
    let Some(file) = store
        .path_for(&url)
        .filter(|_| url.starts_with("/uploads/") && !url.split('/').any(|part| part == ".."))
    else {
        return not_found();
    };
    let force = request.uri().query().is_some_and(|q| {
        form_urlencoded::parse(q.as_bytes())
            .filter(|(k, _)| k == "dl")
            .last()
            .is_some_and(|(_, v)| v == "1")
    });
    let disposition = if force || !file_store::is_inline_safe(&filename) {
        "attachment"
    } else {
        "inline"
    };
    let mut response = ServeFile::new(file)
        .oneshot(request)
        .await
        .unwrap_or_else(|e| match e {})
        .into_response();
    if response.status().is_success() {
        let headers = response.headers_mut();
        if let Some(kind) = file_store::mime_type(&filename) {
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
        }
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(&file_store::content_disposition(disposition, &filename))?,
        );
    }
    Ok(response)
}

#[derive(Debug, PartialEq)]
struct Requested<'a> {
    site: &'a str,
    sha1: Option<&'a str>,
    id: Option<i32>,
}

/// The routes of uploads#show: `:site/:sha(.:extension)`,
/// `:site/original/:tree:sha(.:extension)` and the old `:site/:id/:sha`.
fn requested(path: &str) -> Option<Requested<'_>> {
    let hex = |s: &str, len| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit());
    let mut parts = path.strip_prefix("/uploads/")?.split('/');
    let site = parts.next()?;
    let rest: Vec<&str> = parts.collect();
    let (name, tree) = rest.split_last()?;
    let stem = name.split('.').next().unwrap_or_default();
    let tree_ok = match tree {
        [] => true,
        ["original", tree @ ..] => {
            !tree.is_empty()
                && tree
                    .iter()
                    .all(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric()))
        }
        _ => false,
    };
    if tree_ok && hex(stem, 40) {
        return Some(Requested {
            site,
            sha1: Some(stem),
            id: None,
        });
    }
    match tree {
        [id] if hex(stem, 16) => Some(Requested {
            site,
            sha1: None,
            id: Some(id.parse().ok()?),
        }),
        _ => None,
    }
}

fn is_xhr(headers: &HeaderMap) -> bool {
    headers
        .get("x-requested-with")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("XMLHttpRequest"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_routes_of_uploads_show() {
        let sha = "a1".repeat(20);
        for path in [
            format!("/uploads/default/{sha}.pdf"),
            format!("/uploads/default/{sha}"),
            format!("/uploads/default/original/1X/{sha}.tar.gz"),
            format!("/uploads/default/original/2X/a/{sha}.pdf"),
        ] {
            let found = requested(&path).unwrap();
            assert_eq!((found.site, found.sha1), ("default", Some(&sha[..])));
        }
        let old = requested("/uploads/default/12/a1a1a1a1a1a1a1a1.pdf").unwrap();
        assert_eq!((old.sha1, old.id), (None, Some(12)));
        for path in [
            "/uploads/default/original/1X/nope.pdf".to_string(),
            format!("/uploads/default/original/{sha}.pdf"),
            format!("/uploads/tombstone/default/original/1X/{sha}.pdf"),
            format!("/uploads/default/original/../{sha}.pdf"),
        ] {
            assert_eq!(requested(&path), None, "{path}");
        }
    }
}
