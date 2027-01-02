// The handlers' futures hold AppState, whose wasm host reaches deep into
// wasmtime's types; proving them Send and Sync outgrows the default 128.
#![recursion_limit = "256"]

pub mod about;
pub mod about_view;
pub mod accounts;
pub mod admin;
pub mod age_words;
pub mod anonymous_cache;
pub mod assets;
pub mod avatar;
pub mod backup_restore;
pub mod badges;
pub use badges::{
    granter as badge_granter, page as badges_page, preview as badge_preview, view as badges_view,
};
pub mod bookmark_manager;
pub mod bookmarks;
pub mod bot_roles;
pub mod bot_user;
pub mod browser_pageviews;
pub mod bus;
pub mod categories;
pub use categories::{
    badge as category_badge, edit_view as category_edit_view, list as category_list,
    model as category, serializer as category_serializer, type_config as category_type_config,
    types as category_types, view as categories_view, writes as category_writes,
};
pub mod cli;
pub mod clock;
pub mod color_mode;
pub mod color_scheme;
pub mod composer;
pub mod config;
pub mod cose;
pub mod current_user;
pub mod custom_emoji;
pub mod custom_emoji_import;
pub mod db;
pub mod design_wizard;
pub mod directory;
pub mod directory_view;
pub mod discourse_connect;
pub mod discourse_diff;
pub mod discourse_id;
pub mod do_not_disturb;
pub mod drafts;
pub mod email;
pub mod email_logs;
pub mod email_updater;
pub mod embedding;
pub mod emojis;
pub use discourse_markdown::emoji;
pub mod api_key_ips;
pub mod api_key_scopes;
pub mod auth;
pub mod crass;
pub mod crawler_detection;
pub mod excerpt;
pub mod fast_image;
pub mod file_store;
pub mod final_destination;
pub mod flag_modal_view;
pub mod flags;
pub mod form_templates;
pub mod groups;
pub use groups::{
    manager as group_manager, message as group_message, view as groups_view, writes as group_writes,
};
pub mod guardian;
pub mod hashtag_decorator;
pub mod hashtags;
pub mod header_badge;
pub mod header_topic_view;
pub mod headless;
pub mod heap;
pub mod highlight_js;
pub mod homepage;
pub mod hostname;
pub mod hotlinked_media;
pub mod html;
pub mod html_prettify;
pub mod i18n;
pub mod images;
pub mod impersonation;
pub mod incoming_link;
pub mod invalid_parameters;
pub mod invites;
pub use invites::{bulk as bulk_invite, mailer as invite_mailer, view as invite_page_view};
pub mod jobs;
pub mod letter_avatar;
pub mod like_counters;
pub mod likes;
pub mod login_page_view;
pub mod mcp;
pub mod mcp_clients;
pub mod message_format;
pub mod messages;
pub use messages::{
    archive as archived_messages, invite as pm_invite, lists as pm_lists,
    tracking as pm_tracking_state, view as messages_view,
};
pub mod mobile;
pub mod modifications;
pub mod moment_locale;
pub mod multisite;
pub mod mustache;
pub mod new_features;
pub mod not_found_page;
pub mod notifications;
pub mod og_image;
pub use notifications::{
    create as notification_create, emailer as notification_emailer,
    schedule as notification_schedule,
};
pub mod object_storage;
pub mod onebox;
pub mod optimized_images;
pub mod owned_schema;
pub mod params;
pub mod parity;
pub mod penalize_view;
pub mod permalinks;
pub mod plugin_api;
pub mod plugin_wasm;
pub mod plugins;
pub mod posting;
pub mod posts;
pub use posts::{
    actions as post_actions, destroyer as post_destroyer, merger as post_merger,
    mover as post_mover, owner_changer as post_owner_changer, view as post_view,
};
pub mod preferences_view;
pub mod presence;
pub mod pretty_text;
pub mod problem_checks;
pub mod promotion;
pub mod rate_limiter;
pub mod read_tracking;
pub mod readonly;
pub mod remote_ip;
pub mod reports;
pub mod request_tracker;
pub mod request_tracking;
pub mod retrieve_title;
pub mod review;
pub use review::{
    claims as reviewable_claims, list as review_list, posts as review_posts, reviewables,
    user as reviewable_user, view as review_view,
};
pub mod roles;
pub mod routes;
pub mod ruby;
pub mod ruby_date;
pub mod safe_exec;
pub mod sanitize;
pub mod sanitize_field;
pub mod schema;
pub mod schema_objects;
pub mod screened;
pub mod search;
pub use search::{
    advanced_view as search_advanced_view, logs as search_logs, menu_view as search_menu_view,
    view as search_view,
};
pub mod second_factor;
pub mod second_factor_auth;
pub mod seed_topics;
pub mod session;
pub mod setting_enums;
pub mod setup;
pub mod sidebar;
pub mod sidebar_backfill;
pub mod signup;
pub mod site;
pub mod site_icons;
pub mod site_setting_lists;
pub mod site_setting_update;
pub mod site_settings;
pub mod site_state;
pub mod site_texts;
pub mod staff_action_logs;
pub mod static_page_view;
pub mod stylesheet;
pub mod svg_sprite;
pub mod svg_sprite_xml;
pub mod system_message;
pub mod tags;
pub use tags::{groups as tag_groups, tagging, writes as tag_writes};
pub mod themes;
pub use themes::{
    cache as theme_cache, html as theme_html, import as theme_import, system as system_themes,
    writes as theme_writes,
};
pub mod topics;
pub use topics::{
    bulk as topics_bulk, converter as topic_converter, guardian as topic_guardian,
    list as topic_list, list_view as topic_list_view, query as topic_query,
    slow_mode as topic_slow_mode, status as topic_status, timer as topic_timer,
    tracking_report as topic_tracking_report, tracking_state as topic_tracking_state,
    view as topic_view,
};
pub mod upcoming_changes;
pub mod upload_references;
pub mod uploads;
pub mod url;
pub mod users;
pub use users::operations::{
    anonymizer as user_anonymizer, destroyer as user_destroyer, merger as user_merger,
    updater as user_updater, username_changer,
};
pub use users::views::{
    activity as user_activity_view, card as user_card_view, info as user_info_view,
    menu as user_menu_view, notifications as user_notifications_view, profile as user_profile_view,
};
pub use users::{
    api_key_crypto as user_api_key_crypto, avatar as user_avatar,
    comm_screener as user_comm_screener, fields as user_fields,
    name_suggester as user_name_suggester, option_defaults as user_option_defaults,
    penalties as user_penalties, private as user_private, search as user_search,
};
pub mod viewer_dates;
pub mod watched_words;
pub mod web_hooks;
pub mod webauthn;
pub mod wildcard_url;
pub mod wizard;
pub mod wizard_view;
pub mod word_watcher;

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use sqlx::PgPool;
use tower_http::trace::TraceLayer;

use crate::config::Config;
use crate::i18n::I18n;
use crate::site_settings::Definitions;

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub config: Arc<Config>,
    pub site_setting_defs: Arc<Definitions>,
    pub i18n: Arc<I18n>,
    /// `SearchLog.log`'s per-IP dedupe window.
    pub search_log_cache: Arc<search::SearchLogCache>,
    /// secret_key_base and the cookie codec derived from it.
    pub keys: Arc<session::current::Keys>,
    /// Where outgoing mail goes (SMTP, sendmail, or memory in tests).
    pub mailer: email::Mailer,
    /// Live updates to browsers (MessageBus's role).
    pub bus: pg_bus::Bus,
    /// Anonymous responses kept for the actions that allow it.
    pub anonymous_cache: Arc<anonymous_cache::Cache>,
    /// The request tracker's rate limit lists of this site (per user,
    /// per crawler), kept in the process.
    pub rate_limits: rate_limiter::MemoryStore,
    /// The tracker's `GLOBAL::` lists (per address), one store for every
    /// site of the process.
    pub global_rate_limits: rate_limiter::MemoryStore,
    /// What the site keeps in the process between requests and jobs.
    pub site: Arc<site_state::SiteState>,
}

pub fn app(state: AppState) -> Router {
    // WebAssembly plugins with a database find their site by it.
    plugin_wasm::register_site(&state.pool);
    // The method override and the request format must run before routing
    // (a POST becomes a DELETE, an Accept-led JSON request its `.json`
    // route), and the session is resolved before anything else, so they
    // wrap the routed app from the outside. The mobile layer scopes the
    // request's layout (mobile::mobile_view) around everything it renders.
    let routed = routes::router(&state).with_state(state.clone());
    Router::new()
        .fallback_service(routed)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            translation_overrides,
        ))
        .layer(axum::middleware::from_fn(mobile::layer))
        .layer(axum::middleware::from_fn(color_mode::layer))
        .layer(axum::middleware::from_fn(plugins::chat::list_bypass::layer))
        .layer(axum::middleware::from_fn(routes::method_override))
        .layer(axum::middleware::from_fn(routes::request_format))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            headless::layer,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            session::current::layer,
        ))
        .layer(axum::middleware::from_fn(
            routes::served_uploads::sandbox_svg,
        ))
        .layer(compression())
        // Outside compression: a hit runs nothing else and is sent as it
        // was stored, compressed for the encoding in its key.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            anonymous_cache::layer,
        ))
        // Middleware::RequestTracker, ahead of the app and the cache.
        .layer(axum::middleware::from_fn_with_state(
            state,
            request_tracker::layer,
        ))
        // Outside every layer that scopes task-local state to the request.
        .layer(axum::middleware::from_fn(run_to_completion))
        .layer(TraceLayer::new_for_http())
}

/// Runs the request in a task of its own, so a client that goes away
/// does not drop the handler halfway, as a Rails request finishes either
/// way. A dropped handler can leave writes half done, and a connection
/// dropped inside `begin()` goes back to the pool in a transaction block
/// (tests/request_cancellation.rs). The response body still stops with
/// the client.
pub async fn run_to_completion(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use tracing::Instrument;
    let handler = tokio::spawn(next.run(request).in_current_span());
    match handler.await {
        Ok(response) => response,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        // The runtime shutting down cancelled it.
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

/// The site texts as of this request: the translation overrides read again
/// when the table changed (Rails reloads them on TranslationOverride's
/// writes).
async fn translation_overrides(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let refreshed = match state.pool.acquire().await {
        Ok(mut conn) => state.i18n.refresh_overrides(&mut conn).await,
        Err(e) => Err(e),
    };
    // A database that cannot be reached is the handler's to answer (the
    // failover pages); the overrides read last stay meanwhile.
    if let Err(e) = refreshed {
        tracing::warn!(error = %e, "translation overrides not read");
    }
    next.run(request).await
}

/// Responses compressed for browsers that accept it (nginx's role in front
/// of Discourse): gzip or brotli at level 5, a fast setting for responses
/// compressed on every request. tower-http's default predicate leaves out
/// small bodies, images and the live stream (text/event-stream, which must
/// flush as it goes); fonts arrive compressed already.
fn compression() -> tower_http::compression::CompressionLayer<
    tower_http::compression::predicate::And<
        tower_http::compression::DefaultPredicate,
        tower_http::compression::predicate::NotForContentType,
    >,
> {
    use tower_http::compression::predicate::{NotForContentType, Predicate};
    tower_http::compression::CompressionLayer::new()
        .quality(tower_http::CompressionLevel::Precise(5))
        .compress_when(
            tower_http::compression::DefaultPredicate::new()
                .and(NotForContentType::const_new("font/")),
        )
}

pub use discourse_markdown::Unsupported;

/// Any failure a handler can't turn into a proper response: logged in full,
/// returned as a bare 500.
#[derive(Debug)]
pub struct AppError(Box<dyn std::error::Error + Send + Sync>);

impl<E> From<E> for AppError
where
    E: std::error::Error + Send + Sync + 'static,
{
    fn from(e: E) -> Self {
        AppError(Box::new(e))
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl AppError {
    /// Whether the failure is something not ported (`Unsupported`), as
    /// opposed to an error.
    pub fn is_unsupported(&self) -> bool {
        self.0.downcast_ref::<Unsupported>().is_some()
            || self.0.to_string().starts_with("not ported yet:")
    }

    /// The SQLSTATE of a database error, if that is what this is.
    pub fn sql_state(&self) -> Option<String> {
        self.0
            .downcast_ref::<sqlx::Error>()
            .and_then(|e| e.as_database_error())
            .and_then(|e| e.code())
            .map(|c| c.into_owned())
    }

    /// The rate limit refusal raised, if that is what this is.
    pub fn rate_limited(&self) -> Option<&rate_limiter::LimitExceeded> {
        self.0.downcast_ref::<rate_limiter::LimitExceeded>()
    }

    /// The error raised, if it is a `T` (what Rails would rescue by
    /// class).
    pub fn downcast_ref<T: std::error::Error + 'static>(&self) -> Option<&T> {
        self.0.downcast_ref::<T>()
    }
}

impl AppError {
    /// The `Discourse::InvalidParameters` raised, however deep it was.
    pub fn invalid_parameters(&self) -> Option<invalid_parameters::InvalidParameters> {
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&*self.0);
        while let Some(e) = cause {
            if let Some(refused) = e.downcast_ref() {
                return Some(*refused);
            }
            cause = e.source();
        }
        None
    }

    /// Discourse::ReadOnly raised, or Postgres refusing a write in a read
    /// only transaction (the `PG::ReadOnlySqlTransaction` rescue).
    fn read_only(&self) -> bool {
        self.0.downcast_ref::<readonly::ReadOnly>().is_some()
            || self
                .0
                .downcast_ref::<sqlx::Error>()
                .and_then(|e| e.as_database_error())
                .and_then(|e| e.code())
                .is_some_and(|code| code == "25006")
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        // The read-only gate renders the 503 for the request's format.
        if self.read_only() {
            let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
            response.extensions_mut().insert(readonly::Raised);
            return response;
        }
        if let Some(refused) = self.invalid_parameters() {
            let mut response = StatusCode::BAD_REQUEST.into_response();
            response.extensions_mut().insert(refused);
            return response;
        }
        tracing::error!(error = %self.0, "request failed");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    }
}
