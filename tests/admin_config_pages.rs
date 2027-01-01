//! The /admin/config areas' HTML (90g6): each area in the admin shell
//! with its header and content as Ember draws them.

use crate::common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::{TestDb, config, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use tower::ServiceExt;

struct Client {
    state: AppState,
    cookies: Vec<(String, String)>,
    csrf: Option<String>,
    mobile: bool,
}

impl Client {
    fn anonymous(state: AppState) -> Client {
        Client {
            state,
            cookies: Vec::new(),
            csrf: None,
            mobile: false,
        }
    }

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
        let mut cookies: Vec<String> = self
            .cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        if self.mobile {
            cookies.push("mobile_view=1".into());
        }
        if !cookies.is_empty() {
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
            let v = v.to_str().unwrap();
            let pair = v.split(';').next().unwrap();
            let (name, value) = pair.split_once('=').unwrap();
            self.cookies.retain(|(n, _)| n != name);
            if !value.is_empty() {
                self.cookies.push((name.to_string(), value.to_string()));
            }
        }
        let status = response.status();
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&bytes).into_owned();
        (status, location.unwrap_or(body))
    }

    async fn logged_in(state: AppState, username: &str) -> Client {
        let mut client = Client::anonymous(state);
        let (_, csrf) = client
            .send(Method::GET, "/session/csrf.json", "", true)
            .await;
        let csrf: serde_json::Value = serde_json::from_str(&csrf).unwrap();
        client.csrf = csrf["csrf"].as_str().map(str::to_string);
        client
            .send(
                Method::POST,
                "/session",
                &format!("login={username}&password=password"),
                true,
            )
            .await;
        client
    }

    async fn page(&mut self, path: &str) -> (StatusCode, String) {
        self.send(Method::GET, path, "", false).await
    }
}

async fn admin_state(db: &TestDb) -> AppState {
    state(db.pool.clone(), config(RailsEnv::Test, &[])).await
}

#[tokio::test]
async fn the_config_areas_that_are_their_settings() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/localization").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Localization - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-config localization settings\">"));
    assert!(html.contains(
        "<li aria-current=\"page\" class=\"d-breadcrumbs__item\"><a class=\"d-breadcrumbs__link\" href=\"/admin/config/localization\">Localization</a></li>"
    ));
    assert!(html.contains("<h1 class=\"d-page-header__title\">Localization</h1>"));
    assert!(html.contains("<div class=\"admin-config-page__main-area\"><div class=\"content-body admin-config-area__settings"), "{html}");
    assert!(html.contains("data-setting=\"default_locale\""));
    // A locale list draws as a compact list.
    assert!(!html.contains("Not ported yet: the locale list setting editor"));
    assert!(html.contains("/site-settings.js"));
    // The categories an area takes, and its learn more link.
    let (_, html) = admin.page("/admin/config/spam").await;
    assert!(html.contains("<div class=\"admin-contents admin-config spam settings\">"));
    assert!(html.contains("https://meta.discourse.org/t/tips-for-preventing-spam/264020"));
    let (_, html) = admin.page("/admin/config/analytics-and-seo").await;
    assert!(html.contains("<div class=\"admin-contents admin-config admin-analytics settings\">"));
    // The JSON is the site settings controller's.
    let (status, body) = admin
        .send(
            Method::GET,
            "/admin/config/localization.json?filter_area=localization",
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("{\"site_settings\":["), "{body}");
    // Only admins.
    let (status, _) = Client::logged_in(st, "user1")
        .await
        .page("/admin/config/localization")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_flags_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/flags").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Moderation - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-config flags\">"));
    assert!(html.contains(
        "admin-flags__header-add-flag\" title=\"Add flag\" data-href=\"/admin/config/flags/new\""
    ));
    assert!(html.contains("<li class=\"active admin-flags-tabs__flags\">"));
    assert!(
        html.contains(
            "<tr class=\"d-table__row admin-flag-item off_topic saved\" data-flag-id=\"3\""
        )
    );
    // A system flag can't be edited; notify_user can't move.
    assert!(html.contains("admin-flag-item__edit\" disabled=\"\""));
    assert_eq!(html.matches("flag-menu-trigger").count(), 5, "{html}");
    assert!(html.contains("/admin-config.js"));
    // The settings tab.
    let (_, html) = admin.page("/admin/config/flags/settings").await;
    assert!(html.contains("<div class=\"admin-contents admin-config flags settings\">"));
    assert!(html.contains("<title>Flags Settings - Admin - "));
    assert!(html.contains("content-body admin-config-area__settings"));
    // The forms, without the header.
    let (_, html) = admin.page("/admin/config/flags/new").await;
    assert!(html.contains("<div class=\"admin-contents admin-config flags new\"><div class=\"admin-container admin-config-page__main-area\"><a class=\"active btn btn-transparent back-button\" href=\"/admin/config/flags\">"), "{html}");
    assert!(html.contains("<h3 class=\"admin-config-area-card__title\">Add flag</h3>"));
    assert!(html.contains("name=\"enabled\" type=\"checkbox\" checked=\"\""));
    let (_, html) = admin.page("/admin/config/flags/3").await;
    assert!(html.contains("<title>Edit Flag - Admin - "));
    assert!(html.contains("<h3 class=\"admin-config-area-card__title\">Edit flag</h3>"));
    assert!(html.contains("value=\"Off-Topic\""));
    // The JSON stays the empty action.
    let (status, _) = admin
        .send(Method::GET, "/admin/config/flags.json", "", true)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn the_permalinks_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    // None yet: the empty list.
    let (status, html) = admin.page("/admin/config/permalinks").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Permalinks - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-config admin-permalinks\"><div class=\"admin-permalinks admin-config-page\"><div class=\"d-page-header\">"));
    assert!(
        html.contains("admin-config-area-empty-list__cta-button admin-permalinks__add-permalink")
    );
    sqlx::query("INSERT INTO permalinks (url, external_url, created_at, updated_at) VALUES ('old/path', 'https://example.com/x', now(), now())")
        .execute(&db.pool)
        .await
        .unwrap();
    let (_, html) = admin.page("/admin/config/permalinks").await;
    assert!(
        html.contains("<tr class=\"d-table__row admin-permalink-item old_path\""),
        "{html}"
    );
    assert!(html.contains("d-icon-up-right-from-square"));
    assert!(html.contains("<a href=\"https://example.com/x\">https://example.com/x</a>"));
    assert!(html.contains("d-filter-controls__input"));
    // A filter's results, for the script.
    let (_, html) = admin.page("/admin/config/permalinks?filter=zzz").await;
    assert!(
        html.starts_with("<div class=\"d-filter-controls__no-results\">"),
        "{html}"
    );
    // The forms go without the header; the edit shows the type's field.
    let id: i32 = sqlx::query_scalar("SELECT id FROM permalinks WHERE url = 'old/path'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let (_, html) = admin.page(&format!("/admin/config/permalinks/{id}")).await;
    assert!(html.contains("<div class=\"admin-contents admin-config admin-permalinks edit\"><div class=\"admin-permalinks admin-config-page\"><div class=\"admin-container admin-config-page__main-area\"><a class=\"active btn btn-transparent back-button\""), "{html}");
    assert!(html.contains("selected=\"\" value=\"external_url\""));
    assert!(html.contains("name=\"externalUrl\" value=\"https://example.com/x\""));
    let (_, html) = admin.page("/admin/config/permalinks/new").await;
    assert!(html.contains("<h3 class=\"admin-config-area-card__title\">Add permalink</h3>"));
    assert!(html.contains("name=\"topicId\""));
    let (_, html) = admin.page("/admin/config/permalinks/settings").await;
    assert!(html.contains("<li class=\"active admin-permalinks-tabs__settings\">"));
    // The JSON stays the controller's.
    let (status, body) = admin
        .send(Method::GET, "/admin/config/permalinks.json", "", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("[{"), "{body}");
}

#[tokio::test]
async fn the_user_fields_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/user-fields").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>User fields - Admin - "), "{html}");
    assert!(html.contains("admin-user_fields__add-emoji"));
    sqlx::query("INSERT INTO user_fields (name, description, field_type_enum, editable, requirement, show_on_profile, show_on_user_card, searchable, show_on_signup, position, created_at, updated_at) VALUES ('Company', 'Where you work', 0, false, 2, false, false, true, true, 1, now(), now())")
        .execute(&db.pool)
        .await
        .unwrap();
    let (_, html) = admin.page("/admin/config/user-fields").await;
    assert!(
        html.contains(
            "<div class=\"d-table__overview-name admin-user_field-item__name\">Company</div>"
        ),
        "{html}"
    );
    assert!(html.contains("<div class=\"d-table__overview-flags\">"));
    let id: i32 = sqlx::query_scalar("SELECT id FROM user_fields WHERE name = 'Company'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let (_, html) = admin
        .page(&format!("/admin/config/user-fields/{id}/edit"))
        .await;
    assert!(
        html.contains("<title>Edit User Field - User fields - Admin - "),
        "{html}"
    );
    assert!(!html.contains("d-page-header__title"));
    assert!(html.contains("value=\"Company\""));
    assert!(html.contains("data-editable-false=\"\""));
    let (_, html) = admin.page("/admin/config/user-fields/new").await;
    assert!(html.contains("<title>Add User Field - User fields - Admin - "));
    assert!(html.contains("value=\"optional\" checked=\"\""));
    // The JSON stays the controller's.
    let (status, body) = admin
        .send(Method::GET, "/admin/config/user-fields.json", "", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("{\"user_fields\":["), "{body}");
}

#[tokio::test]
async fn the_content_and_login_areas() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    // Content: each tab titled by its own label.
    let (status, html) = admin.page("/admin/config/content").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains("<title>Categories &#38; tags - Admin - "),
        "{html}"
    );
    assert!(
        html.contains("<div class=\"admin-contents admin-config content categories-and-tags\">")
    );
    assert!(
        html.contains("<li class=\"active\"><a class=\"active\" href=\"/admin/config/content\">")
    );
    assert!(html.contains("data-setting=\"tag_style\""));
    // A setting's preview, with its value.
    assert!(
        html.contains("<div class=\"preview\" data-template="),
        "{html}"
    );
    let (_, html) = admin.page("/admin/config/content/sharing").await;
    assert!(html.contains("<div class=\"admin-contents admin-config content sharing\">"));
    // The settings route goes to the first tab.
    let (status, location) = admin.page("/admin/config/content/settings").await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(location, "/admin/config/content");
    // Login: titled by the area; its settings tab adds a crumb.
    let (_, html) = admin.page("/admin/config/login-and-authentication").await;
    assert!(
        html.contains("<title>Login &#38; authentication - Admin - "),
        "{html}"
    );
    assert!(html.contains("<div class=\"admin-contents admin-config login settings\">"));
    assert_eq!(
        html.matches("class=\"d-breadcrumbs__item\"").count(),
        3,
        "{html}"
    );
    let (_, html) = admin
        .page("/admin/config/login-and-authentication/authenticators")
        .await;
    assert!(html.contains("<div class=\"admin-contents admin-config login authenticators\">"));
    // Discourse ID's tab: its card under the area's header, the
    // regenerate button disabled without credentials.
    let (status, html) = admin
        .page("/admin/config/login-and-authentication/discourse-id")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<div class=\"admin-contents admin-config login discourse-id\">"));
    assert!(
        html.contains("<title>Login &#38; authentication - Admin - "),
        "{html}"
    );
    assert!(
        html.contains("class=\"admin-config-area discourse-id-admin\""),
        "{html}"
    );
    assert!(
        html.contains(
            "aria-checked=\"false\" class=\"d-toggle-switch__checkbox discourse-id-toggle\""
        ),
        "{html}"
    );
    assert!(html.contains("disabled"), "{html}");
    assert!(
        html.contains("<span class=\"discourse-id-stats__value\">0</span>"),
        "{html}"
    );
    assert!(html.contains("admin-discourse-id.js"), "{html}");
    // The JSON is the site settings controller's.
    let (status, body) = admin
        .send(
            Method::GET,
            "/admin/config/content.json?filter_area=sharing",
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("{\"site_settings\":["), "{body}");
}

#[tokio::test]
async fn the_emoji_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/emoji").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Emoji - Admin - "), "{html}");
    assert!(
        html.contains("<div class=\"admin-emoji admin-config-page\"><div class=\"d-page-header\">")
    );
    assert!(html.contains("<li class=\"active admin-emoji-tabs__emoji\">"));
    // No custom emoji: the empty list.
    assert!(html.contains("admin-config-area-empty-list__cta-button admin-emoji__add-emoji"));
    // The new and import routes hide the header.
    let (_, html) = admin.page("/admin/config/emoji/new").await;
    assert!(
        html.contains("<div class=\"admin-contents admin-config admin-emojis new\""),
        "{html}"
    );
    assert!(!html.contains("d-page-header__title"));
    assert!(html.contains("id=\"emoji-group-selector\""));
    assert!(html.contains("<h3 class=\"admin-config-area-card__title\">Add emoji</h3>"));
    let (_, html) = admin.page("/admin/config/emoji/import").await;
    assert!(html.contains("<title>Import - Emoji - Admin - "), "{html}");
    assert!(html.contains("class=\"admin-emoji-import__file-input\""));
    let (_, html) = admin.page("/admin/config/emoji/settings").await;
    assert!(
        html.contains("<title>Settings - Emoji - Admin - "),
        "{html}"
    );
    assert!(html.contains("data-setting=\"enable_emoji\""));
    // discourse-reactions' like reaction leads its enabled reactions.
    assert!(
        html.contains("data-fixed=\"heart\"><ul class=\"values emoji-value-list\"><li class=\"value\" data-index=\"0\" data-added=\"\"><button class=\"btn no-text btn-icon btn-default remove-value-btn btn-small\" disabled=\"\""),
        "{html}"
    );
    // The JSON stays the controller's, on the routes' paths too.
    let (status, body) = admin
        .send(Method::GET, "/admin/config/emoji.json", "", true)
        .await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "[]"));
    let (status, body) = admin
        .send(Method::GET, "/admin/config/emoji/new", "", true)
        .await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "[]"));
    // StaffConstraint: not found for anyone off staff.
    let mut user = Client::logged_in(st, "user1").await;
    let (status, _) = user.page("/admin/config/emoji/settings").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_logo_and_fonts_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/logo").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Logo - Admin - "), "{html}");
    assert!(html.contains("<form class=\"form-kit admin-logo-form\""));
    // The seeded logo with its measured size, the square icon's
    // placeholder, the collapsed sections' fields waiting.
    assert!(
        html.contains("data-target-height=\"512\" data-target-width=\"1858\""),
        "{html}"
    );
    assert!(html.contains("<div class=\"placeholder-overlay\" style=\"background-image: url(http://test.localhost/images/discourse-logo-sketch-small.png)\">"), "{html}");
    assert!(html.contains("<template class=\"admin-config-area-card-section__template\"><div class=\"admin-config-area-card-section__content\"><div class=\"form-kit__container form-kit__field form-kit__field-image\" data-control-type=\"image\" data-name=\"mobile_logo\""));
    assert!(
        html.contains("<template class=\"admin-logo-form__dark\" data-for=\"logo_dark_required\">")
    );
    let (_, html) = admin.page("/admin/config/fonts").await;
    assert!(html.contains("<title>Fonts - Admin - "), "{html}");
    assert!(html.contains("admin-fonts-form__button-option font btn-flat body-font-inter active\" type=\"button\" data-value=\"inter\">Inter</button>"), "{html}");
    assert!(html.contains("text-size btn-flat normal active"));
    // Each choice draws in its own font: the wizard stylesheet's fonts,
    // which admins are served on every page, give the classes and faces.
    assert!(html.contains("<link rel=\"stylesheet\" href=\"/assets/wizard_fonts.css\">"));
    assert!(html.contains("body-font-open-sans\" type=\"button\" data-value=\"open_sans\">"));
    let (status, css) = admin
        .send(Method::GET, "/assets/wizard_fonts.css", "", false)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        css.contains(".body-font-open-sans {\n  font-family: Open Sans, Arial, sans-serif;\n}")
    );
    assert!(css.contains("/fonts/OpenSans-Regular.woff2?v=0.0.20\") format(\"woff2\");"));
    let (_, html) = admin.page("/latest").await;
    assert!(html.contains("<link rel=\"stylesheet\" href=\"/assets/wizard_fonts.css\">"));
    let (status, html) = Client::logged_in(st.clone(), "user1")
        .await
        .page("/latest")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("wizard_fonts.css"));
    // The controllers' index answers JSON with no content.
    let (status, body) = admin
        .send(Method::GET, "/admin/config/fonts.json", "", true)
        .await;
    assert_eq!((status, body.as_str()), (StatusCode::NO_CONTENT, ""));
    let (status, _) = Client::logged_in(st, "user1")
        .await
        .page("/admin/config/logo")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_welcome_banner_page() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/welcome-banner").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    // The route has no title token.
    assert!(html.contains("<title>Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-config admin-welcome-banner\">"));
    // The enabled themes, the site texts in the site's locale, the
    // settings' selects.
    assert!(
        html.contains("<span class=\"d-multi-select-trigger__selection-label\">Foundation</span>"),
        "{html}"
    );
    assert!(html.contains("name=\"headerNewMembers\" placeholder=\"Welcome, %{preferred_display_name}!\" type=\"text\" value=\"Welcome, %{preferred_display_name}!\""), "{html}");
    assert!(html.contains("selected=\"\" value=\"top_menu_pages\""));
    assert!(html.contains("data-name=\"English\""), "{html}");
    let (status, body) = admin
        .send(Method::GET, "/admin/config/welcome-banner.json", "", true)
        .await;
    assert_eq!((status, body.as_str()), (StatusCode::NO_CONTENT, ""));
}

#[tokio::test]
async fn the_about_page() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/about").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>About your site - Admin - "), "{html}");
    // The four cards with their forms, the site's title in the first.
    for class in [
        "admin-config-area-about__general-settings-section",
        "admin-config-area-about__contact-information-section",
        "admin-config-area-about__your-organization-section",
        "admin-config-area-about__extra-groups-section",
    ] {
        assert!(html.contains(class), "{class}");
    }
    assert!(
        html.contains(
            "name=\"name\" placeholder=\"Example Community\" type=\"text\" value=\"Discourse\""
        ),
        "{html}"
    );
    assert!(html.contains(
        "<textarea autocomplete=\"off\" class=\"d-editor-input\" name=\"extendedDescription\">"
    ));
    assert!(html.contains("selected=\"\" value=\"alphabetically\""));
    // No language selector while content localization is off.
    assert!(!html.contains("admin-config-area-about__language-toolbar"));
    let (status, body) = admin
        .send(Method::GET, "/admin/config/about.json", "", true)
        .await;
    assert_eq!((status, body.as_str()), (StatusCode::NO_CONTENT, ""));
    // AdminConstraint: not found for anyone else.
    let (status, _) = Client::logged_in(st, "user1")
        .await
        .page("/admin/config/about")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_category_management_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    // The index goes on to the list of all.
    let (status, location) = admin.page("/admin/config/category-management").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{location}");
    assert_eq!(location, "/admin/config/category-management/all");
    let (status, html) = admin.page("/admin/config/category-management/all").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains("<title>All categories - Category management - Admin - "),
        "{html}"
    );
    assert!(html.contains("<li class=\"active\"><a class=\"active\" href=\"/admin/config/category-management/all\">All categories</a></li>"));
    // Every category with its type badges, a subcategory with its parent.
    assert!(
        html.contains("<tr class=\"d-table__row\" data-category-id=\"4\">"),
        "{html}"
    );
    assert!(html.contains("data-category-type=\"discussion\""));
    assert!(html.contains("href=\"/c/general/sub-general/edit/general\""));
    // A type's list: General is not a discussion category once it's a
    // support one.
    sqlx::query("INSERT INTO discourse_solved_category_settings (category_id, enable_accepted_answers, created_at, updated_at) VALUES (4, true, now(), now())")
        .execute(&db.pool)
        .await
        .unwrap();
    let (_, html) = admin
        .page("/admin/config/category-management/discussion")
        .await;
    assert!(!html.contains("data-category-id=\"4\">"), "{html}");
    assert!(!html.contains("data-category-type="));
    let (_, html) = admin
        .page("/admin/config/category-management/support?fragment=1")
        .await;
    assert!(html.starts_with("<div><table"), "{html}");
    assert!(html.contains("data-category-id=\"4\""));
    let (status, _) = admin
        .page("/admin/config/category-management/nonsense")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, html) = admin
        .page("/admin/config/category-management/settings")
        .await;
    assert!(html.contains("<title>Settings - Category management - Admin - "));
    assert!(html.contains("data-setting=\"desktop_category_page_style\""));
    // default_composer_category's CategoryChooser heads with the chosen
    // category's badge, as modifySelection draws it, not its bare name.
    let control = html
        .split("id=\"control-default_composer_category\"")
        .nth(1)
        .and_then(|rest| rest.split("</details>").next())
        .expect("the default composer category's control");
    assert!(
        control.contains("category-chooser has-selection"),
        "{control}"
    );
    assert!(
        control.contains(
            "data-value=\"4\" title=\"General\"><span class=\"name\"><span class=\"badge-category__wrapper\""
        ),
        "{control}"
    );
    assert!(control.contains("<span class=\"badge-category__name\">General</span>"));
}

#[tokio::test]
async fn the_upcoming_changes_page() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/upcoming-changes").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains("<title>Upcoming changes - Admin - "),
        "{html}"
    );
    assert!(html.contains("<div class=\"admin-contents admin-config upcoming-changes\">"));
    // The page lists the statuses short of permanent.
    assert!(html.contains("data-upcoming-change=\"enable_unified_new\""));
    assert!(!html.contains("data-upcoming-change=\"rename_faq_to_guidelines\""));
    assert!(html.contains("/admin-upcoming-changes.js"));
    // The JSON, with the given statuses only; the visit is remembered.
    let (status, body) = admin
        .send(
            Method::GET,
            "/admin/config/upcoming-changes.json?filter_statuses=permanent",
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let changes = json["upcoming_changes"].as_array().unwrap();
    assert!(!changes.is_empty());
    assert!(
        changes
            .iter()
            .all(|c| c["upcoming_change"]["status"] == "permanent")
    );
    let visited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM user_custom_fields WHERE name = 'last_visited_upcoming_changes_at'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(visited, 1);
    // Enabled for staff: the groups, then the toggle.
    let (status, body) = admin
        .send(
            Method::PUT,
            "/admin/config/upcoming-changes/groups.json",
            "setting=enable_category_hashtag_cards&group_names%5B%5D=staff",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = admin
        .send(
            Method::PUT,
            "/admin/config/upcoming-changes/toggle.json",
            "setting_name=enable_category_hashtag_cards&enabled=true",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = admin
        .send(Method::GET, "/admin/config/upcoming-changes.json", "", true)
        .await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let change = json["upcoming_changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["setting"] == "enable_category_hashtag_cards")
        .unwrap();
    assert_eq!(change["value"], true);
    assert_eq!(change["upcoming_change"]["enabled_for"], "staff");
    assert_eq!(change["groups"], "staff");
    // StaffConstraint: not found for anyone else.
    let (status, _) = Client::logged_in(st, "user1")
        .await
        .page("/admin/config/upcoming-changes")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_mcp_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/mcp").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>MCP server - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-config mcp\">"));
    assert!(html.contains("<div class=\"admin-mcp__overview-grid\">"));
    // The setup checklist while the server is off.
    assert!(html.contains("admin-mcp__checklist"));
    let (_, html) = admin.page("/admin/config/mcp/capabilities").await;
    assert!(html.contains("data-primitive-id=\"tool:discourse_search\""));
    assert!(html.contains("/admin-mcp.js"));
    let (_, html) = admin.page("/admin/config/mcp/access").await;
    // Admins' rule, created as the access page is read.
    assert!(html.contains("data-group-id=\"1\""), "{html}");
    let (_, html) = admin.page("/admin/config/mcp/access/new").await;
    assert!(html.contains("admin-mcp__access-form"));
    assert!(!html.contains("d-page-header__title"));
    let (status, _) = admin.page("/admin/config/mcp/access/99/edit").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, html) = admin.page("/admin/config/mcp/clients").await;
    assert!(html.contains("admin-config-area-empty-list"));
    let (_, html) = admin
        .page("/admin/config/mcp/clients/new?fragment=1&preset=codex")
        .await;
    assert!(html.contains("value=\"codex\""), "{html}");
    let (_, html) = admin.page("/admin/config/mcp/activity").await;
    assert!(html.contains("db-date-range__trigger"));
    let (_, body) = admin
        .page("/admin/config/mcp/authorizations?fragment=1")
        .await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["count"], 0);
    let (_, html) = admin.page("/admin/config/mcp/settings").await;
    assert!(html.contains("data-setting=\"mcp_server_enabled\""));
    let (status, _) = admin.page("/admin/config/mcp/nonsense").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_admin_search() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/search?filter=logo").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Search - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-search\">"));
    // The spinner until the items load, and the modal on every page.
    assert!(html.contains("class=\"loading-container visible\" data-loading=\"true\""));
    assert!(html.contains("<template id=\"admin-search-modal-template\">"));
    assert!(html.contains("/admin-search.js"));
    let (_, dashboard) = admin.page("/admin").await;
    assert!(dashboard.contains("<template id=\"admin-search-modal-template\">"));

    // The data source's items, the pages first; the visit to the
    // upcoming changes is remembered.
    let (status, body) = admin
        .send(Method::GET, "/admin/search?fragment", "", true)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let items = json["items"].as_array().unwrap();
    assert_eq!(items[0]["type"], "page");
    let find = |url: &str| {
        items
            .iter()
            .find(|i| i["url"] == url)
            .unwrap_or_else(|| panic!("no item for {url}"))
            .clone()
    };
    let logo = find("/admin/config/logo");
    assert_eq!(logo["label"], "Appearance > Logo");
    assert_eq!(logo["icon"], "fab-discourse");
    let hooks = find("/admin/plugins/chat/hooks");
    assert_eq!(hooks["label"], "Plugins > Chat > Incoming webhooks");
    let force_https = find("/admin/config/security?filter=force_https");
    assert_eq!(force_https["label"], "Security > Force HTTPS");
    assert_eq!(force_https["type"], "setting");
    let slack = find(
        "/admin/site_settings/category/discourse_chat_integration?filter=chat_integration_slack_icon_url",
    );
    assert_eq!(slack["label"], "Plugins > Chat integration Slack icon URL");
    assert!(items.iter().any(|i| i["type"] == "report"));
    assert!(items.iter().any(|i| i["type"] == "upcoming_change"));
    let visited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM user_custom_fields WHERE name = 'last_visited_upcoming_changes_at'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(visited, 1);

    // /admin/search/all as HTML renders nothing.
    let (status, body) = admin.page("/admin/search/all").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
}

#[tokio::test]
async fn the_whats_new_page() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let feed = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("parity/writes/files/new_features_feed.json"),
    )
    .unwrap();
    let mut conn = db.pool.acquire().await.unwrap();
    discourse_rs::new_features::update(&mut conn, &st, &feed)
        .await
        .unwrap();
    drop(conn);
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    // Unseen until the page is visited.
    let (_, current) = admin
        .send(Method::GET, "/session/current.json", "", true)
        .await;
    assert!(
        current.contains("\"has_unseen_features\":true"),
        "{current}"
    );
    let (status, html) = admin.page("/admin/whats-new").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("new? - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents whats-new\">"));
    // A feed entry (its description cooked), a permanent change, and the
    // calendar plugin's entries left out (the site has no such plugin).
    assert!(html.contains("id=\"what-users-are-asking-with-ask-ai\""));
    assert!(html.contains("<a href=\"https://meta.discourse.org/t/search-better-in-your-community-with-ask-ai/411346\">Ask AI</a>"));
    assert!(html.contains("id=\"upcoming-change-rename_faq_to_guidelines\""));
    assert!(!html.contains("Run Zoom webinars in your community"));
    assert!(html.contains("data-new-features-group=\"September 2026\""));
    assert!(html.contains("/admin-whats-new.js"));
    let (_, current) = admin
        .send(Method::GET, "/session/current.json", "", true)
        .await;
    assert!(
        current.contains("\"has_unseen_features\":false"),
        "{current}"
    );
}

#[tokio::test]
async fn the_discourse_id_challenge_is_open_to_anyone() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut anon = Client::anonymous(st.clone());
    let (status, _) = anon.page("/.well-known/discourse-id-challenge").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    sqlx::query(
        "INSERT INTO discourse_rs.cached_values (key, value, expires_at) \
         VALUES ('discourse_id_challenge_token', 'tok-x', now() + interval '10 minutes')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    // Login required or not.
    sqlx::query(
        "INSERT INTO site_settings (name, data_type, value, created_at, updated_at) \
         VALUES ('login_required', 5, 't', now(), now()) \
         ON CONFLICT (name) DO UPDATE SET value = 't'",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    for path in [
        "/.well-known/discourse-id-challenge",
        "/.well-known/discourse-id-challenge.json",
    ] {
        let (status, body) = anon.page(path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["token"], "tok-x");
        assert!(json["domain"].is_string());
        assert!(json.get("path").is_none());
    }

    // An expired token is gone.
    sqlx::query(
        "UPDATE discourse_rs.cached_values SET expires_at = now() - interval '1 second' \
         WHERE key = 'discourse_id_challenge_token'",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (status, _) = anon.page("/.well-known/discourse-id-challenge").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_registered_site_sends_discourse_id_its_new_name() {
    use std::sync::{Arc, Mutex};
    let db = TestDb::new().await;
    // A stand-in for Discourse ID that keeps what it is sent.
    let sent: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::default();
    let kept = sent.clone();
    let app = axum::Router::new().fallback(
        move |uri: axum::http::Uri, axum::Json(body): axum::Json<serde_json::Value>| {
            let kept = kept.clone();
            async move {
                kept.lock()
                    .unwrap()
                    .push((uri.path().to_string(), body.clone()));
                match uri.path() {
                    "/challenge" => axum::Json(serde_json::json!({
                        "token": "tok-md", "domain": body["domain"]
                    })),
                    _ => axum::Json(
                        serde_json::json!({ "client_id": "cid", "client_secret": "sec" }),
                    ),
                }
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    common::set_setting(&db.pool, "discourse_id_provider_url", 1, &provider).await;
    common::set_setting(&db.pool, "allowed_internal_hosts", 8, "127.0.0.1").await;

    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    // Not registered: nothing is sent.
    let (status, _) = admin
        .send(
            Method::PUT,
            "/admin/site_settings/title",
            "title=Unregistered",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    discourse_rs::request_tracking::drain().await;
    assert!(sent.lock().unwrap().is_empty());

    common::set_setting(&db.pool, "discourse_id_client_id", 1, "cid-0").await;
    common::set_setting(&db.pool, "discourse_id_client_secret", 1, "sec-0").await;
    let (status, _) = admin
        .send(
            Method::PUT,
            "/admin/site_settings/title",
            "title=Renamed+Forum",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    discourse_rs::request_tracking::drain().await;
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0].0, "/challenge");
    let (path, body) = &sent[1];
    assert_eq!(path, "/register");
    assert_eq!(body["update"], true);
    assert_eq!(body["client_name"], "Renamed Forum");
    assert_eq!(body["client_id"], "cid-0");
    assert_eq!(body["client_secret"], "sec-0");
    assert_eq!(body["challenge_token"], "tok-md");
    assert!(
        body["redirect_uri"]
            .as_str()
            .unwrap()
            .ends_with("/auth/discourse_id/callback")
    );
    // An update keeps the site's own credentials.
    let secret: String = sqlx::query_scalar(
        "SELECT value FROM site_settings WHERE name = 'discourse_id_client_secret'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(secret, "sec-0");
}

/// The site_setting_changed handlers fire for the About page and the
/// setup wizard as for the settings page: a registered site's rename goes
/// to Discourse ID and rewrites the welcome topic.
#[tokio::test]
async fn the_about_page_and_the_wizard_run_the_change_handlers() {
    use std::sync::{Arc, Mutex};
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_test_writer()
        .try_init();
    let db = TestDb::new().await;
    let sent: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::default();
    let kept = sent.clone();
    let app = axum::Router::new().fallback(
        move |uri: axum::http::Uri, axum::Json(body): axum::Json<serde_json::Value>| {
            let kept = kept.clone();
            async move {
                kept.lock()
                    .unwrap()
                    .push((uri.path().to_string(), body.clone()));
                match uri.path() {
                    "/challenge" => axum::Json(serde_json::json!({
                        "token": "tok-md", "domain": body["domain"]
                    })),
                    _ => axum::Json(
                        serde_json::json!({ "client_id": "cid", "client_secret": "sec" }),
                    ),
                }
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    common::set_setting(&db.pool, "discourse_id_provider_url", 1, &provider).await;
    common::set_setting(&db.pool, "allowed_internal_hosts", 8, "127.0.0.1").await;
    common::set_setting(&db.pool, "discourse_id_client_id", 1, "cid-0").await;
    common::set_setting(&db.pool, "discourse_id_client_secret", 1, "sec-0").await;

    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let welcome_title = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT t.title FROM topics t JOIN site_settings s ON s.name = 'welcome_topic_id' \
             AND t.id::text = s.value",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
    };
    let wizard = |title: &str| {
        format!(
            "fields[title]={title}&fields[default_locale]=en&fields[login_required]=public\
             &fields[invite_only]=sign_up&fields[must_approve_users]=no"
        )
    };
    for (path, body, name) in [
        (
            "/admin/config/about.json",
            "general_settings[name]=About+Forum&general_settings[summary]=Quack".to_string(),
            "About Forum",
        ),
        (
            "/wizard/steps/setup.json",
            wizard("+Wizard+Forum+"),
            "Wizard Forum",
        ),
    ] {
        sent.lock().unwrap().clear();
        let (status, reply) = admin.send(Method::PUT, path, &body, true).await;
        assert_eq!(status, StatusCode::OK, "{path}: {reply}");
        discourse_rs::request_tracking::drain().await;
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "{path}: {sent:?}");
        assert_eq!(sent[0].0, "/challenge");
        assert_eq!(sent[1].0, "/register");
        assert_eq!(sent[1].1["update"], true);
        assert_eq!(sent[1].1["client_name"], name, "{path}");
        let title = welcome_title().await;
        assert!(title.contains(name), "{path}: {title}");
    }
    // The wizard with the title as it is changes nothing: nothing is sent.
    sent.lock().unwrap().clear();
    let (status, _) = admin
        .send(
            Method::PUT,
            "/wizard/steps/setup.json",
            &wizard("Wizard+Forum"),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    discourse_rs::request_tracking::drain().await;
    assert!(sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_topic_gets_its_generated_og_card() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_test_writer()
        .try_init();
    let db = TestDb::new().await;
    common::set_setting(&db.pool, "generate_topic_og_image", 5, "t").await;
    let st = admin_state(&db).await;
    let mut conn = st.pool.acquire().await.unwrap();
    let settings = discourse_rs::site_settings::SiteSettings::load(
        &mut conn,
        &st.site_setting_defs,
        &st.config.globals,
    )
    .await
    .unwrap();
    let cx = discourse_rs::og_image::Cx {
        config: &st.config,
        settings: &settings,
        i18n: &st.i18n,
    };
    // A topic in a public category, without an image of its own.
    sqlx::query("UPDATE topics SET image_upload_id = NULL WHERE id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    discourse_rs::og_image::job(&mut conn, &cx, 3)
        .await
        .unwrap();
    drop(conn);
    let (upload_id, filename, width, height): (i64, String, Option<i32>, Option<i32>) =
        sqlx::query_as(
            "SELECT u.id::bigint, u.original_filename, u.width, u.height FROM topics t \
         JOIN uploads u ON u.id = t.og_image_upload_id WHERE t.id = 3",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(filename, "topic-og-3.png");
    assert_eq!((width, height), (Some(1200), Some(630)));
    let referenced: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM upload_references WHERE target_type = 'Topic' AND target_id = 3 AND upload_id = $1)",
    )
    .bind(upload_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(referenced);

    // The topic's page shares it.
    let slug: String = sqlx::query_scalar("SELECT slug FROM topics WHERE id = 3")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let page = format!("/t/{slug}/3");
    let mut anon = Client::anonymous(st.clone());
    let (status, html) = anon.page(&page).await;
    assert_eq!(status, StatusCode::OK);
    // The app binds an upload id as an i32 for this statement, and the
    // pool's connections cache it with that parameter type.
    let url: String = sqlx::query_scalar("SELECT url FROM uploads WHERE id = $1")
        .bind(i32::try_from(upload_id).unwrap())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(
        html.contains(&format!(
            "<meta property=\"og:image\" content=\"http://test.localhost{url}\">"
        )),
        "{html}"
    );

    // A topic in a read-restricted category is not eligible: its card goes
    // when it moves there.
    sqlx::query("UPDATE categories SET read_restricted = TRUE WHERE id = (SELECT category_id FROM topics WHERE id = 3)")
        .execute(&db.pool)
        .await
        .unwrap();
    let (_, html) = anon.page(&page).await;
    assert!(!html.contains(&url), "{html}");

    // The admin preview draws the card without keeping it.
    sqlx::query("UPDATE categories SET read_restricted = FALSE WHERE id = (SELECT category_id FROM topics WHERE id = 3)")
        .execute(&db.pool)
        .await
        .unwrap();
    let uploads_before: i64 = sqlx::query_scalar("SELECT count(*) FROM uploads")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, body) = admin
        .send(
            Method::GET,
            "/admin/config/logo/og-image-preview.json?topic_id=3",
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["topic_id"], 3);
    let data = json["url"].as_str().unwrap();
    let encoded = data
        .strip_prefix("data:image/png;base64,")
        .expect("a png data uri");
    use base64::Engine;
    let png = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    let image = image::load_from_memory(&png).unwrap();
    assert_eq!((image.width(), image.height()), (1200, 630));
    let uploads_after: i64 = sqlx::query_scalar("SELECT count(*) FROM uploads")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(uploads_before, uploads_after);
}
