//! Port of TopicsController#timings (POST /topics/timings and POST
//! /t/:topic_id/timings) and NotificationsController#mark_read (PUT
//! /notifications/mark-read and /notifications/read).

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

use super::session::{bad_csrf, csrf_ok};
use crate::params;
use crate::read_tracking::{self, MarkRead};
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

fn form_pairs(map: &Map<String, Value>) -> Vec<(String, String)> {
    map.iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect()
}

/// POST /topics/timings
pub async fn timings(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    record(state, guardian, None, headers, uri, body).await
}

/// POST /t/:topic_id/timings
pub async fn topic_timings(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(topic_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    record(state, guardian, Some(topic_id), headers, uri, body).await
}

async fn record(
    state: AppState,
    guardian: crate::guardian::Guardian,
    route_topic_id: Option<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    // requires_login
    if guardian.is_anonymous() {
        return Ok(super::login_required::not_logged_in(&state));
    }
    let int = |key: &str| {
        p.get(key)
            .and_then(params::scalar)
            .map(|v| crate::ruby::to_i(&v))
            .unwrap_or(0)
    };
    let topic_id = match &route_topic_id {
        Some(id) => crate::ruby::to_i(id),
        None => int("topic_id"),
    } as i32;
    let topic_time = int("topic_time");
    // timings: {post_number => msecs}, in the order sent.
    let timings: Vec<(i64, i64)> = match p.get("timings") {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(n, t)| {
                (
                    crate::ruby::to_i(n),
                    params::scalar(t)
                        .map(|t| crate::ruby::to_i(&t))
                        .unwrap_or(0),
                )
            })
            .collect(),
        _ => Vec::new(),
    };

    // No transaction, as in Rails (process_timings runs each statement on
    // its own). One would hold the reader's user_stats row from
    // update_time_read while waiting on the posts rows for `reads`, the
    // opposite order to a like (posts, then user_stats), so a reader liking
    // a post on the page deadlocked against their own timings.
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    // find_visible_topic_from_topic_id
    let visible =
        match crate::topic_guardian::TopicCtx::load(&mut conn, &settings, &guardian, topic_id)
            .await?
        {
            Some(topic) if !topic.trashed() => {
                let secure = guardian.secure_category_ids(&mut conn, &settings).await?;
                guardian.can_see_topic(&settings, &topic, true, &secure)?
            }
            _ => false,
        };
    if !visible {
        return Ok(super::topics::not_found_response(&state));
    }
    let notifications_read = read_tracking::process_timings(
        &state.bus, &mut conn, &settings, &guardian, topic_id, topic_time, timings,
    )
    .await?;
    if notifications_read && let Some(user_id) = guardian.user_id() {
        crate::bus::publish_notifications_state(&state.bus, &mut conn, &settings, user_id).await?;
    }
    // render body: nil
    Ok(StatusCode::OK.into_response())
}

/// DELETE /t/:topic_id/timings (TopicsController#destroy_timings): Mark
/// unread. With `last=1` the topic's last post is unread again, else the
/// whole topic; the user's latest notification on it is unread again.
/// A message's read state is published as it now stands.
pub async fn destroy_timings(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(topic_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "DELETE") {
        return Ok(bad_csrf());
    }
    // requires_login
    let Some(user_id) = guardian.user_id() else {
        return Ok(super::login_required::not_logged_in(&state));
    };
    let topic_id = topic_id.strip_suffix(".json").unwrap_or(&topic_id);
    // :topic_id is constrained to digits.
    if topic_id.is_empty() || !topic_id.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(super::topics::not_found_response(&state));
    }
    let topic_id = crate::ruby::to_i(topic_id) as i32;
    let last = p
        .get("last")
        .and_then(params::scalar)
        .is_some_and(|v| v == "1");

    let mut tx = state.pool.begin().await?;
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    // find_visible_topic_from_topic_id: Topic.find_by, then can_see?.
    let visible =
        match crate::topic_guardian::TopicCtx::load(&mut tx, &settings, &guardian, topic_id).await?
        {
            Some(topic) if !topic.trashed() => {
                let secure = guardian.secure_category_ids(&mut tx, &settings).await?;
                guardian.can_see_topic(&settings, &topic, true, &secure)?
            }
            _ => false,
        };
    if !visible {
        return Ok(super::topics::not_found_response(&state));
    }
    if last {
        let whisperer = guardian.is_whisperer(&settings)?;
        read_tracking::destroy_last_for(&mut tx, user_id, whisperer, topic_id).await?;
    } else {
        read_tracking::destroy_for(&mut tx, user_id, &[topic_id]).await?;
    }
    // The latest notification on the topic, unread again: update! saves
    // (and publishes the notification state) only when it was read.
    let unread_again = sqlx::query(
        "UPDATE notifications SET read = false, updated_at = clock_timestamp()          WHERE id = (SELECT id FROM notifications WHERE user_id = $1 AND topic_id = $2                      ORDER BY created_at DESC LIMIT 1) AND read",
    )
    .bind(user_id)
    .bind(topic_id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if unread_again {
        crate::bus::publish_notifications_state(&state.bus, &mut tx, &settings, user_id).await?;
    }
    let private_message: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM topics WHERE id = $1 AND archetype = 'private_message')",
    )
    .bind(topic_id)
    .fetch_one(&mut *tx)
    .await?;
    if private_message {
        let topic_user: Option<(Option<i32>, i32)> = sqlx::query_as(
            "SELECT last_read_post_number, notification_level FROM topic_users \
             WHERE user_id = $1 AND topic_id = $2",
        )
        .bind(user_id)
        .bind(topic_id)
        .fetch_optional(&mut *tx)
        .await?;
        crate::pm_tracking_state::publish_read(
            &state.bus,
            &settings,
            &mut tx,
            topic_id,
            topic_user.and_then(|t| t.0),
            user_id,
            topic_user.map(|t| t.1),
        )
        .await?;
    }
    tx.commit().await?;
    // render body: nil
    Ok(StatusCode::OK.into_response())
}

/// PUT /notifications/mark-read
pub async fn mark_read(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "PUT") {
        return Ok(bad_csrf());
    }
    let Some(user_id) = guardian.user_id() else {
        return Ok(super::login_required::not_logged_in(&state));
    };
    let id = p
        .get("id")
        .and_then(params::scalar)
        .filter(|v| !v.is_empty())
        .map(|v| crate::ruby::to_i(&v));
    let dismiss_types = p.get("dismiss_types").and_then(params::scalar);
    let mut tx = state.pool.begin().await?;
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    Ok(
        match read_tracking::mark_read(
            &mut tx,
            &settings,
            &guardian,
            user_id,
            id,
            dismiss_types.as_deref(),
        )
        .await?
        {
            MarkRead::Done => {
                crate::bus::publish_notifications_state(&state.bus, &mut tx, &settings, user_id)
                    .await?;
                tx.commit().await?;
                (StatusCode::OK, Json(read_tracking::success())).into_response()
            }
            MarkRead::Invalid(message) => super::search::invalid_parameters(&state, &message),
        },
    )
}
