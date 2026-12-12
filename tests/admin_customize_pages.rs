//! The customize admin pages' HTML (90g7): each page in the admin shell
//! as Ember draws it.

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
        if body.starts_with('{') {
            request = request.header(header::CONTENT_TYPE, "application/json");
        } else if !body.is_empty() {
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
async fn the_watched_words_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    // The index answers 200 with the first action drawn (the route's
    // replaceWith); the page's JS moves the address.
    let (status, html) = admin.page("/admin/customize/watched_words").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-customize admin-watched-words action\" data-action=\"block\">"), "{html}");
    assert!(html.contains("<li class=\"block\"><a class=\"active\" href=\"/admin/customize/watched_words/action/block\">Block</a></li>"), "{html}");
    sqlx::query(
        "INSERT INTO watched_words (word, action, replacement, case_sensitive, created_at, updated_at) \
         VALUES ('bad', 1, NULL, false, now(), now()), ('cat', 5, 'dog', true, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (status, html) = admin
        .page("/admin/customize/watched_words/action/block")
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Watched words - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-customize admin-watched-words action\" data-action=\"block\">"));
    assert!(html.contains("<li class=\"block\"><a class=\"active\" href=\"/admin/customize/watched_words/action/block\">Block <span class=\"count\">(1)</span></a></li>"), "{html}");
    assert!(html.contains("<li class=\"censor\"><a href=\"/admin/customize/watched_words/action/censor\">Censor</a></li>"));
    assert!(html.contains("href=\"/admin/customize/watched_words/action/block/download\""));
    assert!(html.contains("<p class=\"about\">An error message will be displayed when attempting to create a post containing these words.</p>"));
    assert!(html.contains("show 1 word"));
    // The list waits for the checkbox; a filter shows it.
    assert!(!html.contains("watched-words-list"));
    let (_, html) = admin
        .page("/admin/customize/watched_words/action/replace?filter=ca")
        .await;
    assert!(
        html.contains("<div class=\"watched-words-list watched-words-replace\">"),
        "{html}"
    );
    assert!(html.contains("<span class=\"replacement\">dog</span>"));
    assert!(html.contains("(case-sensitive)"));
    assert!(html.contains("id=\"watched-replacement\""));
    // The filter leaves block's word out.
    assert!(html.contains(
        "<li class=\"block\"><a href=\"/admin/customize/watched_words/action/block\">Block</a></li>"
    ));
    // The JSON is unchanged.
    let (status, body) = admin
        .send(Method::GET, "/admin/customize/watched_words.json", "", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("{\"actions\":"), "{body}");
    // A filter on the index applies to the drawn action.
    let (status, html) = admin.page("/admin/customize/watched_words?filter=ca").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("data-action=\"block\""), "{html}");
    assert!(html.contains(
        "<li class=\"block\"><a class=\"active\" href=\"/admin/customize/watched_words/action/block\">Block</a></li>"
    ), "{html}");
    // Moderators see it too; anyone else gets not found.
    sqlx::query("UPDATE users SET moderator = true WHERE username = 'user2'")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut moderator = Client::logged_in(st.clone(), "user2").await;
    let (status, html) = moderator.page("/admin/customize/watched_words").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("data-action=\"block\""), "{html}");
    assert!(html.contains("<span class=\"count\">(1)</span>"), "{html}");
    let mut user = Client::logged_in(st.clone(), "user1").await;
    let (status, _) = user.page("/admin/customize/watched_words").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = user
        .page("/admin/customize/watched_words/action/block")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_robots_page() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/customize/robots").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-customize admin-customize-robots-txt\"><div class=\"admin-config-page\"><div class=\"robots-txt-edit\"><h3>Override your site&#x27;s robots.txt file:</h3>") || html.contains("<h3>Override your site's robots.txt file:</h3>"), "{html}");
    assert!(html.contains(
        "<textarea class=\"ember-text-area robots-txt-input\"># See https://datatracker.ietf.org"
    ));
    assert!(!html.contains("class=\"overridden\""));
    let (status, _) = admin
        .send(
            Method::PUT,
            "/admin/customize/robots.json",
            "robots_txt=User-agent%3A+*",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, html) = admin.page("/admin/customize/robots").await;
    assert!(
        html.contains(
            "<div class=\"overridden\">Your site’s default robots.txt file is overridden.</div>"
        ) || html.contains("class=\"overridden\""),
        "{html}"
    );
    assert!(html.contains(">User-agent: *</textarea>"));
    let mut user = Client::logged_in(st.clone(), "user1").await;
    let (status, _) = user.page("/admin/customize/robots").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_embedding_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/customize/embedding").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-customize admin-embedding\">"));
    assert!(html.contains("<div class=\"admin-config-area-empty-list\"><span class=\"admin-config-area-empty-list__title\">If you&#x27;d like to embed") || html.contains("If you'd like to embed Discourse"), "{html}");
    assert!(html.contains("<li class=\"active admin-embedding-tabs__hosts\"><a class=\"active\" href=\"/admin/customize/embedding\">Hosts</a></li>"));
    sqlx::query(
        "INSERT INTO embeddable_hosts (host, allowed_paths, category_id, created_at, updated_at) \
         VALUES ('blog.example.com', '/blog/.*', 1, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (_, html) = admin.page("/admin/customize/embedding").await;
    assert!(
        html.contains("<td class=\"d-table__cell --overview\">blog.example.com</td>"),
        "{html}"
    );
    assert!(html.contains("admin-embedding-index__full-app-toggle"));
    assert!(html.contains("admin-embedding-index__code"));
    assert!(html.contains("data-identifier=\"embedding-host-menu\""));
    let id: i32 = sqlx::query_scalar("SELECT id FROM embeddable_hosts")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let (_, html) = admin
        .page(&format!("/admin/customize/embedding/{id}"))
        .await;
    assert!(html.contains("<title>Edit host - Admin - "));
    assert!(html.contains("<h3 class=\"admin-config-area-card__title\">Edit host</h3>"));
    assert!(html.contains("value=\"blog.example.com\""));
    assert!(html.contains("category-chooser has-selection"));
    let (_, html) = admin.page("/admin/customize/embedding/new").await;
    assert!(html.contains("<title>Add host - Admin - "));
    assert!(!html.contains("d-page-header__title"));
    let (_, html) = admin
        .page("/admin/customize/embedding/posts_and_topics")
        .await;
    assert!(
        html.contains(
            "<h2 class=\"d-page-subheader__title\">Posts &amp; topics configuration</h2>"
        ),
        "{html}"
    );
    assert!(html.contains("name=\"embed_post_limit\""));
    let (_, html) = admin.page("/admin/customize/embedding/crawlers").await;
    assert!(html.contains("placeholder=\"article, #story, .post\""));
    let (_, html) = admin.page("/admin/customize/embedding/settings").await;
    assert!(
        html.contains("<div class=\"admin-contents admin-customize admin-embedding settings\">")
    );
    // The JSON is unchanged.
    let (status, body) = admin
        .send(Method::GET, "/admin/customize/embedding.json", "", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"embeddable_hosts\""));
}

#[tokio::test]
async fn the_site_texts_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/customize/site_texts").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Site texts - Admin - "));
    assert!(html.contains("<div class=\"admin-contents admin-customize admin-site-text\">"));
    assert!(html.contains("<p class=\"site-texts__recommended\">Suggested texts to customize</p>"));
    assert!(html.contains("data-site-text-id=\"login_required.welcome_message\""));
    assert!(html.contains("<span class=\"d-button-label\">Filters</span>"));
    // A search, and a filter with its drawer open.
    let (_, html) = admin
        .page("/admin/customize/site_texts?q=create%20topic&overridden=true")
        .await;
    assert!(html.contains("Filters (1)"), "{html}");
    assert!(html.contains("<input checked=\"\" id=\"toggle-overridden\" type=\"checkbox\">"));
    assert!(!html.contains("site-texts__recommended"));
    let (status, html) = admin
        .page("/admin/customize/site_texts/login_required.welcome_message?locale=en")
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<h1 class=\"d-page-header__title\">Edit site text</h1>"));
    assert!(
        html.contains("<code class=\"edit-site-text__key\">login_required.welcome_message</code>")
    );
    assert!(html.contains("Your text · English"));
    assert!(html.contains("<button class=\"interpolation-keys__pill is-used\""));
    assert!(html.contains("<a class=\"go-back\" href=\"/admin/customize/site_texts?locale=en\">"));
    // An unknown key is the JSON's 404.
    let (status, _) = admin
        .page("/admin/customize/site_texts/no.such.key?locale=en")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_email_template_editor() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin
        .page("/admin/email/templates/user_notifications.signup")
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Email settings - Admin - "));
    assert!(html.contains("<div class=\"admin-contents admin-email admin-email-templates edit\">"));
    assert!(html.contains("<li class=\"active\"><a class=\"active\" href=\"/admin/email/templates\">Templates</a></li>"), "{html}");
    assert!(html.contains("<input class=\"ember-text-field email-template__subject\" type=\"text\" value=\"[%{email_prefix}] Confirm your new account\">"));
    assert!(html.contains("<div class=\"d-editor email-template__body\">"));
    assert!(html.contains("toolbar-menu__heading-trigger"));
    assert!(html.contains("<button class=\"interpolation-keys__pill is-used\" title=\"Already used\" type=\"button\">email_token</button>"));
    assert!(!html.contains("revert-email-template"));
    // A pluralized subject links to the site texts.
    let (_, html) = admin
        .page("/admin/email/templates/system_messages.pending_users_reminder")
        .await;
    assert!(html.contains("class=\"email-template__has-multiple-subjects\" href=\"/admin/customize/site_texts?q=system_messages.pending_users_reminder\""));
    // A saved template can be reverted.
    let (status, body) = admin
        .send(
            Method::PUT,
            "/admin/email/templates/test_mailer",
            "email_template%5Bsubject%5D=Hello&email_template%5Bbody%5D=World",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, html) = admin.page("/admin/email/templates/test_mailer").await;
    assert!(html.contains("value=\"Hello\""), "{html}");
    assert!(html.contains("revert-email-template"));
}

#[tokio::test]
async fn the_color_palettes_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/colors").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<div class=\"admin-contents admin-config color-palettes\">"));
    assert!(html.contains("<h2 class=\"d-page-subheader__title\">Color palettes</h2>"));
    assert!(html.contains("create-new-palette"));
    // The built-in default first, with its preview and disabled edit.
    assert!(
        html.contains("<li class=\"admin-config-area-card color-palette\" data-palette-id=\"-1\"")
    );
    assert!(html.contains("--primary-low--preview: #e9e9e9; --tertiary-low--preview: #d1f0ff;"));
    assert!(html.contains("<svg fill=\"none\" viewBox=\"0 0 558 171\""));
    let id: i32 = sqlx::query_scalar(
        "SELECT id FROM color_schemes WHERE theme_id IS NULL ORDER BY id LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(html.contains(&format!("<a href=\"/admin/config/colors/{id}\">")));
    // The filter's query params.
    let (_, html) = admin
        .page("/admin/config/colors?filter=nothing-matches")
        .await;
    assert!(html.contains("No color palettes found"));
    let (status, html) = admin.page(&format!("/admin/config/colors/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(&format!(
        "<form class=\"form-kit\" data-palette-id=\"{id}\" novalidate=\"\">"
    )));
    assert!(html.contains("admin-config-color-palettes__edit-name"));
    assert!(html.contains("data-color-name=\"primary\""));
    assert!(html.contains("Main text and icons"));
    assert!(html.contains("data-name=\"user_selectable\""));
    // A palette that isn't there goes back to the list; the old paths go on.
    let (status, location) = admin.page("/admin/config/colors/99999").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location, "/admin/config/colors");
    let (_, location) = admin.page("/admin/customize/colors/5").await;
    assert_eq!(location, "/admin/config/colors/5");
    // The JSON is unchanged.
    let (status, body) = admin
        .send(Method::GET, "/admin/config/colors.json", "", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("{\"palettes\":"));
}

#[tokio::test]
async fn the_email_style_and_form_templates_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, location) = admin.page("/admin/customize/email_style").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location, "/admin/customize/email_style/html");
    let (status, html) = admin.page("/admin/customize/email_style/css").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(
        "<div class=\"admin-contents admin-customize admin-customize-email-style edit\">"
    ));
    assert!(html.contains("<h1 class=\"d-page-header__title\">Appearance</h1>"));
    assert!(html.contains("<li class=\"active\"><a class=\"active\" href=\"/admin/customize/email_style/css\">CSS</a></li>"));
    assert!(html.contains(
        "<div class=\"ace\" data-ace-mode=\"scss\" data-ace-src=\"/assets/ace-editor-bundle.js"
    ));
    let (status, html) = admin.page("/admin/customize/email_style/html").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("data-ace-mode=\"html\""));
    assert!(html.contains("&lt;!DOCTYPE html"));
    // The bundle is served.
    let (status, body) = admin
        .send(Method::GET, "/assets/ace-editor-bundle.js", "", false)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("ace/mode/yaml"));
    // Form templates: the list, new, a template's form.
    let (status, html) = admin.page("/admin/customize/form-templates").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<div class=\"form-templates--info\"><h2>Form Templates</h2>"));
    assert!(!html.contains("form-templates__table"));
    let (_, html) = admin.page("/admin/customize/form-templates/new").await;
    assert!(html.contains("<div class=\"new-form-template\">"));
    assert!(html.contains("quick-insert-tagchooser"));
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO form_templates (name, template, created_at, updated_at) VALUES ('Bugs', '- type: input\n  id: what', now(), now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let (_, html) = admin.page("/admin/customize/form-templates").await;
    assert!(html.contains("<td class=\"col first\">Bugs</td>"));
    let (status, html) = admin
        .page(&format!("/admin/customize/form-templates/{id}"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<div class=\"edit-form-template\">"));
    assert!(html.contains("value=\"Bugs\""));
    assert!(html.contains("btn-danger"));
    let (status, _) = admin.page("/admin/customize/form-templates/9999").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_themes_and_components_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/config/customize/themes").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<title>Themes - Themes &#38; components - Admin - "));
    assert!(html.contains("<div class=\"admin-contents admin-config customize themes\">"));
    assert!(html.contains("<section class=\"admin-config-area-card theme-card --default foundation\" data-theme-id=\"-1\""));
    assert!(html.contains("theme-card --install-more"));
    assert!(html.contains(
        "<a class=\"theme-card__title\" href=\"/admin/customize/themes/-2\">Horizon</a>"
    ));
    // Components: the empty list, then a component's row.
    let (_, html) = admin.page("/admin/config/customize/components").await;
    assert!(html.contains("No components installed."));
    sqlx::query(
        "INSERT INTO themes (name, user_id, component, enabled, created_at, updated_at) VALUES ('Widget', -1, true, true, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (_, html) = admin.page("/admin/config/customize/components").await;
    assert!(html.contains("<div class=\"d-table__overview-name\">Widget</div>"));
    assert!(
        html.contains("<div class=\"status-label-text\">Unused</div>")
            || html.contains("status-label --inactive")
    );
    assert!(html.contains("admin-config-components__toggle"));
    let (_, html) = admin
        .page("/admin/config/customize/components?name=nothing")
        .await;
    assert!(html.contains("d-filter-controls__no-results"));
    let (_, html) = admin
        .page("/admin/config/customize/theme-site-settings")
        .await;
    assert!(html.contains("data-setting-name=\"search_experience\""));
    assert!(html.contains("<a class=\"theme-link\" data-theme-id=\"-2\" href=\"/admin/customize/themes/-2\">Horizon</a>"));
    // The old paths go on to the themes.
    for path in [
        "/admin/customize",
        "/admin/customize/themes",
        "/admin/customize/components",
    ] {
        let (status, location) = admin.page(path).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(location, "/admin/config/customize/themes");
    }
    // The JSON is unchanged.
    let (status, body) = admin
        .send(Method::GET, "/admin/config/customize/themes.json", "", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("{\"themes\":"));
}

#[tokio::test]
async fn a_themes_page_and_its_code_editor() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, body) = admin
        .send(
            Method::POST,
            "/admin/themes.json",
            r#"{"theme":{"name":"Broken bits","component":true,"theme_fields":[{"name":"scss","target":"common","value":".a { color: $nope; }"},{"name":"yaml","target":"settings","value":"count:\n  default: 3\n  description: How many\nshow_it: true\n"},{"name":"en","target":"translations","value":"en:\n  greeting: Hello\n"}]}}"#,
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["theme"]["id"]
        .as_i64()
        .unwrap();

    let (status, html) = admin
        .page(&format!("/admin/customize/components/{id}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Broken bits - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-customize admin-customize-themes\"><div class=\"admin-config-page\"><div class=\"show-current-style admin-customize-themes-show\"><div class=\"back-to-themes-and-components\"><a href=\"/admin/config/customize/components\">"));
    assert!(html.contains("Back to components</a></div><span></span><div class=\"title admin-customize-themes-show__title\"><button aria-label=\"Edit theme name: Broken bits\" class=\"btn no-text btn-transparent title-button\" aria-level=\"2\" role=\"heading\" type=\"button\"><span>Broken bits</span>"));
    // The compile error, as the serializer's errors give it.
    assert!(html.contains("<div class=\"alert alert-error\">Undefined variable.</div>"));
    assert!(html.contains("<span class=\"heading created-by\">Created by:</span><span><a aria-label=\"admin&#x27;s profile\" data-user-card=\"admin\" href=\"/u/admin\" tabindex=\"0\">admin</a></span>"), "{html}");
    // A component: no palettes, the themes it is on, Add all themes.
    assert!(!html.contains("theme-settings__light-color-scheme"));
    assert!(html.contains("relative-theme-selector parent-themes-setting"));
    assert!(html.contains("<span class=\"d-button-label\">Add all themes</span>"));
    assert!(html.contains(
        "<div class=\"description\">Custom sections:</div><ul><li>Common: CSS</li></ul>"
    ));
    assert!(html.contains(
        "<div class=\"description\">You can upload assets associated with your theme such as fonts and images</div>"
    ));
    assert!(html.contains(
        "<div class=\"row setting integer theme-setting control-unit\" data-setting=\"count\""
    ));
    assert!(html.contains(
        "<input class=\"input-setting-integer\" step=\"1\" type=\"number\" value=\"3\">"
    ));
    assert!(html.contains(
        "<label class=\"checkbox-label\"><input checked type=\"checkbox\"><span></span></label>"
    ));
    assert!(html.contains("<h3>greeting</h3></div><div class=\"setting-value\"><div><textarea class=\"input-setting-textarea\">Hello</textarea></div>"));
    assert!(html.contains(&format!("<a class=\"btn btn-icon-text btn-default export\" href=\"/admin/customize/themes/{id}/export\">")));
    assert!(html.contains("<span class=\"d-button-label\">Disable</span>"));
    // An XHR gets themes#index's JSON, as Rails routes it.
    let (status, body) = admin
        .send(
            Method::GET,
            &format!("/admin/customize/themes/{id}"),
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("{\"themes\":"), "{body}");
    // A theme the list lacks goes on to the themes.
    let (status, location) = admin.page("/admin/customize/themes/99999").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location, "/admin/config/customize/themes");

    // The editor: the field's error, the fields' nav, the advanced ones
    // left out, the value in Ace.
    let (status, html) = admin
        .page(&format!(
            "/admin/customize/components/{id}/common/scss/edit"
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains("<div class=\"admin-contents admin-customize admin-customize-themes edit\">")
    );
    assert!(html.contains(&format!("<span class=\"editor-theme-name-wrapper\">Edit Code <a class=\"editor-theme-name\" href=\"/admin/customize/components/{id}\">Broken bits</a></span>")));
    assert!(html.contains("<pre class=\"field-error\">Undefined variable.</pre><div class=\"field-info\">Custom CSS rules with support for SCSS syntax</div>"));
    assert!(html.contains(&format!("<li><a class=\"active edited\" title=\"Custom CSS rules with support for SCSS syntax\" href=\"/admin/customize/components/{id}/common/scss/edit\">")));
    assert!(!html.contains(&format!(
        "href=\"/admin/customize/components/{id}/common/embedded_scss/edit\""
    )));
    // One target shown: no target nav.
    assert!(!html.contains("<div class=\"edit-main-nav admin-controls\">"));
    assert!(html.contains("data-ace-mode=\"scss\""));
    assert!(html.contains("<button class=\"btn btn-primary save-theme\" disabled=\"\" type=\"button\"><span class=\"d-button-label\">Save</span></button>"));
    // The JS field starts from the initializer's template.
    let (_, html) = admin
        .page(&format!("/admin/customize/components/{id}/common/js/edit"))
        .await;
    assert!(html.contains("data-ace-mode=\"javascript\""));
    assert!(
        html.contains("import { apiInitializer } from &quot;discourse/lib/api&quot;;"),
        "{html}"
    );
    // A field the target lacks goes to its first.
    let (status, location) = admin
        .page(&format!("/admin/customize/components/{id}/desktop/js/edit"))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location,
        format!("/admin/customize/components/{id}/desktop/scss/edit")
    );
    // Saving the JS is refused, as theme javascript is (170).
    let (status, _) = admin
        .send(
            Method::PUT,
            &format!("/admin/themes/{id}.json"),
            r#"{"theme":{"theme_fields":[{"name":"discourse/api-initializers/theme-initializer.gjs","target":"extra_js","value":"x"}]}}"#,
            true,
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    // The system theme: no code, no delete, no export.
    let (status, html) = admin.page("/admin/customize/themes/-1").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<div class=\"alert alert-info system-theme-info\">"));
    assert!(!html.contains("edit-code"));
    assert!(!html.contains("btn-danger delete"));
    assert!(html.contains("theme-settings__light-color-scheme"));

    let mut user = Client::logged_in(st.clone(), "user1").await;
    let (status, _) = user.page(&format!("/admin/customize/themes/{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = user
        .page(&format!("/admin/customize/themes/{id}/common/scss/edit"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Page loads of admin JSON paths Ember's router has no route for: Rails
/// answers with the app, which draws its not-found page. `reseed` is
/// adminCustomizeThemes' type, whose index goes on to the themes.
#[tokio::test]
async fn admin_json_paths_without_an_ember_route() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    for path in [
        "/admin/themes",
        "/admin/permalinks",
        "/admin/permalinks/1",
        "/admin/color_schemes",
        "/admin/config/design-wizard",
        "/admin/config/user_fields",
        "/admin/config/user_fields/1/edit",
    ] {
        let (status, html) = admin.page(path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {html}");
        assert!(html.contains("page-not-found"), "{path}: {html}");
    }
    let (status, location) = admin.page("/admin/customize/reseed").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location, "/admin/config/customize/themes");
}
