//! The admin pages' HTML: the admin shell (the admin sidebar panel, the
//! page header with its breadcrumbs, the admin classes) and the /admin
//! dashboard drawn from the document /admin/dashboard.json serves.

use crate::common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::{TestDb, config, set_setting, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use tower::ServiceExt;

const BOOL: i32 = 5;

struct Client {
    state: AppState,
    cookies: Vec<(String, String)>,
    csrf: Option<String>,
    mobile: bool,
    // A header the next request carries (htmx's HX-Current-URL).
    extra: Option<(String, String)>,
}

impl Client {
    fn anonymous(state: AppState) -> Client {
        Client {
            state,
            cookies: Vec::new(),
            csrf: None,
            mobile: false,
            extra: None,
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
        if let Some((name, value)) = self.extra.take() {
            request = request.header(name, value);
        }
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
        // A redirect's location, else the body.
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

    async fn page_with_header(
        &mut self,
        path: &str,
        name: &str,
        value: &str,
    ) -> (StatusCode, String) {
        self.extra = Some((name.to_string(), value.to_string()));
        self.page(path).await
    }

    async fn page(&mut self, path: &str) -> (StatusCode, String) {
        self.send(Method::GET, path, "", false).await
    }
}

async fn admin_state(db: &TestDb) -> AppState {
    // The redesigned dashboard, as the reference runs it.
    set_setting(&db.pool, "dashboard_improvements", BOOL, "t").await;
    state(db.pool.clone(), config(RailsEnv::Test, &[])).await
}

#[tokio::test]
async fn only_staff_get_the_admin() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    // dashboard#show's ensure_staff (Discourse 04ee4fa3b1b), past the
    // StaffConstraint every other admin page keeps.
    let (status, html) = Client::anonymous(st.clone()).page("/admin").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!html.contains("admin-panel"));
    let mut user1 = Client::logged_in(st, "user1").await;
    let (status, _) = user1.page("/admin").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = user1.page("/admin/site_settings").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_dashboard_has_the_admin_shell() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let (status, html) = Client::logged_in(st, "admin").await.page("/admin").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Dashboard - Admin - "), "{html}");
    assert!(html.contains(" admin-area\""));
    assert!(html.contains(" admin-interface\""));
    // Rails serves staff its admin stylesheet.
    assert!(html.contains("/assets/admin.css?v="));
    // The admin panel in place of the forum's sections.
    assert!(html.contains("<div class=\"sidebar-sections admin-panel\">"));
    assert!(html.contains("<a class=\"sidebar-sections__back-to-forum\" href=\"/\">"));
    assert!(html.contains("<span>Back to Forum</span>"));
    assert!(!html.contains("data-section-name=\"community\""));
    assert!(html.contains("<li class=\"sidebar-section-link-wrapper\" data-list-item-name=\"admin_home\"><a class=\"active sidebar-section-link sidebar-row admin-sidebar-nav-link\" data-link-name=\"admin_home\" href=\"/admin\">"));
    assert!(html.contains("data-link-name=\"admin_all_site_settings\" href=\"/admin/site_settings/category/all_results\""));
    assert!(html.contains("data-link-name=\"admin_upcoming_changes\""));
    // The other sections start collapsed, their links hidden.
    assert!(html.contains("<div class=\"sidebar-section sidebar-section-wrapper sidebar-section--collapsed\" data-section-name=\"admin-reports\">"));
    assert!(html.contains(
        "<ul class=\"sidebar-section-content\" id=\"sidebar-section-content-admin-reports\" hidden>"
    ));
    // Admins search; the filter is the moderators'.
    assert!(html.contains("class=\"sidebar-search__input\""));
    assert!(!html.contains("sidebar-filter__input"));
    // The page header.
    assert!(html.contains("<ul class=\"d-breadcrumbs\"><li class=\"d-breadcrumbs__item\"><a class=\"d-breadcrumbs__link\" href=\"/admin\">Admin</a> <span class=\"separator\">"));
    assert!(html.contains("<h1 class=\"d-page-header__title\">Dashboard</h1>"));
    assert!(html.contains("<span class=\"d-button-label\">Last 30 days</span>"));
    assert!(html.contains("data-identifier=\"db-configure\""));
    assert!(html.contains("<div class=\"admin-contents dashboard general dashboard-next\">"));
    // No Powered by Discourse in the admin (hideApplicationFooter).
    assert!(!html.contains("class=\"powered-by-discourse\""));
}

#[tokio::test]
async fn the_dashboard_draws_its_sections() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let (_, html) = Client::logged_in(st, "admin").await.page("/admin").await;
    for id in [
        "highlights",
        "reports",
        "traffic",
        "engagement",
        "search",
        "system",
    ] {
        assert!(
            html.contains(&format!(
                "<section class=\"db-section --{id}\" data-section-id=\"{id}\">"
            )),
            "{id}: {html}"
        );
    }
    // The highlights' KPI tiles link to their reports for the range.
    assert!(
        html.contains(
            "<a class=\"db-kpi db-section__row-block\" aria-label=\"DAU / MAU stickiness, "
        )
    );
    assert!(html.contains("<div class=\"db-kpi__label\">New sign-ups <span aria-expanded=\"false\" class=\"fk-d-tooltip__trigger db-kpi__tooltip\""));
    // The pinned reports, loaded by admin-dashboard.js.
    assert!(html.contains("data-identifier=\"core_report:daily_engaged_users\""));
    assert!(html.contains("<a class=\"db-report__name\" href=\"/admin/reports/daily_engaged_users\">Daily Engaged Users</a>"));
    assert!(html.contains("/assets/admin-dashboard.js?v="));
    assert!(html.contains("/assets/chart.umd.min.js?v="));
    // The traffic chart's data.
    assert!(html.contains("class=\"db-section__traffic-chart-canvas admin-report-chart admin-report-stacked-chart\" data-chart="));
    // The trust level pipeline, from top to bottom.
    assert!(html.contains("<ol class=\"db-tl-pipeline__rows\"><li class=\"db-tl-pipeline__row\"><div class=\"db-tl-pipeline__label\"><span class=\"db-tl-pipeline__name\">Leader</span>"));
    // The system section's version.
    assert!(html.contains("<h3 class=\"db-section__header\">"));
    assert!(html.contains("View on GitHub"));
    // The strings admin-dashboard.js draws with.
    assert!(html.contains("<script type=\"application/json\" id=\"db-strings\">"));
    assert!(html.contains("\"admin.dashboard.reports_section.no_data\":\"No data to display\""));
}

#[tokio::test]
async fn the_range_comes_from_the_query() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (_, html) = admin.page("/admin?range=last_7_days").await;
    assert!(
        html.contains("<span class=\"d-button-label\">Last 7 days</span>"),
        "{html}"
    );
    assert!(html.contains("data-active=\"last_7_days\""));
    let (_, html) = admin
        .page("/admin?range=custom&start_date=2026-01-02&end_date=2026-02-03")
        .await;
    assert!(
        html.contains("<span class=\"d-button-label\">Jan 2, 2026 – Feb 3, 2026</span>"),
        "{html}"
    );
    assert!(html.contains("data-from=\"2026-01-02\" data-to=\"2026-02-03\""));
}

#[tokio::test]
async fn moderators_get_the_dashboard_page_but_not_its_json() {
    let db = TestDb::new().await;
    sqlx::query("UPDATE users SET moderator = true WHERE username = 'user1'")
        .execute(&db.pool)
        .await
        .unwrap();
    let st = admin_state(&db).await;
    // AdminController is admin only, but check_xhr answers the page load
    // with the app before ensure_admin runs. The panel's moderator links
    // and filter are covered by admin_view's unit tests.
    let mut moderator = Client::logged_in(st, "user1").await;
    let (status, html) = moderator.page("/admin").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("dashboard general dashboard-next"));
    let (status, body) = moderator.send(Method::GET, "/admin", "", true).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("\"error_type\":\"invalid_access\""), "{body}");
}

#[tokio::test]
async fn moderators_get_the_app_for_admin_only_pages() {
    let db = TestDb::new().await;
    sqlx::query("UPDATE users SET moderator = true WHERE username = 'user1'")
        .execute(&db.pool)
        .await
        .unwrap();
    let st = admin_state(&db).await;
    let mut moderator = Client::logged_in(st.clone(), "user1").await;
    // StaffConstraint, then Admin::AdminController's ensure_admin: the page
    // load is check_xhr's app, whose client shows the forbidden exception.
    for path in [
        "/admin/config/site-admin",
        "/admin/config/login-and-authentication/discourseconnect",
    ] {
        let (status, html) = moderator.page(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(
            html.contains("<div class=\"error-page\">"),
            "{path}: {html}"
        );
        assert!(!html.contains("admin-site-settings"), "{path}");
    }
    // Its JSON keeps the InvalidAccess.
    let (status, body) = moderator
        .send(Method::GET, "/admin/config/site-admin.json", "", true)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("\"error_type\":\"invalid_access\""), "{body}");
    // AdminConstraint: no route for a moderator, page or not.
    let (status, _) = moderator.page("/admin/site_settings").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // StaffConstraint: no route for anyone else.
    let mut member = Client::logged_in(st.clone(), "user2").await;
    let (status, _) = member.page("/admin/config/site-admin").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = Client::anonymous(st).page("/admin/config/site-admin").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// How Rails routes a moderator to an admin route: AdminConstraint never
/// matches (404, page or not); StaffConstraint, then an admin-only
/// controller's ensure_admin, answers the page load with the app and the
/// JSON with InvalidAccess.
#[derive(Clone, Copy, Debug)]
enum Moderator {
    NoRoute,
    InvalidAccess,
}

#[tokio::test]
async fn moderators_meet_admin_routes_as_rails_routes_them() {
    use Moderator::*;
    let db = TestDb::new().await;
    sqlx::query("UPDATE users SET moderator = true WHERE username = 'user1'")
        .execute(&db.pool)
        .await
        .unwrap();
    let st = admin_state(&db).await;
    let mut moderator = Client::logged_in(st.clone(), "user1").await;
    let routes = [
        // No AdminConstraint, unlike the emoji index.
        (Method::GET, "/admin/config/emoji/new", InvalidAccess),
        (Method::GET, "/admin/config/emoji/settings", InvalidAccess),
        (Method::GET, "/admin/config/emoji/import", InvalidAccess),
        // Admin::SiteSettingsController behind StaffConstraint.
        (Method::GET, "/admin/groups/settings", InvalidAccess),
        (Method::GET, "/admin/users/settings", InvalidAccess),
        // chat's webhooks: StaffConstraint, Admin::AdminController.
        (Method::GET, "/admin/plugins/chat/hooks", InvalidAccess),
        (Method::GET, "/admin/plugins/chat/hooks/new", InvalidAccess),
        (
            Method::GET,
            "/admin/plugins/chat/hooks/1/edit",
            InvalidAccess,
        ),
        (Method::POST, "/admin/plugins/chat/hooks", InvalidAccess),
        (Method::PUT, "/admin/plugins/chat/hooks/1", InvalidAccess),
        (Method::DELETE, "/admin/plugins/chat/hooks/1", InvalidAccess),
        (Method::POST, "/chat/admin/export/messages", InvalidAccess),
        // gamification's leaderboard behind StaffConstraint: ensure_admin,
        // then requires_plugin (the plugin is off here).
        (
            Method::GET,
            "/admin/plugins/discourse-gamification/leaderboards/1",
            InvalidAccess,
        ),
        // Admin::AdminController's ensure_admin before the service's
        // contract.
        (
            Method::PUT,
            "/admin/config/upcoming-changes/groups",
            InvalidAccess,
        ),
        (
            Method::PUT,
            "/admin/config/upcoming-changes/toggle",
            InvalidAccess,
        ),
        (Method::POST, "/admin/customize/reseed", NoRoute),
    ];
    for (method, path, outcome) in routes {
        if method == Method::GET {
            let (status, html) = moderator.page(path).await;
            match outcome {
                NoRoute => assert_eq!(status, StatusCode::NOT_FOUND, "{path}"),
                InvalidAccess => {
                    assert_eq!(status, StatusCode::OK, "{path}");
                    assert!(
                        html.contains("<div class=\"error-page\">"),
                        "{path}: {html}"
                    );
                }
            }
        }
        let (status, body) = moderator.send(method.clone(), path, "", true).await;
        match outcome {
            NoRoute => assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}"),
            InvalidAccess => {
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
                assert!(
                    body.contains("\"error_type\":\"invalid_access\""),
                    "{method} {path}: {body}"
                );
            }
        }
    }
    // check_xhr boots the app before requires_plugin, and the leaderboards
    // route's model is empty for a moderator: their page, plugin off or on.
    let (status, html) = moderator
        .page("/admin/plugins/discourse-gamification/leaderboards")
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    // Core's plugins/:plugin_id answers /admin/plugins/gamification first.
    let (status, body) = moderator
        .send(Method::GET, "/admin/plugins/gamification.json", "", true)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("\"id\":\"discourse-gamification\""), "{body}");
    // Rails names the export's StaffConstraint inside its defaults, so no
    // constraint applies: ensure_admin refuses a member too, and
    // requires_login anyone else.
    let mut member = Client::logged_in(st.clone(), "user2").await;
    let (status, body) = member
        .send(Method::POST, "/chat/admin/export/messages", "", true)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("\"error_type\":\"invalid_access\""), "{body}");
    let (status, body) = Client::anonymous(st)
        .send(Method::POST, "/chat/admin/export/messages", "", true)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("\"error_type\":\"not_logged_in\""), "{body}");
    // The webhooks stay not found for anyone off staff.
    let (status, _) = member
        .send(Method::GET, "/admin/plugins/chat/hooks", "", true)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_mobile_view_puts_the_panel_in_the_header_menu() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    admin.mobile = true;
    let (_, html) = admin.page("/admin").await;
    assert!(
        html.contains(
            "<template id=\"hamburger-dropdown\"><div class=\"hamburger-dropdown-wrapper\">"
        ),
        "{html}"
    );
    assert!(html.contains(
        "<div class=\"sidebar-hamburger-dropdown\"><div class=\"sidebar-sections admin-panel\">"
    ));
    assert!(!html.contains("id=\"d-sidebar\""));
    // CardContainer's cloak is always there in the mobile view.
    assert!(html.contains("<div class=\"card-cloak\"></div>"));
    // The main container goes without its outlet's wrapper here.
    assert!(html.contains(
        "<div class=\"container\" id=\"main-container\"><div class=\"global-notice\"></div></div>"
    ));
}

/// discourse-solved in use: General takes accepted answers and the
/// replies-and-posters topic is solved.
async fn solve_a_topic(db: &TestDb) {
    for sql in [
        "INSERT INTO category_custom_fields (category_id, name, value, created_at, updated_at) \
         VALUES (4, 'enable_accepted_answers', 'true', now(), now())",
        "INSERT INTO discourse_solved_solved_topics (id, topic_id, answer_post_id, accepter_user_id, created_at, updated_at) \
         VALUES (9901, 35, 37, 2, now() - interval '2 days', now() - interval '2 days')",
        "INSERT INTO discourse_solved_topic_answers (solved_topic_id, answer_post_id, accepter_user_id, created_at, updated_at) \
         VALUES (9901, 37, 2, now() - interval '2 days', now() - interval '2 days')",
    ] {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
    }
}

#[tokio::test]
async fn the_dashboard_draws_solved_support_section() {
    let db = TestDb::new().await;
    solve_a_topic(&db).await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    for mobile in [false, true] {
        admin.mobile = mobile;
        let (status, html) = admin.page("/admin").await;
        assert_eq!(status, StatusCode::OK, "{html}");
        assert!(html.contains(
            "<section class=\"db-section --support\" data-section-id=\"support\"><div class=\"db-section__header-row\"><h2 class=\"db-section__header\">Support</h2></div>"
        ));
        // The resolution rate links to accepted_solutions for the period.
        assert!(html.contains("<a href=\"/admin/reports/accepted_solutions?end_date&#x3D;"));
        assert!(html.contains("<h3 class=\"db-section__row-block-title\">Topic outcomes</h3>"));
        assert!(html.contains("class=\"db-support-outcomes__label\" href=\"/filter?q=status%3Asolved%20created-after%3A"));
        assert!(html.contains("%20%3Dcategory%3Ageneral\">Resolved</a>"));
        assert!(html.contains("<span class=\"db-support-response__label\">&lt; 1 hour</span>"));
        assert!(
            html.contains("<h3 class=\"db-section__row-block-title\">Who&#x27;s answering?</h3>")
        );
        // One support category: no filter.
        assert!(!html.contains("db-support__filter"));
        // In the configure menu, last.
        assert!(html.contains(
            "<li class=\"db-configure__row\" data-section-id=\"support\" draggable=\"true\">"
        ));
    }
    // A second support category brings the filter.
    sqlx::query(
        "INSERT INTO category_custom_fields (category_id, name, value, created_at, updated_at) \
         VALUES (2, 'enable_accepted_answers', 'true', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    admin.mobile = false;
    let (_, html) = admin.page("/admin").await;
    assert!(html.contains("<div class=\"db-support__filter\"><details class=\"select-kit multi-select multiple-categories-selector\">"));
    assert!(html.contains("<span class=\"formatted-selection\">All categories</span>"));
}

#[tokio::test]
async fn the_accepted_solutions_report_lists_solved_topics() {
    let db = TestDb::new().await;
    solve_a_topic(&db).await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin.page("/admin/reports/accepted_solutions").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains(
        "<section class=\"admin-report-related-items solved-admin-report-related-items\"><h2>Solved topics</h2>"
    ), "{html}");
    assert!(html.contains(
        "<a class=\"solved-admin-report-related-items__topic-link\" href=\"/t/parity-fixture-replies-and-posters/35\">Parity fixture: replies and posters</a>"
    ));
    assert!(html.contains("<span class=\"admin-report-related-items__username\">user2</span>"));
    // The category as the report gives it: unlinked and square.
    assert!(html.contains(
        "<span data-category-id=\"4\" data-drop-close=\"true\" class=\"badge-category --style-square\"><span class=\"badge-category__name\">General</span></span>"
    ));
    // What the table's per-day summaries are titled with.
    assert!(html.contains("\"admin.reports.related_items.table_summary.solved_topics_title\":\"Solved topics on %{date}\""));
}

/// The redesigned dashboard is the only one (Discourse 58f631dfb0b), and
/// dashboard_improvements is permanent: an admin's stored opt-out is
/// ignored.
#[tokio::test]
async fn the_dashboard_ignores_a_stored_opt_out() {
    let db = TestDb::new().await;
    set_setting(&db.pool, "dashboard_improvements", BOOL, "f").await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let (status, html) = Client::logged_in(st, "admin").await.page("/admin").await;
    assert_eq!(status, StatusCode::OK, "{html}");
}

/// adminUsers.index and adminUsersList.index transitionTo the active list:
/// Rails answers the page load 200 with the app, so /admin/users(/list)
/// draws the active list and admin-users.js moves the address.
#[tokio::test]
async fn the_users_index_draws_the_active_list() {
    let db = TestDb::new().await;
    sqlx::query("UPDATE users SET moderator = true WHERE username = 'user1'")
        .execute(&db.pool)
        .await
        .unwrap();
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let mut moderator = Client::logged_in(st.clone(), "user1").await;
    for path in ["/admin/users", "/admin/users/list"] {
        for client in [&mut admin, &mut moderator] {
            let (status, html) = client.page(path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(
                html.contains("<div class=\"admin-contents admin-users admin-users-list\">"),
                "{path}: {html}"
            );
            assert!(html.contains("<li class=\"active admin-users-tabs__active\"><a class=\"active\" href=\"/admin/users/list/active\">Active</a></li>"), "{path}");
            assert!(html.contains("admin-users.js"), "{path}");
        }
    }
    // StaffConstraint: no route for a member.
    let mut member = Client::logged_in(st, "user2").await;
    let (status, _) = member.page("/admin/users").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The JSON stays the index's.
    for path in ["/admin/users", "/admin/users/list/active"] {
        let (status, body) = admin.send(Method::GET, path, "", true).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(body.starts_with("[{\"id\":"), "{path}: {body}");
    }
}

/// The member routes badges, leader_requirements and tl3_requirements are
/// empty actions: 204 as JSON. users/:id/:username(.json) is users#show,
/// and users/bots/username_suggestion is bot_username_suggestion for an
/// admin, users#show (no such user, 404) for a moderator.
#[tokio::test]
async fn the_admin_user_routes_as_json() {
    let db = TestDb::new().await;
    sqlx::query("UPDATE users SET moderator = true WHERE username = 'user1'")
        .execute(&db.pool)
        .await
        .unwrap();
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let mut moderator = Client::logged_in(st.clone(), "user1").await;
    let mut member = Client::logged_in(st, "user2").await;
    for action in ["badges", "leader_requirements", "tl3_requirements"] {
        for path in [
            format!("/admin/users/2/{action}.json"),
            format!("/admin/users/2/{action}"),
            format!("/admin/users/999999/{action}.json"),
        ] {
            for client in [&mut admin, &mut moderator] {
                let (status, body) = client.send(Method::GET, &path, "", true).await;
                assert_eq!(status, StatusCode::NO_CONTENT, "{path}");
                assert_eq!(body, "", "{path}");
            }
            let (status, _) = member.send(Method::GET, &path, "", true).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
        // The page load is still the app.
        let (status, html) = moderator.page(&format!("/admin/users/2/{action}")).await;
        assert_eq!(status, StatusCode::OK, "{action}");
        assert!(html.contains("<html"), "{action}");
    }
    for path in ["/admin/users/2/user0.json", "/admin/users/2/user0"] {
        let (status, body) = moderator.send(Method::GET, path, "", true).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(body.starts_with("{\"id\":2,"), "{path}: {body}");
    }
    let path = "/admin/users/bots/username_suggestion.json?name=Helper%20Bot";
    let (status, body) = moderator.send(Method::GET, path, "", true).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("\"error_type\":\"not_found\""), "{body}");
    let (status, body) = admin.send(Method::GET, path, "", true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "{\"username\":\"Helper_Bot\"}");
    let (status, body) = admin
        .send(
            Method::GET,
            "/admin/users/bots/username_suggestion.json",
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body.contains("param is missing or the value is empty or invalid: name"),
        "{body}"
    );
}

#[tokio::test]
async fn the_users_list_page() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin.page("/admin/users/list/active").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Users - Admin - "));
    assert!(html.contains("<div class=\"admin-contents admin-users admin-users-list\">"));
    assert!(html.contains("data-link-name=\"admin_users\" href=\"/admin/users\">"));
    assert!(html.contains("<a class=\"active sidebar-section-link sidebar-row admin-sidebar-nav-link\" data-link-name=\"admin_users\""));
    // The header: its actions, description and tabs.
    assert!(html.contains("<button class=\"btn d-page-action-button btn-small btn-primary admin-users__header-export-users\" title=\"Export full user list in CSV format.\" type=\"button\"><span class=\"d-button-label\">Export</span></button>"));
    assert!(html.contains("<span class=\"d-page-header__learn-more\"><a href='https://meta.discourse.org/t/accessing-a-user-s-admin-page/311859' target='_blank'>Learn more…</a></span>"));
    assert!(html.contains("<li class=\"active admin-users-tabs__active\"><a class=\"active\" href=\"/admin/users/list/active\">Active</a></li>"));
    assert!(html.contains(
        "<li class=\"admin-users-tabs__staff\"><a href=\"/admin/users/list/staff\">Staff</a></li>"
    ));
    // The list.
    assert!(html.contains("<h2 class=\"d-page-subheader__title\">Active users</h2>"));
    assert!(html.contains("admin-users__subheader-show-emails"));
    assert!(html.contains("class=\"directory-table users-list active\" role=\"table\" style=\"grid-template-columns: minmax(min-content, 2fr) repeat(7, minmax(min-content, 1fr))\""));
    assert!(html.contains("<a href=\"/admin/users/1/admin\">admin</a>"));
    assert!(html.contains("<span class=\"svg-icon-title\" title=\"Discourse Admin\">"));
    assert!(html.contains("/assets/admin-users.js?v="));
    // rawDate titles in the viewer's zone (crate::viewer_dates); a member
    // never seen gets new Date(null)'s, the epoch, as in Ember.
    assert!(html.contains("<div class=\"directory-table__cell created\" title=\""));
    assert!(
        html.contains(
            ":MMM D, YYYY h:mm a}\"><span class=\"directory-table__label\"><span>Created</span>"
        ),
        "{html}"
    );
    assert!(html.contains(
        "<div class=\"directory-table__cell last-seen\" title=\"Jan 1, 1970 12:00 am\" data-tz-title=\"%{0:MMM D, YYYY h:mm a}\">"
    ));
    // The filter and order come from the URL.
    let (_, html) = admin
        .page("/admin/users/list/active?filter=user1&order=username&asc=true")
        .await;
    assert!(html.contains("value=\"user1\""), "{html}");
    assert!(html.contains("<a href=\"/admin/users/3/user1\">user1</a>"));
    assert!(!html.contains("<a href=\"/admin/users/1/admin\">admin</a>"));
    assert!(html.contains("aria-sort=\"ascending\" role=\"columnheader\" data-order=\"username\""));
    // Showing emails adds their column.
    let (_, html) = admin
        .page("/admin/users/list/active?show_emails=true")
        .await;
    assert!(
        html.contains("repeat(8, minmax(min-content, 1fr))"),
        "{html}"
    );
    assert!(html.contains("admin-users__subheader-hide-emails"));
}

#[tokio::test]
async fn the_users_lists_filters_and_empty_states() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (_, html) = admin.page("/admin/users/list/staff").await;
    assert!(html.contains("<select aria-label=\"Human accounts\" class=\"d-filter-controls__dropdown d-native-select\">"), "{html}");
    let (_, html) = admin.page("/admin/users/list/staff?account_type=all").await;
    assert!(html.contains("<select aria-label=\"All accounts\" class=\"d-filter-controls__dropdown --active d-native-select\">"), "{html}");
    assert!(html.contains("<a href=\"/admin/users/-1/system\">system</a>"));
    let (_, html) = admin.page("/admin/users/list/suspended").await;
    assert!(
        html.contains("<p class=\"admin-users-list__no-results\">No results found.</p>"),
        "{html}"
    );
    let (_, html) = admin
        .page("/admin/users/list/active?filter=nobody-at-all")
        .await;
    assert!(
        html.contains("<div class=\"d-filter-controls__no-results\"><p>No results found.</p>"),
        "{html}"
    );
}

#[tokio::test]
async fn a_users_admin_page() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin.page("/admin/users/3/user1").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>user1 - Users - Admin - "));
    assert!(html.contains("<div class=\"admin-contents admin-users admin-user\" data-user-id=\"3\" data-username=\"user1\">"));
    assert!(html.contains("<a class=\"btn btn-default\" href=\"/u/user1\">"));
    assert!(html.contains("<div class=\"display-row username\" data-editable=\"username\"><div class=\"field\">Username</div><div class=\"value\"><a class=\"inline-editable-field\" href=\"\"><span>user1</span></a></div>"));
    // Another member's email is revealed on request.
    assert!(html.contains("<span class=\"d-button-label\">Show</span>"));
    assert!(html.contains("<h1>Permissions</h1>"));
    assert!(html.contains("data-name=\"2: member\" data-value=\"2\""));
    assert!(html.contains("Grant Moderation"));
    assert!(
        html.contains(
            "<button class=\"btn btn-icon-text btn-danger suspend-user\" type=\"button\">"
        )
    );
    assert!(html.contains("<h1>Groups</h1>"));
    assert!(html.contains("<a href=\"/g/trust_level_0\">trust_level_0</a>"));
    assert!(html.contains("<h1>Activity</h1>"));
    assert!(html.contains("<h1>User exports</h1>"));
    assert!(html.contains("btn-impersonate"));
    assert!(html.contains(
        "<details class=\"select-kit single-select dropdown-select-box btn-user-delete\">"
    ));
    assert!(html.contains("<script type=\"application/json\" id=\"admin-user-strings\">"));
    // An admin's own page shows its email; admins can't be deleted.
    let (_, html) = admin.page("/admin/users/1/admin").await;
    assert!(
        html.contains("<a href=\"mailto:admin@example.com\">admin@example.com</a>"),
        "{html}"
    );
    assert!(html.contains("<span class=\"delete-explanation\">"));
    // Nobody by that id: Ember's not-found page in the booted app.
    let (status, html) = admin.page("/admin/users/999999/nobody").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("page-not-found"), "{html}");
}

/// templates/admin-user/badges.gjs: the grant form over the grantable
/// badges, and the grants grouped per badge, latest first.
#[tokio::test]
async fn a_users_badges_page() {
    let db = TestDb::new().await;
    for sql in [
        "INSERT INTO badges (name, badge_type_id, enabled, multiple_grant, created_at, updated_at) VALUES ('Zeta Helper', 3, true, false, now(), now())",
        "INSERT INTO badges (name, badge_type_id, enabled, multiple_grant, created_at, updated_at) VALUES ('alpha helper', 3, true, true, now(), now())",
        "INSERT INTO user_badges (badge_id, user_id, granted_at, granted_by_id, seq, created_at) VALUES (6, 3, now() - interval '3 days', 1, 0, now()), (6, 3, now() - interval '1 day', 1, 1, now())",
    ] {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
    }
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin.page("/admin/users/3/user1/badges").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>user1 - Users - Admin - "), "{html}");
    assert!(html.contains("<h2>Grant Badge</h2>"), "{html}");
    // grantableBadges: custom badges, by name; the first selected.
    let alpha = html.find("data-name=\"alpha helper\"").expect("alpha");
    let zeta = html.find("data-name=\"Zeta Helper\"").expect("zeta");
    assert!(alpha < zeta);
    assert!(
        !html.contains("data-name=\"Nice Post\" data-value"),
        "{html}"
    );
    assert!(
        html.contains("<span class=\"count\">&nbsp;(&times;2)</span>"),
        "{html}"
    );
    assert!(html.contains("class=\"btn btn-text btn-default expand-badge\""));
    assert!(html.contains("class=\"btn btn-text btn-danger revoke-badge\""));
    // The group's grants, hidden until expanded.
    assert_eq!(html.matches("data-grouped-in=\"6\" hidden").count(), 2);
    assert!(
        html.contains("<a href=\"/admin/users/1/admin\"><img"),
        "{html}"
    );
    assert!(html.contains("id=\"admin-user-badges-strings\""));
    assert!(html.contains("/assets/combo-box"), "{html}");
    // Nobody by that id.
    let (status, html) = admin.page("/admin/users/999999/nobody/badges").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("page-not-found"), "{html}");
}

/// templates/admin-user/tl3-requirements.gjs over the user's
/// tl3_requirements.
#[tokio::test]
async fn a_users_tl3_requirements_page() {
    let db = TestDb::new().await;
    sqlx::query("UPDATE users SET trust_level = 2 WHERE id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin.page("/admin/users/3/user1/tl3_requirements").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>user1 - Users - Admin - "), "{html}");
    assert!(html.contains("<a href=\"/admin/users/3/user1\">"), "{html}");
    assert!(html.contains("<a href=\"/admin/users/list/member\">Trust Level 2 Users</a>"));
    assert!(html.contains("<h2>user1 - Requirements for Trust Level 3</h2>"));
    assert!(html.contains("<p>In the last 100 days:</p>"), "{html}");
    assert!(html.contains("<th>Topics Replied To</th><td><svg"));
    assert!(html.contains("<td>0</td><td>max of 5</td>"), "{html}");
    assert!(
        html.contains("<td>0% (0 / 100 days)</td><td>50%</td>"),
        "{html}"
    );
    assert!(html.contains("qualify for trust level 3.</p>"), "{html}");
    // Nobody by that id.
    let (status, html) = admin
        .page("/admin/users/999999/nobody/tl3_requirements")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("page-not-found"), "{html}");
}

/// What static/js/penalize-user.js draws the silence and suspend modals
/// (PenalizeUser) from: the strings, the settings, the date libraries and
/// the AdminUser the page penalizes.
#[tokio::test]
async fn a_users_admin_page_carries_the_penalty_modal() {
    let db = TestDb::new().await;
    sqlx::query("UPDATE user_options SET timezone = 'Europe/Paris' WHERE user_id = 1")
        .execute(&db.pool)
        .await
        .unwrap();
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin.page("/admin/users/3/user1").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("/assets/penalize-user.js?v="), "{html}");
    let config = penalize_config(&html);
    assert_eq!(config["user"]["id"], 3);
    assert_eq!(config["user"]["username"], "user1");
    assert_eq!(config["user"]["admin"], false);
    assert_eq!(config["user"]["trust_level"], 2);
    assert!(config["user"]["next_penalty"].is_string(), "{config}");
    assert_eq!(config["user"]["penalty_counts"]["silenced"], 0);
    assert_eq!(config["timezone"], "Europe/Paris");
    // On by default under its upcoming change (Discourse bd38a9dae78).
    assert_eq!(config["settings"]["hide_suspension_reasons"], true);
    let strings = &config["strings"];
    assert_eq!(strings["admin.user.silence_modal_title"], "Silence User");
    assert_eq!(strings["admin.user.suspend_modal_title"], "Suspend User");
    assert_eq!(
        strings["admin.user.silence_duration"],
        "How long will the user be silenced for?"
    );
    assert_eq!(
        strings["admin.user.suspend_reasons.combative"],
        "Too combative"
    );
    assert_eq!(strings["time_shortcut.custom"], "Custom date and time");
    assert_eq!(strings["select_kit.filter_by"], "Filter by: %{name}");
    assert!(
        strings["admin.user.penalty_history_MF"]
            .as_str()
            .unwrap()
            .contains("{ SUSPENDED, plural,")
    );
    assert_eq!(
        strings["admin.user.other_matches.one"],
        "There is <b>%{count} other user</b> with the same IP address. Review and select the suspicious ones to penalize along with %{username}."
    );
    assert!(
        config["assets"]["pikaday"]
            .as_str()
            .unwrap()
            .starts_with("/assets/pikaday.js?v=")
    );
    // A staff member's: the modal says they can't be penalized.
    let (_, html) = admin.page("/admin/users/1/admin").await;
    assert_eq!(penalize_config(&html)["user"]["admin"], true);
}

/// The page's `#penalize-user-config` block.
fn penalize_config(html: &str) -> serde_json::Value {
    let start = html
        .find("<script type=\"application/json\" id=\"penalize-user-config\">")
        .expect("the config block");
    let rest = &html[start..];
    let json = &rest[rest.find('>').unwrap() + 1..rest.find("</script>").unwrap()];
    serde_json::from_str(json).unwrap()
}

#[tokio::test]
async fn the_site_settings_index_goes_to_required() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, location) = admin.page("/admin/site_settings").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location, "/admin/site_settings/category/required");
    // The route's query rides along.
    let (_, location) = admin.page("/admin/site_settings?filter=title").await;
    assert_eq!(
        location,
        "/admin/site_settings/category/required?filter=title"
    );
    // The JSON stays the index's.
    let (status, body) = admin
        .send(Method::GET, "/admin/site_settings", "", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("{\"site_settings\":["), "{body}");
    // AdminConstraint: only admins.
    let (status, _) = Client::logged_in(st, "user1")
        .await
        .page("/admin/site_settings/category/required")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_site_settings_category_page() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin.page("/admin/site_settings/category/required").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains("<title>All site settings - Admin - "),
        "{html}"
    );
    // The filter controls and the category nav, Required active.
    assert!(html.contains("id=\"setting-filter\""));
    assert!(html.contains("id=\"setting-filter-toggle-overridden\""));
    assert!(html.contains(
        "<a class=\"active required\" title=\"Required\" href=\"/admin/site_settings/category/required\">Required</a>"
    ));
    // Each setting's row: its form-kit control and description.
    assert!(html.contains("data-setting=\"title\""));
    assert!(html.contains(
        "<input class=\"form-kit__control-input\" id=\"setting-title\" name=\"title\" value=\"Discourse\" type=\"text\">"
    ));
    assert!(html.contains("<select class=\"form-kit__control-select d-native-select\""));
    assert!(html.contains("id=\"site-settings-strings\""));
    assert!(html.contains("/site-settings.js"));
    // The legacy editors: a simple list's values and a group list's names.
    let (_, html) = admin.page("/admin/site_settings/category/basic").await;
    assert!(
        html.contains("<div class=\"simple-list value-list\">"),
        "{html}"
    );
    assert!(html.contains("title=\"latest\" value=\"latest\""));
    assert!(html.contains("class=\"select-kit single-select combobox combo-box add-value-input\""));
    let (_, html) = admin.page("/admin/site_settings/category/posting").await;
    assert!(html.contains("<span class=\"formatted-selection\">admins, moderators</span>"));
    // Not ported yet, said in place.
    let (_, html) = admin
        .page("/admin/site_settings/category/all_results?filter=moderator_guide_topic")
        .await;
    assert!(
        html.contains("Not ported yet: the topic setting editor."),
        "{html}"
    );
}

#[tokio::test]
async fn the_site_settings_filters() {
    let db = TestDb::new().await;
    set_setting(&db.pool, "short_site_description", 1, "A test forum").await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin
        .page("/admin/site_settings/category/all_results?filter=contact")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("data-setting=\"contact_email\""));
    assert!(!html.contains("data-setting=\"title\""));
    assert!(html.contains("value=\"contact\""));
    // A category without a match goes to All.
    let (status, location) = admin
        .page("/admin/site_settings/category/posting?filter=contact_email")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location,
        "/admin/site_settings/category/all_results?filter=contact_email"
    );
    // Only the overridden ones, with their undo button.
    let (_, html) = admin
        .page("/admin/site_settings/category/all_results?onlyOverridden=true")
        .await;
    assert!(
        html.contains("data-setting=\"short_site_description\""),
        "{html}"
    );
    assert!(!html.contains("data-setting=\"title\""));
    assert!(html.contains("setting-controls__undo"));
}

#[tokio::test]
async fn the_admin_groups_pages() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let (status, html) = admin.page("/admin/groups").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Groups - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-groups\">"));
    assert!(html.contains(
        "<li class=\"active admin-groups-tabs__index\"><a class=\"active\" href=\"/admin/groups\">Groups</a></li>"
    ));
    assert!(html.contains("<section class=\"container groups-index\">"));
    assert!(html.contains("data-group-name=\"admins\""));
    assert!(html.contains("/groups.js"));
    // The index's JSON is empty.
    let (status, body) = admin
        .send(Method::GET, "/admin/groups.json", "", true)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());
    // The settings tab: the groups category's settings.
    let (status, html) = admin.page("/admin/groups/settings").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Settings - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-groups settings\">"));
    assert!(html.contains(
        "<div class=\"content-body admin-config-area__settings admin-detail pull-left\">"
    ));
    assert!(html.contains("data-setting=\"enable_group_directory\""));
    assert!(!html.contains("data-setting=\"title\""));
    assert!(html.contains("<a class=\"d-breadcrumbs__link\" href=\"/admin/groups/settings\">"));
    // Not for members.
    let (status, _) = Client::logged_in(st, "user1")
        .await
        .page("/admin/groups")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_users_settings_tab() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin.page("/admin/users/settings").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-users settings\">"));
    assert!(html.contains(
        "<li class=\"active admin-users-tabs__settings\"><a class=\"active\" href=\"/admin/users/settings\">Settings</a></li>"
    ));
    // The users area's settings, whatever their category.
    assert!(html.contains("data-setting=\"min_username_length\""));
    assert!(html.contains("data-setting=\"enable_user_tips\""));
    let (_, html) = admin.page("/admin/users/settings?filter=username").await;
    assert!(html.contains("data-setting=\"min_username_length\""));
    assert!(!html.contains("data-setting=\"enable_user_tips\""));
}

#[tokio::test]
async fn the_config_areas_settings_json() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, body) = admin
        .send(
            Method::GET,
            "/admin/config/site_settings.json?filter_area=flags",
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let names: Vec<&str> = json["site_settings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["setting"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"flag_post_allowed_groups"), "{names:?}");
    assert!(!names.contains(&"title"));
    let (status, _) = admin
        .send(Method::GET, "/admin/config/site_settings.json", "", true)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_reports_index() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin.page("/admin/reports?filter=sign").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<title>Reports - Admin - "), "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-reports\">"));
    assert!(html.contains("<h2 class=\"admin-reports-group__title\">Engagement</h2>"));
    assert!(html.contains("href=\"/admin/reports/signups\""));
    // Every report is listed: Discourse 58f631dfb0b dropped
    // dashboard_hidden_reports.
    assert!(html.contains("href=\"/admin/reports/visits\""));
    // The URL's filter fills the input; the group menu lists the groups.
    assert!(html.contains("value=\"sign\" placeholder=\"Filter reports...\""));
    assert!(html.contains("<option class=\"d-native-select__option\" value=\"traffic\">"));
    assert!(html.contains("/admin-reports.js"));
    // admin-reports.js filters this page only: AdminReports' controls,
    // inside the index template's full-width area.
    assert!(html.contains(
        "<div class=\"admin-config-area__full-width\"><div class=\"d-filter-controls\">"
    ));
    // The JSON stays the list.
    let (status, body) = admin.send(Method::GET, "/admin/reports", "", true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("{\"reports\":["), "{body}");
}

#[tokio::test]
async fn the_report_page() {
    let db = TestDb::new().await;
    sqlx::query("UPDATE users SET created_at = '2026-01-10 12:00:00' WHERE username = 'user1'")
        .execute(&db.pool)
        .await
        .unwrap();
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    // A chart: the chrome, the groupings, the dates, the group filter,
    // the modes; the related users below; the report for the script.
    let (status, html) = admin
        .page("/admin/reports/signups?start_date=2026-01-01&end_date=2026-01-31")
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-reports\">"));
    assert!(
        html.contains(
            "<a class=\"active btn btn-transparent back-button\" href=\"/admin/reports\">"
        ),
        "{html}"
    );
    assert!(html.contains("<div class=\"admin-report is-enabled signups\">"));
    assert!(html.contains("<a class=\"d-page-subheader__title-link\" href=\"/admin/reports/signups?start_date&#x3D;2026-01-01&amp;end_date&#x3D;2026-01-31\">Signups</a>"), "{html}");
    assert!(html.contains("name=\"chart-grouping-signups\" type=\"radio\" value=\"weekly\""));
    assert!(html.contains("type=\"date\" value=\"2026-01-01\""));
    assert!(html.contains(
        "<div class=\"chart__filter --group\"><div class=\"input\"><div class=\"group-filter\">"
    ));
    assert!(html.contains("mode-btn chart btn-primary\""));
    assert!(
        html.contains("<section class=\"admin-report-related-items\">"),
        "{html}"
    );
    assert!(html.contains("admin-report-related-items__username\">user1</span>"));
    assert!(html.contains("id=\"admin-report-data\""));
    assert!(html.contains("/admin-report-charts.js") && html.contains("/admin-report.js"));
    // The show template has none of the index's filter controls, which
    // admin-reports.js (kept across a page swap from the index) looks for.
    assert!(!html.contains("admin-config-area__full-width"));
    assert!(!html.contains("d-filter-controls"));
    // A table carries no groupings; its mode is the script's to draw.
    let (_, html) = admin
        .page("/admin/reports/signups?mode=table&start_date=2026-01-01&end_date=2026-01-31")
        .await;
    assert!(!html.contains("chart-groupings"));
    assert!(!html.contains("admin-report-related-items\""));
    assert!(html.contains("mode-btn table btn-primary\""));
    // No data: the alert with the report's link.
    let (_, html) = admin
        .page("/admin/reports/signups?start_date=2020-01-01&end_date=2020-01-31")
        .await;
    assert!(
        html.contains("<div class=\"alert alert-info report-alert no-data\">"),
        "{html}"
    );
    // A filter the URL carries is the filter's selection.
    let (_, html) = admin
        .page("/admin/reports/signups?filters=%7B%22group%22%3A1%7D")
        .await;
    assert!(
        html.contains("combo-box has-selection\" data-filter=\"group\""),
        "{html}"
    );
    // A report that doesn't exist: no header or filtering.
    let (status, html) = admin.page("/admin/reports/nonexistent_xyz").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<div class=\"alert alert-error report-alert not-found\">"));
    assert!(!html.contains("chart__actions"));
    // No report is hidden since Discourse 58f631dfb0b dropped
    // dashboard_hidden_reports.
    let (_, html) = admin.page("/admin/reports/visits").await;
    assert!(
        html.contains("<div class=\"admin-report is-enabled visits\"><div class=\"conditional-loading-section\">"),
        "{html}"
    );
    // From the dashboard, the way back is the dashboard.
    let (_, html) = admin
        .page_with_header(
            "/admin/reports/signups",
            "hx-current-url",
            "http://localhost/admin?period=weekly",
        )
        .await;
    assert!(
        html.contains(
            "<a class=\"btn btn-transparent back-button\" href=\"/admin?period&#x3D;weekly\">"
        ),
        "{html}"
    );
    assert!(html.contains("Back to dashboard"));
    // The JSON stays the report.
    let (status, body) = admin
        .send(Method::GET, "/admin/reports/signups", "", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("{\"report\":{"), "{body}");
}

#[tokio::test]
async fn the_search_log_term_page() {
    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO search_logs (term, ip_address, search_type, created_at) VALUES \
         ('fixture', '10.0.0.1', 1, now() - interval '2 days'), \
         ('fixture', '10.0.0.2', 2, now() - interval '2 days'), \
         ('fixture', '10.0.0.3', 1, now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin
        .page("/admin/logs/search_logs/term?term=fixture&period=weekly")
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-logs admin-search-logs\">"));
    assert!(
        html.contains("<h2><a href=\"/search?q=fixture\">fixture</a></h2>"),
        "{html}"
    );
    // The term page's menu has click-through only; the index's has not.
    assert!(html.contains("click_through_only"));
    assert!(html.contains("<h2> Header search results </h2>"), "{html}");
    // The chart: every day of the week, the searches on theirs.
    let start = html.find("data-chart=\"").unwrap() + 12;
    let end = start + html[start..].find('"').unwrap();
    let chart: serde_json::Value =
        serde_json::from_str(&html[start..end].replace("&quot;", "\"")).unwrap();
    let values = chart["values"].as_array().unwrap();
    assert_eq!(values.len(), chart["labels"].as_array().unwrap().len());
    assert_eq!(
        values.iter().map(|v| v.as_i64().unwrap()).sum::<i64>(),
        3,
        "{chart}"
    );
    assert!(values.len() >= 7, "{chart}");
    assert!(html.contains("/chart.umd.min.js"));
    // The header search's results.
    assert!(html.contains("<div class=\"fps-result\">"), "{html}");
    assert!(html.contains("href=\"/t/parity-fixture-replies-and-posters/35\""));
    // The search type filters the chart; the JSON stays as it was.
    let (_, html) = admin
        .page("/admin/logs/search_logs/term?term=fixture&period=weekly&searchType=full_page")
        .await;
    assert!(html.contains("&quot;values&quot;:["), "{html}");
    let (status, body) = admin
        .send(
            Method::GET,
            "/admin/logs/search_logs/term?term=fixture&period=weekly&search_type=full_page",
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let total: i64 = json["term"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["y"].as_i64().unwrap())
        .sum();
    assert_eq!(total, 1, "{body}");
}

#[tokio::test]
async fn the_logs_pages() {
    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO screened_ip_addresses (ip_address, action_type, match_count, created_at, updated_at) VALUES ('10.1.0.0/16', 2, 3, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    // adminLogs.index transitionTo's the staff action logs: /admin/logs
    // draws them with 200 and admin-logs.js moves the address.
    let (status, html) = admin.page("/admin/logs").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains("<div class=\"admin-contents admin-logs staff-action-logs\">"),
        "{html}"
    );
    assert!(html.contains("admin-logs.js"));
    let (status, html) = admin.page("/admin/logs/staff_action_logs").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-logs staff-action-logs\">"));
    assert!(html.contains("<li class=\"active\"><a class=\"active\" href=\"/admin/logs/staff_action_logs\">Logs &amp; screening</a></li>"), "{html}");
    assert!(html.contains("id=\"staff-action-logs-action-filter\""));
    assert!(html.contains("<a data-auto-route=\"true\" href=\"/logs\">"));
    // A filter shows as its button, with Show everything.
    let (_, html) = admin
        .page("/admin/logs/staff_action_logs?filters=%7B%22subject%22%3A%22title%22%7D")
        .await;
    assert!(html.contains("clear-filters"), "{html}");
    assert!(html.contains("data-clear-filter=\"subject\""));
    let (status, html) = admin.page("/admin/logs/screened_ip_addresses").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<strong>10.1.0.0/16</strong>"), "{html}");
    assert!(html.contains("screened-ip-address-form inline-form"));
    for path in [
        "/admin/logs/screened_emails",
        "/admin/logs/screened_urls",
        "/admin/logs/search_logs",
    ] {
        let (status, html) = admin.page(path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {html}");
        assert!(html.contains("/admin-logs.js"), "{path}");
        // Their JSON stays as it was.
        let (status, body) = admin.send(Method::GET, path, "", true).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(body.starts_with('['), "{path}: {body}");
    }
}

#[tokio::test]
async fn the_email_logs_pages() {
    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO email_logs (to_address, email_type, user_id, created_at, updated_at) VALUES ('user1@example.com', 'digest', 3, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let (status, html) = admin.page("/admin/email-logs").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<div class=\"admin-contents admin-email-logs sent\">"));
    assert!(html.contains("<li class=\"active\"><a class=\"active\" href=\"/admin/email-logs\">"));
    assert!(
        html.contains("<a href=\"mailto:user1@example.com\" title=\"TO\">user1@example.com</a>"),
        "{html}"
    );
    assert!(html.contains("data-filter=\"reply_key\""));
    // The sent tab's own path serves only its JSON.
    let (status, _) = admin.page("/admin/email-logs/sent").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = admin
        .send(Method::GET, "/admin/email-logs/sent", "", true)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with('['), "{body}");
    for (path, class) in [
        ("/admin/email-logs/skipped", "skipped"),
        ("/admin/email-logs/bounced", "bounced"),
        ("/admin/email-logs/received", "received"),
        ("/admin/email-logs/rejected", "rejected"),
    ] {
        let (status, html) = admin.page(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(
            html.contains(&format!("admin-contents admin-email-logs {class}")),
            "{path}"
        );
        assert!(
            html.contains("<table class=\"table email-list\">"),
            "{path}"
        );
    }
}

/// The list settings through PUT /admin/site_settings/:id as Rails saves
/// them: the value stored (mandatory values kept, disallowed groups
/// dropped), the staff log with the value as given, the client setting
/// published with the getter's value only when the stored value changed,
/// the refresh asked for by `refresh: true`, Rails' refusals, and the types
/// still not ported refused.
#[tokio::test]
async fn list_settings_save_log_and_publish() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st.clone(), "admin").await;
    let stored = |name: &'static str| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT value FROM site_settings WHERE name = $1",
            )
            .bind(name)
            .fetch_optional(&pool)
            .await
            .unwrap()
            .flatten()
        }
    };
    let logs = |name: &'static str| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_as::<_, (Option<String>, Option<String>)>(
                "SELECT previous_value, new_value FROM user_histories \
                 WHERE action = 3 AND subject = $1 ORDER BY id",
            )
            .bind(name)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let from = st.bus.now().await.unwrap();

    // A file types list: client and refresh.
    let (status, body) = admin
        .send(
            Method::PUT,
            "/admin/site_settings/authorized_extensions",
            "authorized_extensions=jpg%7Cpng%7Cmp4",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        stored("authorized_extensions").await.as_deref(),
        Some("jpg|png|mp4")
    );
    assert_eq!(
        logs("authorized_extensions").await,
        vec![(
            Some("jpg|jpeg|png|gif|heic|heif|webp|avif|svg|jxl".to_string()),
            Some("jpg|png|mp4".to_string())
        )]
    );

    // A group list: the mandatory groups kept in front, the disallowed
    // one dropped, the value as given in the log.
    let (status, body) = admin
        .send(
            Method::PUT,
            "/admin/site_settings/tag_topic_allowed_groups.json",
            "tag_topic_allowed_groups=4%7C11",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        stored("tag_topic_allowed_groups").await.as_deref(),
        Some("1|2|11")
    );
    // The same stored value again: logged, not published.
    let (status, _) = admin
        .send(
            Method::PUT,
            "/admin/site_settings/tag_topic_allowed_groups.json",
            "tag_topic_allowed_groups=11",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        logs("tag_topic_allowed_groups").await,
        vec![
            (Some("1|2|10".to_string()), Some("4|11".to_string())),
            (Some("1|2|11".to_string()), Some("11".to_string())),
        ]
    );

    let messages =
        common::bus_messages(&st, from, &["/client_settings", "/global/asset-version"]).await;
    let seen: Vec<(String, serde_json::Value)> = messages
        .iter()
        .map(|m| (m.channel.clone(), m.data.clone()))
        .collect();
    let client = |name: &str, value: &str| {
        (
            "/client_settings".to_string(),
            serde_json::json!({ "name": name, "value": value, "scoped_to": null }),
        )
    };
    let refresh = (
        "/global/asset-version".to_string(),
        serde_json::json!("clobber"),
    );
    assert_eq!(
        seen,
        vec![
            client("authorized_extensions", "jpg|png|mp4"),
            refresh.clone(),
            client("tag_topic_allowed_groups", "1|2|11"),
            refresh.clone(),
            refresh,
        ],
        "{messages:?}"
    );

    // Rails' refusals: a choice the list lacks, a validator's message.
    let (status, body) = admin
        .send(
            Method::PUT,
            "/admin/site_settings/share_links",
            "share_links=twitter%7Cmyspace",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body, r#"{"errors":["'myspace' is an invalid choice."]}"#);
    let (status, body) = admin
        .send(
            Method::PUT,
            "/admin/site_settings/blocked_email_domains",
            "blocked_email_domains=*.example.org",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body,
        r#"{"errors":["blocked_email_domains: Must not include * or ? characters."]}"#
    );
    let (status, body) = admin
        .send(
            Method::PUT,
            "/admin/site_settings/anonymous_posting_allowed_groups",
            "anonymous_posting_allowed_groups=",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body,
        r#"{"errors":["anonymous_posting_allowed_groups: You must specify at least one group for this setting."]}"#
    );

    // Still refused: an uploaded image list, a list of an enum class.
    for (name, value) in [
        ("selectable_avatars", ""),
        ("content_localization_supported_locales", "en"),
    ] {
        let (status, _) = admin
            .send(
                Method::PUT,
                &format!("/admin/site_settings/{name}"),
                &format!("{name}={value}"),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{name}");
    }
}

/// The list settings' editors carry what site-settings.js opens them with:
/// ListSetting's content, allowAny and mandatory values, ValueList's
/// delimiter and choices, the category list's categories and the tag
/// list's search.
#[tokio::test]
async fn list_setting_editors_carry_their_content() {
    let db = TestDb::new().await;
    let st = admin_state(&db).await;
    let mut admin = Client::logged_in(st, "admin").await;
    let page =
        |filter: &'static str| format!("/admin/site_settings/category/all_results?filter={filter}");

    let (_, html) = admin.page(&page("authorized_extensions")).await;
    assert!(
        html.contains("data-list-value=\"jpg|jpeg|png|gif|heic|heif|webp|avif|svg|jxl\""),
        "{html}"
    );
    assert!(html.contains("data-allow-any=\"true\""));
    assert!(html.contains("data-placeholder=\"Search or create…\""));

    let (_, html) = admin.page(&page("tag_topic_allowed_groups")).await;
    assert!(html.contains("data-mandatory=\"1|2\""), "{html}");
    assert!(html.contains("data-allow-any=\"false\""));
    assert!(
        html.contains("{&quot;id&quot;:&quot;11&quot;,&quot;name&quot;:&quot;trust_level_1&quot;}")
    );
    // The disallowed group is not offered.
    assert!(!html.contains("&quot;id&quot;:&quot;4&quot;"));

    let (_, html) = admin.page(&page("blocked_onebox_domains")).await;
    assert!(html.contains("data-refuse=\"?*\""), "{html}");

    let (_, html) = admin.page(&page("allowed_link_domains")).await;
    assert!(
        html.contains("<div class=\"value-list\" data-delimiter=\"|\" data-choices=\"[]\""),
        "{html}"
    );
    let (_, html) = admin.page(&page("default_avatars")).await;
    assert!(
        html.contains("<div class=\"value-list\" data-delimiter=\"&#10;\""),
        "{html}"
    );

    let (_, html) = admin.page(&page("digest_suppress_categories")).await;
    assert!(
        html.contains("class=\"select-kit multi-select category-selector\""),
        "{html}"
    );
    // The seed has no Uncategorized category since Discourse a9f8c119c71.
    assert!(html.contains("&quot;name&quot;:&quot;General&quot;"));

    let (_, html) = admin.page(&page("digest_suppress_tags")).await;
    assert!(
        html.contains("class=\"select-kit multi-select tag-chooser\""),
        "{html}"
    );
    assert!(html.contains("data-tag-search=\""));
    assert!(html.contains("data-placeholder=\"Optional tags…\""));
}
