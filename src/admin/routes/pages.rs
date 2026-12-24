//! The admin pages as HTML: the admin shell (crate::admin::view) around
//! each page's content, rendered from the documents the admin JSON routes
//! serve. GET /admin is the dashboard (crate::admin::dashboard_view).

use askama::Template;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::admin::view::{AdminCx, AdminViewer};
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

/// An admin page: the layout with the admin shell's content.
#[derive(Template)]
#[template(path = "admin.html")]
pub struct AdminHtml {
    pub site_title: String,
    pub lang: String,
    pub base_path: String,
    pub crawler: crate::html::Crawler,
    pub viewer: Option<crate::html::Viewer>,
    pub bus_position: String,
    pub chrome: crate::html::Chrome,
    /// The route's title tokens before the site's title
    /// (`Dashboard - Admin`).
    pub page_title: String,
    pub main: String,
    /// The page's own script (assets name), empty for none.
    pub script: &'static str,
    /// The admin search's strings and modal (admins only), empty for none.
    pub search: String,
}

/// What every admin page loads: the settings, the shell's chrome with the
/// admin panel in place of the forum's sidebar, and the viewer as the
/// shell reads them.
pub struct Shell {
    pub settings: SiteSettings,
    pub site: crate::html::Site,
    pub viewer_state: crate::html::ViewerState,
    pub admin: AdminViewer,
}

impl Shell {
    pub async fn load(
        conn: &mut sqlx::PgConnection,
        state: &AppState,
        guardian: &crate::guardian::Guardian,
        headers: &HeaderMap,
        active: &str,
    ) -> Result<Shell, AppError> {
        let bus_position = crate::bus::page_position(&state.bus).await?;
        let settings =
            SiteSettings::load(&mut *conn, &state.site_setting_defs, &state.config.globals).await?;
        let base_path = state.config.globals.relative_url_root();
        let viewer_state =
            crate::routes::session::viewer_state(state, headers, &settings, guardian)?;
        let mut site = crate::html::Site::from_settings(&settings, base_path)?;
        site.viewer = viewer_state.viewer.clone();
        site.load_chrome(
            &mut *conn,
            state,
            &settings,
            guardian,
            crate::sidebar::Active::None,
        )
        .await?;
        site.bus_position = bus_position;
        let admin = match guardian.user() {
            Some(user) => AdminViewer::from_current_user(
                &crate::current_user::serialize(&mut *conn, state, &settings, user, false).await?,
            ),
            None => AdminViewer::default(),
        };
        let cx = AdminCx {
            i18n: &state.i18n,
            settings: &settings,
            base_path,
            viewer: &admin,
        };
        // The admin route forces the admin panel (maybeForceAdminSidebar),
        // whatever navigation_menu says; the mobile view's header menu
        // shows it too, as does the narrow desktop view's toggle, whose
        // sidebar is enabled but not shown.
        // The interface color selector goes in the panel's footer.
        let selector = site.chrome.color_head.footer_button.clone();
        let (sidebar, hamburger) =
            if crate::mobile::mobile_view() || crate::mobile::narrow_desktop_view() {
                (
                    String::new(),
                    crate::admin::view::hamburger(&cx, active, &selector)?,
                )
            } else {
                (
                    crate::admin::view::sidebar(&cx, active, &selector)?,
                    String::new(),
                )
            };
        site.chrome.use_admin_panel(sidebar, hamburger);
        Ok(Shell {
            settings,
            site,
            viewer_state,
            admin,
        })
    }

    pub fn cx<'a>(&'a self, state: &'a AppState) -> AdminCx<'a> {
        AdminCx {
            i18n: &state.i18n,
            settings: &self.settings,
            base_path: &self.site.base_path,
            viewer: &self.admin,
        }
    }

    /// The page with `main` as the admin route's content.
    pub fn render(
        self,
        state: &AppState,
        uri: &Uri,
        title: &str,
        main: String,
        script: &'static str,
        status: StatusCode,
    ) -> Result<Response, AppError> {
        let urls = crate::url::Urls {
            config: &state.config,
            settings: &self.settings,
        };
        let mut crawler = crate::html::Crawler::for_request(&urls, uri, None)?;
        crawler.description = String::new();
        let search = if self.admin.admin {
            crate::admin::search_view::head(&self.cx(state))
        } else {
            String::new()
        };
        let page = AdminHtml {
            site_title: self.site.site_title,
            lang: self.site.lang,
            base_path: self.site.base_path,
            crawler,
            viewer: self.site.viewer,
            bus_position: self.site.bus_position,
            chrome: self.site.chrome,
            // A route without a title token leaves Admin's alone.
            page_title: if title.is_empty() {
                crate::admin::view::t(&state.i18n, "admin_title")
            } else {
                format!(
                    "{title} - {}",
                    crate::admin::view::t(&state.i18n, "admin_title")
                )
            },
            main,
            script,
            search,
        };
        let body = page.render().map_err(crate::html::HtmlError::from)?;
        let mut response =
            crate::html::crawler_response(body, &page.crawler, &self.settings, &self.viewer_state)?;
        *response.status_mut() = status;
        Ok(response)
    }
}

/// The admin routes' StaffConstraint: anyone else gets not found.
fn refuse_non_staff(state: &AppState, guardian: &crate::guardian::Guardian) -> Option<Response> {
    (!guardian.is_staff()).then(|| crate::routes::topics::not_found_response(state))
}

#[derive(Deserialize, Default)]
pub struct DashboardParams {
    range: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
}

/// GET /admin (admin#index as HTML): the dashboard, from the document
/// /admin/dashboard.json serves for the controller's range. AdminController
/// is admin only, but check_xhr answers a moderator's page request with
/// the app (a 200) before ensure_admin runs, and the client routes to the
/// dashboard all the same.
pub async fn dashboard(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    Query(params): Query<DashboardParams>,
) -> Result<Response, AppError> {
    let page = !crate::routes::wants_json(uri.query(), &headers)
        && !headers
            .get("x-requested-with")
            .is_some_and(|v| v == "XMLHttpRequest");
    // Since Discourse 04ee4fa3b1b a page request is routed to
    // dashboard#show by its own constraint, which replaces the namespace's
    // StaffConstraint: StaffController's ensure_staff refuses it (403).
    if page && !guardian.is_staff() {
        let mut r = crate::routes::search::invalid_access(&state);
        r.extensions_mut()
            .insert(crate::routes::not_found::ErrorPage {
                status: StatusCode::FORBIDDEN,
                forbidden: true,
                custom_message: None,
            });
        return Ok(r);
    }
    if let Some(r) = refuse_non_staff(&state, &guardian) {
        return Ok(r);
    }
    if !page {
        if !guardian.is_admin() {
            return Ok(crate::routes::search::invalid_access(&state));
        }
        // `render body: nil`
        return Ok(StatusCode::OK.into_response());
    }
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(&mut conn, &state, &guardian, &headers, "admin_home").await?;
    let today = crate::clock::now().date_naive();
    let range = crate::admin::dashboard_view::Range::from_params(
        params.range.as_deref(),
        params.start_date.as_deref(),
        params.end_date.as_deref(),
        today,
    );
    let doc = super::dashboard_sections::document(
        &mut conn,
        &state,
        &guardian,
        &shell.settings,
        &range.start.format("%Y-%m-%d").to_string(),
        &range.end.format("%Y-%m-%d").to_string(),
    )
    .await?;
    let categories = crate::topic_list_view::categories(&mut conn).await?;
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&shell.settings)?,
    };
    let cx = shell.cx(&state);
    let content = crate::admin::dashboard_view::Dashboard {
        admin: &cx,
        list: &list,
        range: &range,
        doc: &doc,
        use_legacy_pageviews: shell.settings.get("use_legacy_pageviews")?.truthy(),
    }
    .render()?;
    // The date range picker it shares with the MCP activity.
    let content = format!(
        "{content}<script src=\"{}\"></script>",
        crate::assets::url(cx.base_path, "date-range-picker.js")
    );
    let main = crate::admin::view::contents("dashboard general dashboard-next", &content);
    let title = crate::admin::view::t(&state.i18n, "admin.config.dashboard.title");
    shell.render(
        &state,
        &uri,
        &title,
        main,
        "admin-dashboard.js",
        StatusCode::OK,
    )
}

/// GET /admin/users/:id/:username: the user's admin page (adminUser
/// index), from Admin::UsersController#show's document, under the users
/// pages' header.
pub async fn user_show(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path((id, username)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    // users/bots/new, routed before users/:id/:username.
    if id == "bots" && matches!(username.as_str(), "new" | "new.json") {
        return super::bots::new_bot(&state, &guardian, &headers, &uri).await;
    }
    if wants_json(&uri, &headers) {
        return user_json(state, guardian, id, &username, &uri).await;
    }
    let (mut conn, shell, user, id) = match admin_user(&state, &guardian, &headers, &id).await? {
        Ok(loaded) => loaded,
        Err(r) => return Ok(r),
    };
    let user_fields: Vec<(i64, String)> = sqlx::query_as::<_, (i32, String)>(
        "SELECT id, name FROM user_fields ORDER BY position, id",
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|(id, name)| (i64::from(id), name))
    .collect();
    let categories = crate::topic_list_view::categories(&mut conn).await?;
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&shell.settings)?,
    };
    let cx = shell.cx(&state);
    let header_viewer = crate::admin::users_view::HeaderViewer {
        admin: shell.admin.admin,
        can_invite_to_forum: shell.admin.can_invite_to_forum,
    };
    let page = crate::admin::user_view::UserPage {
        user_fields: &user_fields,
        now: crate::clock::now(),
    };
    // PenalizeUser's strings and the AdminUser it penalizes.
    let timezone = crate::penalize_view::viewer_timezone(&mut conn, shell.admin.id).await?;
    let penalize = crate::penalize_view::config(
        &state.i18n,
        &shell.settings,
        &crate::penalize_view::Assets {
            base_path: &shell.site.base_path,
        },
        timezone.as_deref(),
        Some(&user),
    );
    let content = format!(
        "<div class=\"admin-users admin-config-page\">{}<div class=\"admin-container admin-config-page__main-area\"></div></div><div class=\"admin-container admin-config-page__main-area\">{}</div>{penalize}",
        crate::admin::users_view::users_header(&cx, &header_viewer, ""),
        crate::admin::user_view::render(&cx, &list, &page, &user)
    );
    let main = crate::admin::view::contents("admin-users admin-user", &content);
    let title = format!(
        "{} - {}",
        user["username"].as_str().unwrap_or_default(),
        crate::admin::view::t(&state.i18n, "admin.config.users.title")
    );
    let main = main.replacen(
        "<div class=\"admin-contents admin-users admin-user\">",
        &format!(
            "<div class=\"admin-contents admin-users admin-user\" data-user-id=\"{id}\" data-username=\"{}\">",
            crate::topic_list_view::escape(user["username"].as_str().unwrap_or_default())
        ),
        1,
    );
    shell.render(&state, &uri, &title, main, "admin-user.js", StatusCode::OK)
}

/// GET /admin/users/:id/:username as JSON, by the route Rails matches
/// first. The member routes badges, leader_requirements and
/// tl3_requirements are empty actions without a template, so 204.
/// users/bots/username_suggestion is bot_username_suggestion behind
/// AdminConstraint; for anyone else it falls to users/:id/:username,
/// users#show, whose id finds nobody. The rest are users#show.
async fn user_json(
    state: AppState,
    guardian: crate::guardian::Guardian,
    id: String,
    username: &str,
    uri: &Uri,
) -> Result<Response, AppError> {
    if let Some(r) = refuse_non_staff(&state, &guardian) {
        return Ok(r);
    }
    let action = username.strip_suffix(".json").unwrap_or(username);
    if matches!(
        action,
        "badges" | "leader_requirements" | "tl3_requirements"
    ) {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if id == "bots" && action == "username_suggestion" && guardian.is_admin() {
        // params.require(:name)
        let query = crate::params::parse_query(uri.query().unwrap_or(""));
        let Some(name) = crate::params::string(&query, "name").filter(|n| !n.is_empty()) else {
            return Ok(crate::routes::accounts::param_missing("name"));
        };
        let mut conn = state.pool.acquire().await?;
        let settings =
            SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
        let username = crate::user_name_suggester::suggest(
            &mut conn,
            &settings,
            &state.i18n,
            &[Some(name.as_str())],
            None,
            true,
            false,
        )
        .await?;
        return Ok(axum::Json(serde_json::json!({ "username": username })).into_response());
    }
    super::users::show(
        State(state),
        AuthGuardian(guardian),
        axum::extract::Path(id),
    )
    .await
}

/// GET /admin/users/settings: the users pages' settings tab, an
/// AdminAreaSettings for the users area.
pub async fn users_settings(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    // Admin::SiteSettingsController#index: StaffConstraint, then
    // ensure_admin.
    if let Some(refused) = super::config_branding::admin_only(&state, &guardian) {
        return Ok(refused);
    }
    let filters = settings_filters(&uri);
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(&mut conn, &state, &guardian, &headers, "admin_users").await?;
    // /admin/config/site_settings.json for `filter_area: "users"`.
    let area = super::site_settings::config_filters(
        &state,
        serde_json::json!({ "filter_area": "users" })
            .as_object()
            .ok_or_else(|| std::io::Error::other("params"))?,
    )
    .ok_or_else(|| std::io::Error::other("the users settings' filters"))?;
    let (site_settings, default_theme) =
        super::site_settings::document(&mut conn, &state, &shell.settings, &area).await?;
    let (groups, site_categories) = site_lists(&mut conn, &state, &shell).await?;
    let cx = shell.cx(&state);
    let header_viewer = crate::admin::users_view::HeaderViewer {
        admin: shell.admin.admin,
        can_invite_to_forum: shell.admin.can_invite_to_forum,
    };
    let page = crate::admin::site_settings_view::Page {
        settings: &site_settings,
        default_theme: &default_theme,
        groups: &groups,
        categories: &site_categories,
        filters: &filters,
        category: "all_results",
    };
    let content = format!(
        "<div class=\"admin-users admin-config-page\">{}<div class=\"admin-container admin-config-page__main-area\"></div></div><div class=\"admin-container admin-config-page__main-area\">{}</div>",
        crate::admin::users_view::users_header(&cx, &header_viewer, "settings"),
        crate::admin::site_settings_view::area_settings(&cx, &page)
    );
    let main = crate::admin::view::contents("admin-users settings", &content);
    let title = crate::admin::view::t(&state.i18n, "settings");
    shell.render(
        &state,
        &uri,
        &title,
        main,
        "site-settings.js",
        StatusCode::OK,
    )
}

/// The adminUser route's model: staff only, then Admin::UsersController#show's
/// document for the id.
async fn admin_user(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    headers: &HeaderMap,
    id: &str,
) -> Result<
    Result<
        (
            sqlx::pool::PoolConnection<sqlx::Postgres>,
            Shell,
            serde_json::Value,
            i32,
        ),
        Response,
    >,
    AppError,
> {
    if let Some(r) = refuse_non_staff(state, guardian) {
        return Ok(Err(r));
    }
    // check_xhr boots the app for anyone on staff. AdminUser.find's 404
    // (User.find_by(id:), which a non-numeric id misses) sends Ember to its
    // exception-unknown route, the not-found page.
    let not_found = || crate::routes::ember_not_found_page(state, guardian, headers);
    let Ok(id) = id.parse::<i32>() else {
        return not_found().await.map(Err);
    };
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(&mut conn, state, guardian, headers, "admin_users").await?;
    let urls = crate::url::Urls {
        config: &state.config,
        settings: &shell.settings,
    };
    let show_cx = crate::admin::user_show::Context {
        settings: &shell.settings,
        defs: &state.site_setting_defs,
        i18n: &state.i18n,
        urls: &urls,
        globals: &state.config.globals,
        development: state.config.rails_env == crate::config::RailsEnv::Development,
    };
    let Some(user) = crate::admin::user_show::show(
        &mut conn,
        &show_cx,
        guardian,
        id,
        crate::admin::user_show::ShowOptions {
            show: true,
            detailed: true,
        },
    )
    .await?
    else {
        drop(conn);
        return not_found().await.map(Err);
    };
    Ok(Ok((conn, shell, user, id)))
}

/// GET /admin/users/:id/:username/tl3_requirements: the adminUser model's
/// TL3 requirements (crate::admin::tl3_view).
pub async fn user_tl3_requirements(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path((id, _username)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if wants_json(&uri, &headers) {
        // users/:id/:username/... => users#show
        return super::users::show(
            State(state),
            AuthGuardian(guardian),
            axum::extract::Path(id),
        )
        .await;
    }
    let (_conn, shell, user, _) = match admin_user(&state, &guardian, &headers, &id).await? {
        Ok(loaded) => loaded,
        Err(r) => return Ok(r),
    };
    let cx = shell.cx(&state);
    let header_viewer = crate::admin::users_view::HeaderViewer {
        admin: shell.admin.admin,
        can_invite_to_forum: shell.admin.can_invite_to_forum,
    };
    let content = format!(
        "<div class=\"admin-users admin-config-page\">{}<div class=\"admin-container admin-config-page__main-area\"></div></div><div class=\"admin-container admin-config-page__main-area\"><section>{}</section></div>",
        crate::admin::users_view::users_header(&cx, &header_viewer, ""),
        crate::admin::tl3_view::render(&cx, &user)
    );
    let main = crate::admin::view::contents("admin-users admin-user", &content);
    let title = format!(
        "{} - {}",
        user["username"].as_str().unwrap_or_default(),
        crate::admin::view::t(&state.i18n, "admin.config.users.title")
    );
    shell.render(&state, &uri, &title, main, "admin.js", StatusCode::OK)
}

/// GET /admin/users/:id/:username/badges: the adminUser model's badges
/// tab (crate::admin::user_badges_view) over every badge and the user's
/// grants, as its route loads them.
pub async fn user_badges(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path((id, _username)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if wants_json(&uri, &headers) {
        // users/:id/:username/... => users#show
        return super::users::show(
            State(state),
            AuthGuardian(guardian),
            axum::extract::Path(id),
        )
        .await;
    }
    let (mut conn, shell, user, id) = match admin_user(&state, &guardian, &headers, &id).await? {
        Ok(loaded) => loaded,
        Err(r) => return Ok(r),
    };
    // Badge.findAll: an xhr, so every badge, listable or not.
    let badges = crate::routes::badges::index_doc(
        &state,
        &mut conn,
        &shell.settings,
        &guardian,
        None,
        false,
    )
    .await?;
    let user_badges = crate::routes::badges::username_doc(
        &state,
        &mut conn,
        &shell.settings,
        &guardian,
        id,
        false,
    )
    .await?;
    let categories = crate::topic_list_view::categories(&mut conn).await?;
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&shell.settings)?,
    };
    let cx = shell.cx(&state);
    let header_viewer = crate::admin::users_view::HeaderViewer {
        admin: shell.admin.admin,
        can_invite_to_forum: shell.admin.can_invite_to_forum,
    };
    let docs = crate::admin::user_badges_view::Docs {
        badges: &badges,
        user_badges: &user_badges,
    };
    let content = format!(
        "<div class=\"admin-users admin-config-page\">{}<div class=\"admin-container admin-config-page__main-area\"></div></div><div class=\"admin-container admin-config-page__main-area\"><section>{}</section></div>",
        crate::admin::users_view::users_header(&cx, &header_viewer, ""),
        crate::admin::user_badges_view::render(&cx, &list, &user, &docs)
    );
    let main = crate::admin::view::contents("admin-users admin-user", &content);
    let title = format!(
        "{} - {}",
        user["username"].as_str().unwrap_or_default(),
        crate::admin::view::t(&state.i18n, "admin.config.users.title")
    );
    shell.render(
        &state,
        &uri,
        &title,
        main,
        "admin-user-badges.js",
        StatusCode::OK,
    )
}

/// GET /admin/site_settings: the index's JSON, else the first category's
/// page (adminSiteSettings index replaces itself with `required`).
pub async fn site_settings_root(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    if wants_json(&uri, &headers) || !guardian.is_admin() {
        return super::site_settings::index(
            State(state),
            AuthGuardian(guardian),
            headers,
            uri,
            body,
        )
        .await;
    }
    let base = state.config.globals.relative_url_root();
    let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    Ok(axum::response::Redirect::to(&format!(
        "{base}/admin/site_settings/category/required{query}"
    ))
    .into_response())
}

/// GET /admin/site_settings/category/:category: the site settings page for
/// the category, filtered by the route's query params; a category with no
/// matching setting goes to All.
pub async fn site_settings_category(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path(category): axum::extract::Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    // The site settings are under AdminConstraint.
    if !guardian.is_admin() {
        return Ok(crate::routes::topics::not_found_response(&state));
    }
    let filters = settings_filters(&uri);
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(
        &mut conn,
        &state,
        &guardian,
        &headers,
        "admin_all_site_settings",
    )
    .await?;
    let (site_settings, default_theme) =
        super::site_settings::document(&mut conn, &state, &shell.settings, &Default::default())
            .await?;
    let categories = crate::admin::site_settings_view::filter(&site_settings, &filters);
    let found = categories
        .iter()
        .any(|c| c.key == category && !c.settings.is_empty());
    if !found && category != "all_results" {
        let base = state.config.globals.relative_url_root();
        let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
        return Ok(axum::response::Redirect::to(&format!(
            "{base}/admin/site_settings/category/all_results{query}"
        ))
        .into_response());
    }
    let (groups, site_categories) = site_lists(&mut conn, &state, &shell).await?;
    let cx = shell.cx(&state);
    let page = crate::admin::site_settings_view::Page {
        settings: &site_settings,
        default_theme: &default_theme,
        groups: &groups,
        categories: &site_categories,
        filters: &filters,
        category: &category,
    };
    let content = crate::admin::site_settings_view::render(&cx, &page, &categories);
    let main =
        crate::admin::view::contents("admin-site-settings admin-site-settings-category", &content);
    let title = crate::admin::view::t(&state.i18n, "admin.config.site_settings.title");
    shell.render(
        &state,
        &uri,
        &title,
        main,
        "site-settings.js",
        StatusCode::OK,
    )
}

/// The site settings filters in the route's query params.
pub(crate) fn settings_filters(uri: &Uri) -> crate::admin::site_settings_view::Filters {
    let mut filters = crate::admin::site_settings_view::Filters::default();
    for (k, v) in form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        match k.as_ref() {
            "filter" => filters.filter = v.into_owned(),
            "onlyOverridden" => filters.only_overridden = v == "true",
            "dependsOn" if !v.is_empty() => filters.depends_on = Some(v.into_owned()),
            _ => {}
        }
    }
    filters
}

/// Site#groups (id, name) and Site#categories (id, name, badge) for the
/// group and category settings' choosers.
pub(crate) async fn site_lists(
    conn: &mut sqlx::PgConnection,
    state: &AppState,
    shell: &Shell,
) -> Result<
    (
        Vec<(i64, String)>,
        Vec<crate::admin::site_settings_view::SettingCategory>,
    ),
    AppError,
> {
    let groups = sqlx::query_as::<_, (i32, String)>("SELECT id, name FROM groups ORDER BY name")
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|(id, name)| (i64::from(id), name))
        .collect();
    let categories = crate::topic_list_view::categories(&mut *conn).await?;
    // CategoryChooser's allowUncategorized: Uncategorized keeps its badge.
    let mut settings = crate::topic_list_view::ListSettings::load(&shell.settings)?;
    settings.suppress_uncategorized_badge = false;
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings,
    };
    let mut site_categories: Vec<_> = categories
        .values()
        .map(|c| crate::admin::site_settings_view::SettingCategory {
            id: c.id,
            name: c.name.clone(),
            badge: crate::topic_list_view::category_badge_html(
                &list,
                c,
                false,
                c.parent_id.is_some(),
            ),
        })
        .collect();
    site_categories.sort_by_key(|c| c.id);
    Ok((groups, site_categories))
}

/// GET /admin/groups: the groups list under the admin groups header, as
/// /groups lists them; its JSON is the empty index's 204.
pub async fn groups_index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if let Some(r) = refuse_non_staff(&state, &guardian) {
        return Ok(r);
    }
    if wants_json(&uri, &headers) {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let p = crate::params::parse(uri.query(), &headers, &[]);
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(&mut conn, &state, &guardian, &headers, "admin_groups").await?;
    // The route's model: store.findAll("group", params), groups#index.
    let doc = match crate::routes::groups::index_doc(
        &state,
        &mut conn,
        &shell.settings,
        &guardian,
        &p,
        crate::mobile::mobile_view(),
    )
    .await?
    {
        Ok(doc) => doc,
        Err(refused) => return Ok(refused),
    };
    let categories = std::collections::HashMap::new();
    let list_cx = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&shell.settings)?,
    };
    let filter = crate::params::string(&p, "filter").unwrap_or_default();
    let kind = crate::params::string(&p, "type");
    let can_create_group = guardian.is_admin()
        || (shell.settings.get("moderators_manage_groups")?.truthy() && guardian.is_moderator());
    let list = crate::groups_view::render_index(
        &list_cx,
        &crate::groups_view::Index {
            doc: &doc,
            filter: &filter,
            kind: kind.as_deref(),
            can_create_group,
            current_user: guardian.user().is_some(),
        },
    );
    let cx = shell.cx(&state);
    let content =
        crate::admin::groups_view::render(&cx, crate::admin::groups_view::Tab::Index, &list);
    let main = crate::admin::view::contents("admin-groups", &content);
    let title = crate::admin::view::t(&state.i18n, "admin.config.groups.title");
    shell.render(&state, &uri, &title, main, "groups.js", StatusCode::OK)
}

/// GET /admin/groups/settings: AdminAreaSettings for the groups category;
/// its JSON is Admin::SiteSettingsController#index's.
pub async fn groups_settings(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    // No AdminConstraint here: StaffConstraint, then ensure_admin.
    if let Some(refused) = super::config_branding::admin_only(&state, &guardian) {
        return Ok(refused);
    }
    if wants_json(&uri, &headers) {
        return super::site_settings::index(
            State(state),
            AuthGuardian(guardian),
            headers,
            uri,
            body,
        )
        .await;
    }
    let filters = settings_filters(&uri);
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(&mut conn, &state, &guardian, &headers, "admin_groups").await?;
    // /admin/config/site_settings.json for `categories: "groups"`.
    let area = super::site_settings::config_filters(
        &state,
        serde_json::json!({ "categories": "groups" })
            .as_object()
            .ok_or_else(|| std::io::Error::other("params"))?,
    )
    .ok_or_else(|| std::io::Error::other("the groups settings' filters"))?;
    let (site_settings, default_theme) =
        super::site_settings::document(&mut conn, &state, &shell.settings, &area).await?;
    let (groups, site_categories) = site_lists(&mut conn, &state, &shell).await?;
    let cx = shell.cx(&state);
    let page = crate::admin::site_settings_view::Page {
        settings: &site_settings,
        default_theme: &default_theme,
        groups: &groups,
        categories: &site_categories,
        filters: &filters,
        category: "all_results",
    };
    let content = crate::admin::groups_view::render(
        &cx,
        crate::admin::groups_view::Tab::Settings,
        &crate::admin::site_settings_view::area_settings(&cx, &page),
    );
    let main = crate::admin::view::contents("admin-groups settings", &content);
    let title = crate::admin::view::t(&state.i18n, "settings");
    shell.render(
        &state,
        &uri,
        &title,
        main,
        "site-settings.js",
        StatusCode::OK,
    )
}

/// GET /admin/reports: the reports index, filtered by the URL's `filter`
/// and `group` as DFilterControls keeps them; its JSON the list.
pub async fn reports_index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if wants_json(&uri, &headers) || !guardian.is_staff() {
        return super::reports::index(State(state), AuthGuardian(guardian)).await;
    }
    let mut filter = String::new();
    let mut group = String::from("all");
    for (k, v) in form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        match k.as_ref() {
            "filter" => filter = v.into_owned(),
            "group" => group = v.into_owned(),
            _ => {}
        }
    }
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(&mut conn, &state, &guardian, &headers, "admin_all_reports").await?;
    let list = super::reports::list_doc(&mut conn, &state, &shell.settings, &guardian).await?;
    let reports = list.as_array().cloned().unwrap_or_default();
    let cx = shell.cx(&state);
    let content = crate::admin::reports_view::index(
        &cx,
        &reports,
        &crate::admin::reports_view::Filters {
            filter: &filter,
            group: &group,
        },
    );
    let main = crate::admin::view::contents("admin-reports", &content);
    let title = crate::admin::view::t(&state.i18n, "admin.config.reports.title");
    shell.render(
        &state,
        &uri,
        &title,
        main,
        "admin-reports.js",
        StatusCode::OK,
    )
}

/// A request for JSON rather than a page: `.json`, XHR, or an Accept the
/// format negotiation reads as JSON.
/// GET /admin/logs/staff_action_logs as a page: the logs for the route's
/// `filters` (their JSON) and `startDate`/`endDate`, a later `page` for
/// the load-more sentinel.
pub async fn staff_action_logs_page(
    state: AppState,
    guardian: crate::guardian::Guardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    let mut filters_json = serde_json::Value::Null;
    let mut f = crate::admin::logs_view::StaffFilters::default();
    let mut page = 0i64;
    for (k, v) in form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        match k.as_ref() {
            "filters" => filters_json = serde_json::from_str(&v).unwrap_or(serde_json::Value::Null),
            "startDate" if !v.is_empty() => f.start_date = Some(v.into_owned()),
            "endDate" if !v.is_empty() => f.end_date = Some(v.into_owned()),
            "page" => page = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    let get = |k: &str| match &filters_json[k] {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    f.action_name = get("action_name");
    f.acting_user = get("acting_user");
    f.target_user = get("target_user");
    f.subject = get("subject");
    let mut permitted = Vec::new();
    for key in crate::staff_action_logs::STAFF_FILTERS {
        if let Some(v) = get(key) {
            permitted.push((key.to_string(), v));
        }
    }
    let p = crate::staff_action_logs::Params {
        action_id: get("action_id"),
        custom_type: get("custom_type"),
        acting_user: f.acting_user.clone(),
        target_user: f.target_user.clone(),
        subject: f.subject.clone(),
        action_name: f.action_name.clone(),
        start_date: f.start_date.clone(),
        end_date: f.end_date.clone(),
        page: Some(page.to_string()),
        limit: None,
        permitted,
    };
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(
        &mut conn,
        &state,
        &guardian,
        &headers,
        "admin_logs_staff_action_logs",
    )
    .await?;
    let urls = crate::url::Urls {
        config: &state.config,
        settings: &shell.settings,
    };
    let user_cx = crate::admin::user_show::Context {
        settings: &shell.settings,
        defs: &state.site_setting_defs,
        i18n: &state.i18n,
        urls: &urls,
        globals: &state.config.globals,
        development: state.config.rails_env == crate::config::RailsEnv::Development,
    };
    let cx_logs = crate::staff_action_logs::Context {
        settings: &shell.settings,
        user_cx: &user_cx,
        base_path: state.config.globals.relative_url_root(),
    };
    let doc = match crate::staff_action_logs::index(&mut conn, &cx_logs, &guardian, &p).await? {
        crate::staff_action_logs::Outcome::Json(doc) => doc,
        crate::staff_action_logs::Outcome::InvalidParameter(key) => {
            return Ok(crate::routes::search::invalid_parameters(&state, key));
        }
    };
    let categories = std::collections::HashMap::new();
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&shell.settings)?,
    };
    let cx = shell.cx(&state);
    let mut content = crate::admin::logs_view::header(
        &cx,
        shell.admin.can_see_emails,
        crate::admin::logs_view::Tab::StaffActions,
    );
    content.push_str(&crate::admin::logs_view::staff_action_logs(
        &cx, &list, &doc, &f, page,
    ));
    let main = crate::admin::view::contents("admin-logs staff-action-logs", &content);
    let title = crate::admin::view::t(&state.i18n, "admin.config.staff_action_logs.title");
    shell.render(&state, &uri, &title, main, "admin-logs.js", StatusCode::OK)
}

/// A screened emails, IPs or URLs tab as a page, from its JSON.
pub async fn screened_page(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    headers: &HeaderMap,
    uri: &Uri,
    tab: crate::admin::logs_view::Tab,
    doc: &serde_json::Value,
    filter: &str,
) -> Result<Response, AppError> {
    use crate::admin::logs_view::Tab;
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(
        &mut conn,
        state,
        guardian,
        headers,
        "admin_logs_staff_action_logs",
    )
    .await?;
    let categories = std::collections::HashMap::new();
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&shell.settings)?,
    };
    let rows = doc.as_array().cloned().unwrap_or_default();
    let cx = shell.cx(state);
    let mut content = crate::admin::logs_view::header(&cx, shell.admin.can_see_emails, tab);
    let (class, body) = match tab {
        Tab::ScreenedEmails => (
            "screened-emails",
            crate::admin::logs_view::screened_emails(&cx, &list, &rows),
        ),
        Tab::ScreenedUrls => (
            "screened-urls",
            crate::admin::logs_view::screened_urls(&cx, &list, &rows),
        ),
        _ => (
            "screened-ip-addresses",
            crate::admin::logs_view::screened_ips(&cx, &list, &rows, filter),
        ),
    };
    content.push_str(&body);
    let main = crate::admin::view::contents(&format!("admin-logs {class}"), &content);
    let title = crate::admin::view::t(&state.i18n, "admin.config.staff_action_logs.title");
    shell.render(state, uri, &title, main, "admin-logs.js", StatusCode::OK)
}

/// The search logs tab as a page, from its JSON.
pub async fn search_logs_page(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    headers: &HeaderMap,
    uri: &Uri,
    doc: &serde_json::Value,
    period: &str,
    search_type: &str,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(
        &mut conn,
        state,
        guardian,
        headers,
        "admin_logs_staff_action_logs",
    )
    .await?;
    let categories = std::collections::HashMap::new();
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&shell.settings)?,
    };
    let rows = doc.as_array().cloned().unwrap_or_default();
    let cx = shell.cx(state);
    let mut content = crate::admin::logs_view::header(
        &cx,
        shell.admin.can_see_emails,
        crate::admin::logs_view::Tab::SearchLogs,
    );
    content.push_str(&crate::admin::logs_view::search_logs(
        &cx,
        &list,
        &rows,
        period,
        search_type,
    ));
    let main = crate::admin::view::contents("admin-logs admin-search-logs", &content);
    let title = crate::admin::view::t(&state.i18n, "admin.config.staff_action_logs.title");
    shell.render(state, uri, &title, main, "admin-logs.js", StatusCode::OK)
}

/// The search log term page, from its JSON's `term`.
pub async fn search_log_term_page(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    headers: &HeaderMap,
    uri: &Uri,
    term: &str,
    details: &serde_json::Value,
    search_type: &str,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(
        &mut conn,
        state,
        guardian,
        headers,
        "admin_logs_staff_action_logs",
    )
    .await?;
    let categories = crate::topic_list_view::categories(&mut conn).await?;
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&shell.settings)?,
    };
    let pg_headlines = shell
        .settings
        .get("use_pg_headlines_for_excerpt")
        .map(|v| v.truthy())
        .unwrap_or(false);
    let result = &details["search_result"];
    let topics = result["topics"].as_array();
    let results: Vec<String> = result["posts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|post| {
            let topic = topics
                .and_then(|ts| ts.iter().find(|t| t["id"] == post["topic_id"]))
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            crate::search_view::log_term_entry(&list, post, &topic, pg_headlines)
        })
        .collect();
    let cx = shell.cx(state);
    let mut content = crate::admin::logs_view::header(
        &cx,
        shell.admin.can_see_emails,
        crate::admin::logs_view::Tab::SearchLogs,
    );
    content.push_str(&crate::admin::logs_view::search_log_term(
        &cx,
        &list,
        term,
        details,
        search_type,
        &results,
    ));
    let main = crate::admin::view::contents("admin-logs admin-search-logs", &content);
    let title = crate::admin::view::t(&state.i18n, "admin.config.staff_action_logs.title");
    shell.render(state, uri, &title, main, "admin-logs.js", StatusCode::OK)
}

/// An email logs tab as a page, from its JSON; the URL's filters fill
/// their inputs.
pub async fn email_logs_page(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    headers: &HeaderMap,
    uri: &Uri,
    tab: crate::admin::logs_view::EmailTab,
    doc: &serde_json::Value,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(&mut conn, state, guardian, headers, "admin_email_logs").await?;
    let categories = std::collections::HashMap::new();
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&shell.settings)?,
    };
    let filters: Vec<(String, String)> =
        form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
            .into_owned()
            .collect();
    let rows = doc.as_array().cloned().unwrap_or_default();
    let cx = shell.cx(state);
    let mut content = crate::admin::logs_view::email_header(&cx, tab);
    content.push_str(&crate::admin::logs_view::email_logs(
        &cx, &list, tab, &rows, &filters,
    ));
    let main = crate::admin::view::contents(&format!("admin-email-logs {}", tab.key()), &content);
    let title = crate::admin::view::t(&state.i18n, "admin.config.email_logs.title");
    shell.render(state, uri, &title, main, "admin-logs.js", StatusCode::OK)
}

pub(crate) fn wants_json(uri: &Uri, headers: &HeaderMap) -> bool {
    uri.path().ends_with(".json")
        || headers
            .get("x-requested-with")
            .is_some_and(|v| v == "XMLHttpRequest")
        || crate::routes::wants_json(uri.query(), headers)
}

/// GET /admin/users and /admin/users/list: the index's JSON, else for a
/// page 200 with the active users' list drawn, where the client's
/// adminUsers and adminUsersList index routes transitionTo; admin-users.js
/// moves the address to /admin/users/list/active.
pub async fn users_root(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if wants_json(&uri, &headers) || !guardian.is_staff() {
        return super::users::index(State(state), AuthGuardian(guardian), None, uri).await;
    }
    users_list(
        State(state),
        AuthGuardian(guardian),
        axum::extract::Path("active".to_string()),
        headers,
        uri,
    )
    .await
}

/// The users list's query params.
#[derive(Default)]
struct UsersListParams {
    filter: Option<String>,
    username: Option<String>,
    order: Option<String>,
    asc: Option<String>,
    show_emails: Option<String>,
    account_type: Option<String>,
    activation: Option<String>,
    /// DLoadMore's next page, which admin-users.js loads.
    page: Option<String>,
}

impl UsersListParams {
    fn parse(query: Option<&str>) -> UsersListParams {
        let mut p = UsersListParams::default();
        for (k, v) in form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
            let v = Some(v.into_owned());
            match k.as_ref() {
                "filter" => p.filter = v,
                "username" => p.username = v,
                "order" => p.order = v,
                "asc" => p.asc = v,
                "show_emails" => p.show_emails = v,
                "account_type" => p.account_type = v,
                "activation" => p.activation = v,
                "page" => p.page = v,
                _ => {}
            }
        }
        p
    }
}

/// GET /admin/users/list/:query: the index's JSON, else the list's page
/// (adminUsersList.show) with the users of its first page, for the
/// controller's filter, order and dropdowns as the URL carries them.
pub async fn users_list(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path(query): axum::extract::Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if wants_json(&uri, &headers) || !guardian.is_staff() {
        return super::users::index(
            State(state),
            AuthGuardian(guardian),
            Some(axum::extract::Path(query)),
            uri,
        )
        .await;
    }
    let params = UsersListParams::parse(uri.query());
    let mut conn = state.pool.acquire().await?;
    let shell = Shell::load(&mut conn, &state, &guardian, &headers, "admin_users").await?;
    let filter = params.filter.or(params.username).unwrap_or_default();
    let asc = params.asc.as_deref().is_some_and(|a| a == "true");
    let account_type = match params.account_type.as_deref() {
        Some(t @ ("human" | "bot" | "all")) if query == "staff" => t.to_string(),
        _ => "human".to_string(),
    };
    let activation = match params.activation.as_deref() {
        Some(a @ ("activated" | "not_activated")) if query == "new" => a.to_string(),
        _ => "all".to_string(),
    };
    let can_check_emails = shell.admin.admin
        || (shell.settings.get("moderators_view_emails")?.truthy() && shell.admin.staff);
    let show_emails = can_check_emails && params.show_emails.as_deref() == Some("true");
    let urls = crate::url::Urls {
        config: &state.config,
        settings: &shell.settings,
    };
    let p = crate::admin::users::ListParams {
        query: Some(query.clone()),
        order: params.order.clone(),
        asc,
        page: params
            .page
            .as_deref()
            .map(crate::ruby::to_i)
            .unwrap_or(1)
            .max(1),
        show_emails,
        filter: Some(filter.clone()).filter(|f| !f.is_empty()),
        account_type: (query == "staff").then(|| account_type.clone()),
        activation: (query == "new" && activation != "all").then(|| activation.clone()),
        ..Default::default()
    };
    let users = match crate::admin::users::list(
        &mut conn,
        &shell.settings,
        &urls,
        &guardian,
        &p,
        &format!("/admin/users/list/{query}.json"),
    )
    .await?
    {
        crate::admin::users::Listed::Users(users) => users,
        crate::admin::users::Listed::InvalidFilter => {
            return Ok(crate::routes::search::invalid_parameters(&state, "filter"));
        }
    };
    let categories = crate::topic_list_view::categories(&mut conn).await?;
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: &shell.site.base_path,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: None,
        settings: crate::topic_list_view::ListSettings::load(&shell.settings)?,
    };
    let cx = shell.cx(&state);
    let header_viewer = crate::admin::users_view::HeaderViewer {
        admin: shell.admin.admin,
        can_invite_to_forum: shell.admin.can_invite_to_forum,
    };
    let s = crate::admin::users_view::ListState {
        query: &query,
        filter: &filter,
        order: params.order.as_deref(),
        asc,
        show_emails,
        can_check_emails,
        account_type: &account_type,
        activation: &activation,
        must_approve_users: shell.settings.get("must_approve_users")?.truthy(),
        more: users.len() >= 100,
    };
    // admin-users.gjs draws its header and an empty main area, then the
    // outlet's main area with the list.
    let content = format!(
        "<div class=\"admin-users admin-config-page\">{}<div class=\"admin-container admin-config-page__main-area\"></div></div><div class=\"admin-container admin-config-page__main-area\">{}</div>",
        crate::admin::users_view::users_header(&cx, &header_viewer, &query),
        crate::admin::users_view::list(&cx, &list, &s, &users)
    );
    let main = crate::admin::view::contents("admin-users admin-users-list", &content);
    let title = crate::admin::view::t(&state.i18n, "admin.config.users.title");
    shell.render(&state, &uri, &title, main, "admin-users.js", StatusCode::OK)
}
