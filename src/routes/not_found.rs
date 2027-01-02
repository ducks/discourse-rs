//! `rescue_discourse_actions(:not_found)` for a browser: where a handler
//! answers the JSON not_found 404 to a request that does not show JSON
//! errors (not `.json`, not XHR, no JSON Accept), Rails renders the
//! not-found page instead, in its no_ember layout (templates/no_ember.html);
//! for NotLoggedIn, rescued with include_ember, in the application one.
//!
//! The page searches for the topic route's slug or id; elsewhere for
//! nothing (Rails takes `params[:slug] || params[:id]` of any route).
//! Permalinks, which Rails checks first, are not ported.

use askama::Template;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::html::{Chrome, Crawler};
use crate::session::current::Incoming;
use crate::site_settings::SiteSettings;
use crate::url::Urls;
use crate::{AppError, AppState};

/// Rails' no_ember layout: NotFound never asks for the Ember one.
#[derive(Template)]
#[template(path = "not_found.html")]
struct NotFoundPage {
    site_title: String,
    lang: String,
    base_path: String,
    crawler: Crawler,
    viewer: Option<crate::html::Viewer>,
    bus_position: String,
    chrome: Chrome,
    page_title: String,
    html: String,
}

/// NotLoggedIn, rescued with include_ember: the application layout.
#[derive(Template)]
#[template(path = "not_found_ember.html")]
struct EmberNotFoundPage {
    site_title: String,
    lang: String,
    base_path: String,
    crawler: Crawler,
    viewer: Option<crate::html::Viewer>,
    bus_position: String,
    chrome: Chrome,
    page_title: String,
    html: String,
}

/// A topics#show error with detailed_404 on (a 410 for a deleted topic, the
/// 403 itself), which a page request gets as the not-found page with that
/// status: the 403 in the application layout (include_ember).
#[derive(Clone, Copy)]
pub(crate) struct ErrorPage {
    pub status: StatusCode,
    pub forbidden: bool,
    pub custom_message: Option<&'static str>,
}

/// The `params[:slug] || params[:id]` the not-found page searches for, set
/// by a route other than topics#show (whose slug comes from the path).
#[derive(Clone)]
pub(crate) struct NotFoundSlug(pub String);

/// `show_json_errors?`: format json (the `.json` path, a route whose
/// format defaults to json, or as the Accept header decides it) or XHR.
fn shows_json_errors(path: &str, query: Option<&str>, headers: &HeaderMap) -> bool {
    path.ends_with(".json")
        || path.ends_with("/svg-sprite/picker-search")
        || headers
            .get("x-requested-with")
            .is_some_and(|v| v == "XMLHttpRequest")
        || super::wants_json(query, headers)
}

pub async fn html_errors(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, AppError> {
    let wants_page = request.method() == Method::GET
        && !shows_json_errors(
            request.uri().path(),
            request.uri().query(),
            request.headers(),
        );
    if !wants_page {
        return Ok(next.run(request).await);
    }
    let headers = request.headers().clone();
    let uri = request.uri().clone();
    let guardian = request
        .extensions()
        .get::<Incoming>()
        .map(|i| i.guardian.clone())
        .unwrap_or_else(crate::guardian::Guardian::anonymous);
    let response = next.run(request).await;
    let json_not_found = response.status() == StatusCode::NOT_FOUND && is_json(&response);
    // NotLoggedIn on a page request is rescued as not found.
    let not_logged_in = response
        .extensions()
        .get::<super::login_required::NotLoggedIn>()
        .is_some();
    let error_page = response.extensions().get::<ErrorPage>().copied();
    let not_in_group = response
        .extensions()
        .get::<crate::not_found_page::NotInGroup>()
        .cloned();
    let base_path = state.config.globals.relative_url_root().to_string();
    let path = uri
        .path()
        .strip_prefix(base_path.as_str())
        .unwrap_or(uri.path());
    if is_json(&response)
        && response.status() == StatusCode::FORBIDDEN
        && under_admin(path)
        && error_page.is_none()
    {
        return crate::heap::on_heap(|| admin_check_xhr(&state, &guardian, &headers, &uri)).await;
    }
    if !json_not_found && !not_logged_in && error_page.is_none() {
        return Ok(response);
    }
    let slug = match response.extensions().get::<NotFoundSlug>() {
        Some(NotFoundSlug(slug)) => slug.clone(),
        None => crate::not_found_page::topic_show_slug(path).unwrap_or_default(),
    };

    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let page = crate::not_found_page::NotFound {
        forbidden: error_page.is_some_and(|e| e.forbidden),
        custom_message: error_page.and_then(|e| e.custom_message),
        slug: &slug,
        guardian: &guardian,
        group: not_in_group.as_ref(),
    };
    let html = crate::heap::on_heap(|| {
        crate::not_found_page::build(&mut conn, &settings, &state.i18n, &urls, &page)
    })
    .await?;

    let vs = super::session::viewer_state(&state, &headers, &settings, &guardian)?;
    let mut site = crate::html::Site::from_settings(&settings, &base_path)?;
    site.viewer = vs.viewer.clone();
    crate::heap::on_heap(|| {
        site.load_chrome(
            &mut conn,
            &state,
            &settings,
            &guardian,
            crate::sidebar::Active::None,
        )
    })
    .await?;
    // error_page_title(status) (71e3de90b67).
    let page_title = if error_page.is_some_and(|e| e.forbidden) {
        state
            .i18n
            .t("js.errors.reasons.forbidden")
            .unwrap_or("Access denied")
    } else {
        state
            .i18n
            .t("page_not_found.page_title")
            .unwrap_or("Page Not Found")
    }
    .to_string();
    let mut crawler = Crawler::for_request(&urls, &uri, None)?;
    crawler.description = String::new();
    macro_rules! page {
        ($t:ident) => {
            $t {
                site_title: site.site_title,
                lang: site.lang,
                base_path: site.base_path,
                crawler,
                viewer: site.viewer,
                bus_position: String::new(),
                chrome: site.chrome,
                page_title: page_title.clone(),
                html,
            }
            .render()
            .map_err(crate::html::HtmlError::from)?
        };
    }
    let ember = not_logged_in || error_page.is_some_and(|e| e.forbidden);
    let body = if ember {
        page!(EmberNotFoundPage)
    } else {
        page!(NotFoundPage)
    };
    let status = error_page.map_or(StatusCode::NOT_FOUND, |e| e.status);
    let response = (status, axum::response::Html(body)).into_response();
    Ok(crate::html::with_viewer_headers(response, &vs))
}

fn is_json(response: &Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"application/json"))
}

fn under_admin(path: &str) -> bool {
    path == "/admin" || path.starts_with("/admin/")
}

/// An admin page load refused with InvalidAccess (Admin::AdminController's
/// ensure_admin for a moderator, behind StaffConstraint). check_xhr runs
/// before any controller's own before_action, so Rails answers the page
/// request with the app (RenderEmpty, a 200) and only the JSON the client
/// then asks for with the 403. The client's model hook fails on it and the
/// application route's error action shows the exception page, forbidden,
/// outside the admin route. AdminConstraint routes never get here: their
/// handlers answer the routing 404. Actions that skip check_xhr (users#new_bot) mark
/// their refusal with an ErrorPage instead.
async fn admin_check_xhr(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let bus_position = crate::bus::page_position(&state.bus).await?;
    let base_path = state.config.globals.relative_url_root();
    let categories = std::collections::HashMap::new();
    let cx = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&settings)?,
    };
    // The exception page links the URL the failed request asked for, which
    // is each route's own model request; the page's URL stands in for it.
    let request_url = uri
        .path_and_query()
        .map_or_else(|| uri.path().to_string(), |p| p.as_str().to_string());
    let main = crate::messages_view::exception(&cx, 403, &request_url);
    super::user_preferences::app_page(
        state,
        &mut conn,
        &settings,
        guardian,
        headers,
        bus_position,
        String::new(),
        main,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_paths() {
        assert!(under_admin("/admin"));
        assert!(under_admin("/admin/config/site-admin"));
        assert!(!under_admin("/administrator"));
        assert!(!under_admin("/t/admin/1"));
    }

    #[test]
    fn json_errors_for_json_and_xhr() {
        let mut headers = HeaderMap::new();
        assert!(!shows_json_errors("/t/nope", None, &headers));
        assert!(shows_json_errors("/t/nope.json", None, &headers));
        assert!(shows_json_errors("/t/nope", Some("format=json"), &headers));
        // A browser-like Accept naming JSON is still a page request.
        headers.insert(header::ACCEPT, "application/json, */*".parse().unwrap());
        assert!(!shows_json_errors("/t/nope", None, &headers));
        headers.insert(header::ACCEPT, "application/json".parse().unwrap());
        assert!(shows_json_errors("/t/nope", None, &headers));
        headers.insert("x-requested-with", "XMLHttpRequest".parse().unwrap());
        assert!(shows_json_errors("/t/nope", None, &headers));
    }
}
