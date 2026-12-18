//! The admin email pages as HTML (crate::admin::email_view): what each
//! tab's route loads, drawn in the admin shell. The JSON stays with
//! crate::admin::routes::email and crate::admin::routes::email_templates.

use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use serde_json::json;

use crate::admin::email_view::{self as view, Tab};
use crate::{AppError, AppState};

/// The page for the tab: the route's model, then the header and the
/// outlet. Every tab is titled Email settings, the settings tab twice
/// (its route's titleToken and the parent's).
pub(crate) async fn page(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    headers: &HeaderMap,
    uri: &Uri,
    tab: Tab,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let shell =
        super::pages::Shell::load(&mut conn, state, guardian, headers, "admin_server_setup")
            .await?;
    let cx = shell.cx(state);
    let mut script = "admin-email.js";
    let content = match tab {
        Tab::Settings => {
            script = "site-settings.js";
            view::settings(
                &super::advanced::area_settings(
                    &mut conn,
                    state,
                    &shell,
                    uri,
                    json!({ "filter_area": "email" }),
                )
                .await?,
            )
        }
        Tab::ServerSettings => {
            view::server_settings(&cx, &super::email::server_settings_document(state))
        }
        Tab::AdvancedTest => view::advanced_test(&cx),
        Tab::Preview => {
            // The route's model: the URL's selections (the viewer and a
            // week back when it has none), the preview and the types.
            let query: Vec<(String, String)> =
                form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
                    .into_owned()
                    .collect();
            let param = |k: &str| {
                query
                    .iter()
                    .find(|(name, _)| name == k)
                    .map(|(_, v)| v.clone())
                    .filter(|v| !v.is_empty())
            };
            let current = guardian
                .user()
                .map(|u| u.username.clone())
                .unwrap_or_default();
            let username = param("username").unwrap_or_else(|| current.clone());
            let last_seen = param("last_seen_at").unwrap_or_else(|| {
                (crate::clock::now() - chrono::Duration::days(7))
                    .format("%Y-%m-%d")
                    .to_string()
            });
            let email_type = param("email_type").unwrap_or_else(|| "digest".into());
            let locale = param("locale").unwrap_or_default();
            let theme_id = param("theme_id").unwrap_or_default();
            let mut preview_query: Vec<(&str, &str)> =
                vec![("last_seen_at", &last_seen), ("email_type", &email_type)];
            if !locale.is_empty() {
                preview_query.push(("locale", &locale));
            }
            if !theme_id.is_empty() {
                preview_query.push(("theme_id", &theme_id));
            }
            let encoded = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(preview_query)
                .finish();
            let doc = super::email::page_preview(state, &encoded, &username)
                .await?
                .ok();
            let types = super::email::preview_types_document(state, &mut conn).await?;
            view::preview(
                &cx,
                &view::Preview {
                    username: &username,
                    current: &current,
                    last_seen: &last_seen,
                    email_type: &email_type,
                    locale: &locale,
                    theme_id: &theme_id,
                    types: &types,
                    locales: &crate::routes::wizard::available_locales(),
                    doc: doc.as_ref(),
                    mobile: crate::mobile::mobile_view(),
                },
            )
        }
        Tab::Templates => {
            let doc = super::email_templates::document(
                &mut conn,
                state,
                &shell.settings,
                guardian.user_id().unwrap_or_default(),
            )
            .await?;
            let query: Vec<(String, String)> =
                form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
                    .into_owned()
                    .collect();
            let param = |k: &str| {
                query
                    .iter()
                    .find(|(name, _)| name == k)
                    .map(|(_, v)| v.as_str())
            };
            view::templates(
                &cx,
                &doc,
                param("filter").unwrap_or_default(),
                param("overridden") == Some("true"),
            )
        }
    };
    let mut main = format!("{}{}", view::strings(&cx), view::render(&cx, tab, &content));
    if tab == Tab::Settings {
        main.push_str(&format!(
            "<script src=\"{}\"></script>",
            crate::assets::url(&shell.site.base_path, "admin-email.js")
        ));
    }
    let main = crate::admin::ui::contents(tab.classes(), "", &main);
    let mut title = crate::admin::view::t(&state.i18n, "admin.config.email.title");
    if tab == Tab::Settings {
        title = format!("{title} - {title}");
    }
    shell.render(state, uri, &title, main, script, StatusCode::OK)
}
