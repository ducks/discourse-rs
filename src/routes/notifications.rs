//! Port of app/controllers/notifications_controller.rb#index.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::notifications::{self, Notifications};
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

#[derive(Deserialize, Default)]
pub struct Params {
    recent: Option<String>,
    silent: Option<String>,
    limit: Option<String>,
    offset: Option<String>,
    before_created_at: Option<String>,
    before_id: Option<String>,
    filter: Option<String>,
    username: Option<String>,
    filter_by_types: Option<String>,
    bump_last_seen_reviewable: Option<String>,
}

/// GET /notifications(.json)
pub async fn index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Query(params): Query<Params>,
) -> Result<Response, AppError> {
    if guardian.is_anonymous() {
        return Ok(super::login_required::not_logged_in(&state));
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let recent = params
        .recent
        .as_deref()
        .is_some_and(|r| !r.trim().is_empty());
    let viewer = guardian.user().expect("authenticated");

    // The target: `username` only without `recent`; admins may read
    // anyone's, exact-case lookup.
    let (user_id, username) = match (&params.username, recent) {
        (Some(name), false) => {
            let row: Option<(i32, String)> =
                sqlx::query_as("SELECT id, username FROM users WHERE username = $1")
                    .bind(name)
                    .fetch_optional(&mut *conn)
                    .await?;
            let Some((id, username)) = row else {
                return Ok(super::topics::not_found_response(&state));
            };
            if !guardian.is_me(id) && !guardian.is_admin() {
                return Ok(super::search::invalid_access(&state));
            }
            (id, username)
        }
        _ => (viewer.id, viewer.username.clone()),
    };

    let types = match params.filter_by_types.as_deref().filter(|t| !t.is_empty()) {
        Some(raw) => match notifications::parse_types(raw) {
            Ok(types) => types,
            Err(message) => return Ok(super::search::invalid_parameters(&state, &message)),
        },
        None => Vec::new(),
    };
    // The paged list goes by cursor (60dd0764641): an offset is refused.
    if !recent && params.offset.is_some() {
        return Ok(super::search::invalid_parameters(&state, "offset"));
    }
    // fetch_limit_from_params: an integer within 0..=60.
    let default_limit = if recent { 15 } else { 60 };
    let limit = match params.limit.as_deref() {
        None => default_limit,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) if (0..=60).contains(&n) => n,
            _ => return Ok(super::search::invalid_parameters(&state, "limit")),
        },
    };
    let before = if recent {
        None
    } else {
        match page_cursor(&params) {
            Ok(cursor) => cursor,
            Err(CursorError::Missing(key)) => return Ok(param_missing(key)),
            Err(CursorError::Invalid(key)) => {
                return Ok(super::search::invalid_parameters(&state, key));
            }
        }
    };
    let query = notifications::Query {
        recent,
        silent: params.silent.is_some(),
        limit,
        before,
        filter: params.filter.clone(),
        types,
        filter_by_types: params.filter_by_types.clone().filter(|t| !t.is_empty()),
    };
    let urls = crate::url::Urls {
        config: &state.config,
        settings: &settings,
    };
    let (doc, _) = Notifications {
        conn: &mut conn,
        settings: &settings,
        guardian: &guardian,
        urls: &urls,
    }
    .index(user_id, &username, &query)
    .await?;
    // publish_notifications_state on every fetch of the menu, and of the
    // viewer's own list (d4e875d35e6), unless read-only.
    if (recent || user_id == viewer.id) && !crate::readonly::mode(&mut conn).await?.readonly {
        crate::bus::publish_notifications_state(&state.bus, &mut conn, &settings, user_id).await?;
    }
    // bump_last_seen_reviewable! for the all notifications tab, which
    // lists the pending reviewables (Rails defers it past the response).
    if recent
        && query.types.is_empty()
        && !query.silent
        && params.bump_last_seen_reviewable.is_some()
        && guardian.is_staff()
        && !crate::readonly::mode(&mut conn).await?.readonly
    {
        crate::reviewables::bump_last_seen(&mut conn, &state.bus, &settings, &guardian).await?;
    }
    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-cache, no-store")],
        Json(doc),
    )
        .into_response())
}

/// `Notification.types[:group_message_summary]`
const GROUP_MESSAGE_SUMMARY: i32 = 16;
/// `Notification.types[:private_message]`
const PRIVATE_MESSAGE: i32 = 6;

/// GET /notifications/totals (NotificationsController#totals):
/// UserNotificationTotalSerializer for the current user, with chat's
/// chat_notifications.
pub async fn totals(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
) -> Result<Response, AppError> {
    if guardian.is_anonymous() {
        return Ok(super::login_required::not_logged_in(&state));
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let viewer = guardian.user().expect("authenticated");
    let user_id = viewer.id;
    let badge = crate::header_badge::Badge::load(&mut conn, &settings, &guardian).await?;
    // The counts through the Feed (eed278d3901).
    let feed = notifications::Feed::new(&mut conn, &settings, &guardian, None).await?;
    let counts = feed.counts(&mut conn).await?;
    let mut out = Map::new();
    out.insert("username".into(), json!(viewer.username));
    out.insert(
        "unread_notifications".into(),
        json!(counts.unseen(Some(PRIVATE_MESSAGE))),
    );
    if guardian.in_setting_groups(&settings, "personal_message_enabled_groups")? {
        out.insert(
            "unread_personal_messages".into(),
            json!(counts.new_personal_messages()),
        );
    }
    if guardian.is_staff() {
        out.insert("unseen_reviewables".into(), json!(badge.unseen_reviewables));
    }
    let tracking = crate::topic_tracking_report::load(&mut conn, &settings, &guardian)
        .await?
        .unwrap_or_default();
    out.insert("topic_tracking".into(), tracking.report_totals());
    // group_inboxes: the unread group message summaries the Feed shows.
    let data: Vec<Option<String>> = sqlx::query_scalar(&format!(
        "SELECT notifications.data FROM notifications WHERE {} ORDER BY notifications.id",
        feed.condition(&[GROUP_MESSAGE_SUMMARY], Some(notifications::State::Unread))
    ))
    .fetch_all(&mut *conn)
    .await?;
    let mut inboxes = Vec::new();
    for raw in data {
        let data: Value = serde_json::from_str(raw.as_deref().unwrap_or(""))?;
        inboxes.push(json!({
            "group_id": data["group_id"],
            "group_name": data["group_name"],
            "count": data["inbox_count"],
        }));
    }
    out.insert("group_inboxes".into(), Value::Array(inboxes));
    // chat's add_to_serializer(:user_notification_total, :chat_notifications)
    if crate::plugins::chat::enabled(&settings)?
        && crate::plugins::chat::can_chat(&mut conn, &settings, &guardian).await?
    {
        let chat_enabled: bool = sqlx::query_scalar(
            "SELECT COALESCE((SELECT chat_enabled FROM user_options WHERE user_id = $1), TRUE)",
        )
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await?;
        if chat_enabled {
            let total = crate::plugins::chat::channels::Context {
                conn: &mut conn,
                settings: &settings,
                i18n: &state.i18n,
                guardian: &guardian,
                base_path: state.config.globals.relative_url_root(),
                config: &state.config,
            }
            .unreads_total()
            .await?;
            out.insert("chat_notifications".into(), json!(total));
        }
    }
    Ok(Json(Value::Object(out)).into_response())
}

/// Why `page_cursor` refused the request.
enum CursorError {
    /// `params.require`: a key absent or blank.
    Missing(&'static str),
    /// `Discourse::InvalidParameters`.
    Invalid(&'static str),
}

/// `NotificationsController#page_cursor` (60dd0764641): the created_at and
/// id of the last notification already listed, both or neither.
fn page_cursor(params: &Params) -> Result<Option<(chrono::NaiveDateTime, i64)>, CursorError> {
    let blank = |v: &Option<String>| v.as_deref().is_none_or(crate::ruby::is_blank);
    if blank(&params.before_created_at) && blank(&params.before_id) {
        return Ok(None);
    }
    if blank(&params.before_created_at) {
        return Err(CursorError::Missing("before_created_at"));
    }
    if blank(&params.before_id) {
        return Err(CursorError::Missing("before_id"));
    }
    let raw = params.before_created_at.as_deref().unwrap_or_default();
    let created_at = iso8601(raw).ok_or(CursorError::Invalid("before_created_at"))?;
    let latest = crate::clock::now_naive() + chrono::Duration::days(1);
    if created_at < chrono::DateTime::UNIX_EPOCH.naive_utc() || created_at > latest {
        return Err(CursorError::Invalid("before_created_at"));
    }
    // fetch_int_from_params(:before_id, min: 1, max: MAX_ID)
    let id = params
        .before_id
        .as_deref()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|id| *id >= 1)
        .ok_or(CursorError::Invalid("before_id"))?;
    Ok(Some((created_at, id)))
}

/// `Time.zone.iso8601` in UTC: a date and time, with an offset or without
/// one (UTC).
fn iso8601(raw: &str) -> Option<chrono::NaiveDateTime> {
    let raw = raw.trim();
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(t.naive_utc());
    }
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"]
        .iter()
        .find_map(|f| chrono::NaiveDateTime::parse_from_str(raw, f).ok())
}

fn param_missing(key: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "errors": [format!("param is missing or the value is empty or invalid: {key}")]
        })),
    )
        .into_response()
}
