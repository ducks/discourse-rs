//! The chat plugin's API (Chat::Api::*): what Chat::BaseController
//! guards every action with, and the actions ported so far.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use sqlx::PgConnection;

use crate::params;
use crate::plugins::chat::channels::{Context, Found, MEMBERSHIPS_LIMIT, STATUSES, Search};
use crate::ruby::cast_boolean;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

/// Chat::BaseController's before actions: requires_plugin (404),
/// ensure_logged_in, ensure_can_chat. None when the request may go on.
/// `anonymous`: the action's allow_anonymous_public_chat_access?, which
/// skips both for an anonymous visitor while
/// `Chat.anonymous_public_channel_access_allowed?`.
async fn guard(
    state: &AppState,
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &crate::guardian::Guardian,
    anonymous: bool,
) -> Result<Option<Response>, AppError> {
    if !crate::plugins::chat::enabled(settings)? {
        return Ok(Some(super::topics::not_found_response(state)));
    }
    if guardian.is_anonymous() {
        if anonymous && crate::plugins::chat::anonymous_public_channel_access_allowed(settings)? {
            return Ok(None);
        }
        return Ok(Some(super::login_required::not_logged_in(state)));
    }
    if !crate::plugins::chat::can_chat(conn, settings, guardian).await? {
        return Ok(Some(super::search::invalid_access(state)));
    }
    Ok(None)
}

/// The settings, and the guard's refusal if any.
async fn begin(
    state: &AppState,
    conn: &mut PgConnection,
    guardian: &crate::guardian::Guardian,
) -> Result<Result<SiteSettings, Response>, AppError> {
    begin_as(state, conn, guardian, false).await
}

/// [`begin`] for the actions anonymous visitors may read public channels
/// through (allow_anonymous_public_chat_access?).
async fn begin_anonymous(
    state: &AppState,
    conn: &mut PgConnection,
    guardian: &crate::guardian::Guardian,
) -> Result<Result<SiteSettings, Response>, AppError> {
    begin_as(state, conn, guardian, true).await
}

async fn begin_as(
    state: &AppState,
    conn: &mut PgConnection,
    guardian: &crate::guardian::Guardian,
    anonymous: bool,
) -> Result<Result<SiteSettings, Response>, AppError> {
    let settings =
        SiteSettings::load(&mut *conn, &state.site_setting_defs, &state.config.globals).await?;
    Ok(
        match guard(state, conn, &settings, guardian, anonymous).await? {
            Some(refused) => Err(refused),
            None => Ok(settings),
        },
    )
}

fn context<'a>(
    state: &'a AppState,
    conn: &'a mut PgConnection,
    settings: &'a SiteSettings,
    guardian: &'a crate::guardian::Guardian,
) -> Context<'a> {
    Context {
        conn,
        settings,
        i18n: &state.i18n,
        guardian,
        base_path: state.config.globals.relative_url_root(),
        config: &state.config,
    }
}

/// GET /chat/api/me/channels: Chat::Api::CurrentUserChannelsController#index.
pub async fn me_channels(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = match begin_anonymous(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let mut cx = context(&state, &mut conn, &settings, &guardian);
    let mut out = cx.me_channels().await?;
    // ChannelIndexSerializer#global_presence_channel_state, for members:
    // PresenceChannel.new("/chat/online").state.
    if guardian.user_id().is_some()
        && let Some(config) = crate::presence::config(&mut conn, &settings, "/chat/online").await?
    {
        let urls = crate::url::Urls {
            config: &state.config,
            settings: &settings,
        };
        let online = crate::presence::state(&mut conn, &state.bus, "/chat/online").await?;
        out["global_presence_channel_state"] =
            crate::presence::state_json(&mut conn, &urls, &config, &online).await?;
    }
    Ok(Json(out).into_response())
}

/// GET /chat/api/me/threads: Chat::Api::CurrentUserThreadsController#index
/// (Chat::LookupUserThreads). Its contract casts limit and offset and
/// never fails; no thread to list answers as the controller's
/// on_model_not_found does.
pub async fn me_threads(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    uri: Uri,
) -> Result<Response, AppError> {
    use crate::plugins::chat::threads::cast_param;
    let mut conn = state.pool.acquire().await?;
    let settings = match begin(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let p = uri.query().map(params::parse_query).unwrap_or_default();
    let scalar = |key: &str| p.get(key).and_then(params::scalar);
    let outcome = context(&state, &mut conn, &settings, &guardian)
        .user_threads(
            cast_param(scalar("limit").as_deref()),
            cast_param(scalar("offset").as_deref()),
        )
        .await?;
    Ok(thread_response(&state, outcome))
}

/// GET /chat/api/channels: Chat::Api::ChannelsController#index.
pub async fn index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    uri: Uri,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = match begin(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let p = uri.query().map(params::parse_query).unwrap_or_default();
    let scalar = |key: &str| p.get(key).and_then(params::scalar);
    let filter = scalar("filter");
    let limit = scalar("limit").map_or(25, |l| crate::ruby::to_i(&l));
    let offset = scalar("offset").map_or(0, |o| crate::ruby::to_i(&o));
    let status = scalar("status").filter(|s| STATUSES.contains(&s.as_str()));
    let chatable_id = scalar("chatable_id");
    let chatable_type = scalar("chatable_type");
    let include_subcategories = (chatable_type.as_deref() == Some("Category"))
        .then(|| cast_boolean(scalar("include_subcategories").as_deref()));
    let present = |v: &Option<String>| v.as_deref().is_some_and(|v| !v.trim().is_empty());
    let search = Search {
        filter: filter.clone(),
        status: status
            .as_deref()
            .and_then(|s| STATUSES.iter().position(|x| *x == s))
            .map(|i| i as i32),
        chatable: (present(&chatable_id) && present(&chatable_type)).then(|| {
            (
                chatable_type.clone().unwrap_or_default(),
                crate::ruby::to_i(chatable_id.as_deref().unwrap_or_default()),
            )
        }),
        include_subcategories: include_subcategories.flatten() == Some(true),
        following: false,
        starred: false,
        limit: Some(limit),
        offset,
        skip_category_name: false,
    };
    let channels = context(&state, &mut conn, &settings, &guardian)
        .index(&search)
        .await?;

    // options.merge(offset: offset + limit).to_query: each pair escaped,
    // a nil as its bare key, sorted.
    let pair = |k: &str, v: Option<String>| match v {
        Some(v) => format!("{k}={}", crate::ruby::cgi_escape(&v)),
        None => k.to_string(),
    };
    let mut query = vec![
        pair("filter", filter),
        pair("limit", Some(limit.to_string())),
        pair("offset", Some((offset + limit).to_string())),
        pair("status", status),
        pair("chatable_id", chatable_id),
        pair("chatable_type", chatable_type),
    ];
    if let Some(include) = include_subcategories {
        query.push(pair(
            "include_subcategories",
            include.map(|b| b.to_string()),
        ));
    }
    query.sort();
    Ok(Json(json!({
        "channels": channels,
        "meta": {"load_more_url": format!("/chat/api/channels?{}", query.join("&"))},
    }))
    .into_response())
}

/// The channel the path names, or the response refusing it.
async fn channel(
    state: &AppState,
    cx: &mut Context<'_>,
    id: &str,
) -> Result<Result<crate::plugins::chat::channels::ChannelRow, Response>, AppError> {
    Ok(
        match cx
            .find_joinable(id.strip_suffix(".json").unwrap_or(id))
            .await?
        {
            Found::Channel(channel) => Ok(channel),
            Found::NotFound => Err(super::topics::not_found_response(state)),
            Found::Forbidden => Err(super::search::invalid_access(state)),
        },
    )
}

/// GET /chat/api/channels/:channel_id: Chat::Api::ChannelsController#show.
pub async fn show(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = match begin_anonymous(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let mut cx = context(&state, &mut conn, &settings, &guardian);
    // channel_from_params: an anonymous visitor's channel is one they may
    // preview, else not found.
    let channel = if guardian.is_anonymous() {
        match cx.find_live(strip_format(&id)).await? {
            Some(channel) if cx.can_preview_anonymous(&channel).await? => channel,
            _ => return Ok(super::topics::not_found_response(&state)),
        }
    } else {
        match channel(&state, &mut cx, &id).await? {
            Ok(channel) => channel,
            Err(refused) => return Ok(refused),
        }
    };
    Ok(Json(cx.show(&channel).await?).into_response())
}

/// GET /chat/api/channels/:channel_id/memberships:
/// Chat::Api::ChannelsMembershipsController#index.
pub async fn memberships(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = match begin(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let p = uri.query().map(params::parse_query).unwrap_or_default();
    let scalar = |key: &str| p.get(key).and_then(params::scalar);
    let mut cx = context(&state, &mut conn, &settings, &guardian);
    let channel = match channel(&state, &mut cx, &id).await? {
        Ok(channel) => channel,
        Err(refused) => return Ok(refused),
    };
    let offset = scalar("offset").map_or(0, |o| crate::ruby::to_i(&o));
    // fetch_limit_from_params(default: 50, max: 50): an integer within
    // 0..=50.
    let limit = match scalar("limit") {
        None => MEMBERSHIPS_LIMIT,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) if (0..=MEMBERSHIPS_LIMIT).contains(&n) => n,
            _ => return Ok(super::search::invalid_parameters(&state, "limit")),
        },
    };
    let username = scalar("username");
    Ok(Json(
        cx.members(&channel, offset, limit, username.as_deref())
            .await?,
    )
    .into_response())
}

/// ActiveModel's integer cast of a param: digits first (after any sign
/// and space), else nil.
fn cast_integer(v: Option<&str>) -> Option<i64> {
    let v = v?;
    v.trim_start()
        .trim_start_matches(['+', '-'])
        .starts_with(|c: char| c.is_ascii_digit())
        .then(|| crate::ruby::to_i(v))
}

/// GET /chat/api/channels/:channel_id/messages:
/// Chat::Api::ChannelMessagesController#index (Chat::ListChannelMessages).
pub async fn messages(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Response, AppError> {
    use crate::plugins::chat::messages::{ListParams, Listed};
    /// `ChannelMessagesController::MAX_PAGE_SIZE`
    const MAX_PAGE_SIZE: i64 = 50;

    let mut tx = state.pool.begin().await?;
    let settings = match begin_anonymous(&state, &mut tx, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let p = uri.query().map(params::parse_query).unwrap_or_default();
    let scalar = |key: &str| p.get(key).and_then(params::scalar);

    // The contract.
    let channel_id = cast_integer(Some(id.strip_suffix(".json").unwrap_or(&id)));
    let page_size = cast_integer(scalar("page_size").as_deref());
    let direction = scalar("direction");
    let mut errors = Vec::new();
    if channel_id.is_none() {
        errors.push("Channel can't be blank");
    }
    if page_size.is_some_and(|n| n < 1) {
        errors.push("Page size must be greater than or equal to 1");
    }
    if direction
        .as_deref()
        .is_some_and(|d| d != "past" && d != "future")
    {
        errors.push("Direction is not included in the list");
    }
    let Some(channel_id) = channel_id.filter(|_| errors.is_empty()) else {
        return Ok((
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response());
    };
    let list = ListParams {
        page_size: page_size.unwrap_or(MAX_PAGE_SIZE).min(MAX_PAGE_SIZE),
        target_message_id: cast_integer(scalar("target_message_id").as_deref()),
        direction,
        fetch_from_last_read: cast_boolean(scalar("fetch_from_last_read").as_deref()) == Some(true),
        target_date: scalar("target_date"),
    };
    let mut cx = context(&state, &mut tx, &settings, &guardian);
    let response = match cx.list_messages(channel_id, &list).await? {
        Listed::Messages(body) => Json(body).into_response(),
        Listed::NotFound => return Ok(super::topics::not_found_response(&state)),
        Listed::Forbidden => return Ok(super::search::invalid_access(&state)),
    };
    tx.commit().await?;
    Ok(response)
}

/// A write's request: the CSRF check, then the guard; the transaction,
/// settings and params, or the response refusing it.
async fn begin_write(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    headers: &axum::http::HeaderMap,
    uri: &Uri,
    method: &str,
    body: &[u8],
) -> Result<
    Result<
        (
            sqlx::Transaction<'static, sqlx::Postgres>,
            SiteSettings,
            serde_json::Map<String, serde_json::Value>,
        ),
        Response,
    >,
    AppError,
> {
    let p = params::parse(uri.query(), headers, body);
    let form: Vec<(String, String)> = p
        .iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect();
    if !super::session::csrf_ok(state, headers, &form, uri.path(), method) {
        return Ok(Err(super::session::bad_csrf()));
    }
    let mut tx = state.pool.begin().await?;
    let settings = match begin(state, &mut tx, guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(Err(refused)),
    };
    Ok(Ok((tx, settings, p)))
}

/// A membership write's outcome as its controller answers it.
fn membership_response(
    state: &AppState,
    outcome: crate::plugins::chat::membership::Outcome,
) -> Response {
    use crate::plugins::chat::membership::Outcome;
    match outcome {
        Outcome::Done(body) => Json(body).into_response(),
        Outcome::NotFound => super::topics::not_found_response(state),
        Outcome::Forbidden => super::search::invalid_access(state),
        Outcome::Invalid(errors) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response(),
        Outcome::InvalidParameter(name) => super::search::invalid_parameters(state, name),
        Outcome::Unprocessable => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"failed": "FAILED"})),
        )
            .into_response(),
    }
}

/// The channel id a path names (an integer param cast as ActiveModel
/// casts it; anything else finds no channel).
fn path_channel_id(id: &str) -> i64 {
    cast_integer(Some(id.strip_suffix(".json").unwrap_or(id))).unwrap_or(0)
}

/// POST, PUT and DELETE /chat/api/channels/:channel_id/memberships/me:
/// ChannelsCurrentUserMembershipController (join, star, leave).
pub async fn own_membership(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, method.as_str(), &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let channel_id = path_channel_id(&id);
    let mut cx = context(&state, &mut tx, &settings, &guardian);
    let outcome = match method.as_str() {
        "POST" => cx.join(channel_id).await?,
        "PUT" => {
            let starred = cast_boolean(p.get("starred").and_then(params::scalar).as_deref());
            cx.star(channel_id, starred).await?
        }
        _ => cx.leave(channel_id).await?,
    };
    tx.commit().await?;
    Ok(membership_response(&state, outcome))
}

/// DELETE /chat/api/channels/:channel_id/memberships/me/follows:
/// Chat::UnfollowChannel.
pub async fn unfollow(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, _) =
        match begin_write(&state, &guardian, &headers, &uri, "DELETE", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .unfollow(path_channel_id(&id))
        .await?;
    tx.commit().await?;
    Ok(membership_response(&state, outcome))
}

/// PUT /chat/api/channels/:channel_id/read: Chat::UpdateUserChannelLastRead.
pub async fn mark_read(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let message_id = cast_integer(p.get("message_id").and_then(params::scalar).as_deref());
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .mark_read(&state.bus, path_channel_id(&id), message_id)
        .await?;
    tx.commit().await?;
    Ok(membership_response(&state, outcome))
}

/// PUT /chat/api/channels/read: Chat::MarkAllUserChannelsRead.
pub async fn mark_all_read(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, _) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .mark_all_read(&state.bus)
        .await?;
    tx.commit().await?;
    Ok(membership_response(&state, outcome))
}

/// POST /chat/:chat_channel_id: Chat::Api::ChannelMessagesController#create
/// (Chat::CreateMessage).
pub async fn create_message(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    use crate::plugins::chat::create::{Outcome, Params};
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    if let Some(refused) = message_rate_limiter(&state, &settings, &guardian).await? {
        return Ok(refused);
    }
    let scalar = |key: &str| p.get(key).and_then(params::scalar);
    let upload_ids = match p.get("upload_ids") {
        Some(serde_json::Value::Array(ids)) => ids.iter().filter_map(params::scalar).collect(),
        Some(v) => params::scalar(v).into_iter().collect(),
        None => Vec::new(),
    };
    let params = Params {
        chat_channel_id: id.strip_suffix(".json").unwrap_or(&id).to_string(),
        message: scalar("message"),
        in_reply_to_id: scalar("in_reply_to_id"),
        staged_id: scalar("staged_id"),
        thread_id: scalar("thread_id"),
        upload_ids,
        blocks: p.contains_key("blocks"),
        client_created_at: scalar("client_created_at"),
        enforce_membership: false,
    };
    let host = crate::pretty_text::Host::from_state(&state);
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .create_message(&host, &state.bus, params)
        .await?;
    let response = match outcome {
        Outcome::Created(id) => {
            tx.commit().await?;
            return Ok(Json(json!({"success": "OK", "message_id": id})).into_response());
        }
        Outcome::NotFound => super::topics::not_found_response(&state),
        Outcome::Forbidden => super::search::invalid_access(&state),
        Outcome::Invalid(errors) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response(),
        Outcome::Unprocessable(error) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"errors": [error]})),
        )
            .into_response(),
    };
    Ok(response)
}

/// `Chat::MessageRateLimiter.run!`, before the service (an invalid message
/// counts too): not for staff, nor when the trust level's allowance is
/// 0. The message that finds none left silences its sender
/// (chat_auto_silence_duration minutes, by the system user) and is
/// refused. An interactive bot has a limit of its own, and is never
/// silenced.
async fn message_rate_limiter(
    state: &AppState,
    settings: &SiteSettings,
    guardian: &crate::guardian::Guardian,
) -> Result<Option<Response>, AppError> {
    let Some(user) = guardian.user() else {
        return Ok(None);
    };
    if guardian.is_staff() {
        return Ok(None);
    }
    if user.is_interactive_bot() {
        let limiter = crate::rate_limiter::RateLimiter::new(
            Some(crate::rate_limiter::LimitUser {
                id: user.id,
                staff: false,
            }),
            "create_interactive_bot_chat_message",
            60,
            30,
        );
        return Ok(limiter
            .performed(&state.pool, state.config.rate_limits)
            .await?
            .err()
            .map(|refused| refused.into_response(&state.i18n)));
    }
    let allowed = if user.trust_level == 0 {
        settings.get("chat_allowed_messages_for_trust_level_0")?
    } else {
        settings.get("chat_allowed_messages_for_other_trust_levels")?
    }
    .to_i();
    if allowed == 0 {
        return Ok(None);
    }
    let limiter = crate::rate_limiter::RateLimiter::new(
        Some(crate::rate_limiter::LimitUser {
            id: user.id,
            staff: false,
        }),
        "create_chat_message",
        allowed,
        30,
    );
    if limiter.remaining(&state.pool).await? == 0 {
        let minutes = settings.get("chat_auto_silence_duration")?.to_i();
        if minutes != 0 {
            let host = crate::pretty_text::Host::from_state(state);
            let ctx = crate::posting::Ctx {
                host: &host,
                settings,
                config: &state.config,
                i18n: &state.i18n,
                bus: &state.bus,
            };
            let until = crate::clock::now_naive() + chrono::Duration::minutes(minutes);
            let reason = state
                .i18n
                .t("chat.errors.rate_limit_exceeded")
                .unwrap_or_default()
                .to_string();
            crate::user_penalties::silencer_silence(
                &state.pool,
                &ctx,
                -1,
                user.id,
                until,
                &reason,
                None,
                false,
            )
            .await?;
        }
    }
    if let Err(refused) = limiter
        .performed(&state.pool, state.config.rate_limits)
        .await?
    {
        return Ok(Some(refused.into_response(&state.i18n)));
    }
    Ok(None)
}

/// POST /chat/api/channels/:channel_id/drafts: Chat::UpsertDraft.
pub async fn draft(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let thread_id = p.get("thread_id").and_then(params::scalar);
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .upsert_draft(
            path_channel_id(&id),
            p.get("data"),
            thread_id.as_deref(),
            false,
        )
        .await?;
    tx.commit().await?;
    Ok(membership_response(&state, outcome))
}

fn modify_response(state: &AppState, outcome: crate::plugins::chat::modify::Outcome) -> Response {
    use crate::plugins::chat::modify::Outcome;
    match outcome {
        Outcome::Done(body) => Json(body).into_response(),
        Outcome::NotFound => super::topics::not_found_response(state),
        Outcome::Forbidden(None) => super::search::invalid_access(state),
        Outcome::Forbidden(Some(key)) => super::search::invalid_access_with(state, &key),
        Outcome::InvalidParameters => {
            super::search::invalid_parameters(state, "Discourse::InvalidParameters")
        }
        Outcome::ParamMissing(name) => super::accounts::param_missing(name),
        Outcome::Invalid(errors) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response(),
        Outcome::Unprocessable(error) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"errors": [error]})),
        )
            .into_response(),
        Outcome::RecordInvalid(errors) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"errors": errors, "error_type": "record_invalid"})),
        )
            .into_response(),
    }
}

/// Commits a change that went through, else drops it.
async fn finish(
    state: &AppState,
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    outcome: crate::plugins::chat::modify::Outcome,
) -> Result<Response, AppError> {
    if matches!(outcome, crate::plugins::chat::modify::Outcome::Done(_)) {
        tx.commit().await?;
    }
    Ok(modify_response(state, outcome))
}

fn strip_format(id: &str) -> &str {
    id.strip_suffix(".json").unwrap_or(id)
}

/// PUT /chat/api/channels/:channel_id/messages/:message_id
/// (Chat::Api::ChannelMessagesController#update).
pub async fn update_message(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let upload_ids: Vec<String> = match p.get("upload_ids") {
        Some(serde_json::Value::Array(ids)) => ids.iter().filter_map(params::scalar).collect(),
        Some(v) => params::scalar(v).into_iter().collect(),
        None => Vec::new(),
    };
    let host = crate::pretty_text::Host::from_state(&state);
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .update_message(
            &host,
            &state.bus,
            contract_integer(&id),
            strip_format(&message_id),
            p.get("message").and_then(params::scalar),
            &upload_ids,
        )
        .await?;
    finish(&state, tx, outcome).await
}

/// DELETE /chat/api/channels/:channel_id/messages/:message_id
/// (Chat::Api::ChannelMessagesController#destroy).
pub async fn trash_message(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, _) =
        match begin_write(&state, &guardian, &headers, &uri, "DELETE", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .trash_message(
            &state.bus,
            contract_integer(&id),
            contract_integer(&message_id),
        )
        .await?;
    finish(&state, tx, outcome).await
}

/// PUT /chat/api/channels/:channel_id/messages/:message_id/restore
/// (Chat::Api::ChannelMessagesController#restore).
pub async fn restore_message(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, _) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .restore_message(
            &state.bus,
            contract_integer(&id),
            contract_integer(&message_id),
        )
        .await?;
    finish(&state, tx, outcome).await
}

/// PUT /chat/:chat_channel_id/react/:message_id (Chat::ChatController#react).
pub async fn react(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let emoji = p.get("emoji").and_then(params::scalar);
    let react_action = p.get("react_action").and_then(params::scalar);
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .react(
            &state.bus,
            &id,
            strip_format(&message_id),
            emoji.as_deref(),
            react_action.as_deref(),
        )
        .await?;
    finish(&state, tx, outcome).await
}

/// A service contract's integer attribute (ActiveModel's cast): blank is
/// nil, anything else `to_i`.
fn contract_integer(v: &str) -> Option<i64> {
    let v = strip_format(v);
    (!v.trim().is_empty()).then(|| crate::ruby::to_i(v))
}

/// PUT /chat/:chat_channel_id/:message_id/rebake (Chat::ChatController#rebake).
pub async fn rebake_message(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, _) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .rebake_message(contract_integer(&id), contract_integer(&message_id))
        .await?;
    finish(&state, tx, outcome).await
}

/// POST /chat/dismiss-retention-reminder: ChatController#
/// dismiss_retention_reminder, the reminder of a category channel's or a
/// direct message's retention set dismissed for the member.
pub async fn dismiss_retention_reminder(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, _, p) = match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await?
    {
        Ok(begun) => begun,
        Err(refused) => return Ok(refused),
    };
    let Some(chatable_type) = p
        .get("chatable_type")
        .and_then(params::scalar)
        .filter(|t| !t.is_empty())
    else {
        return Ok(super::accounts::param_missing("chatable_type"));
    };
    let field = match chatable_type.as_str() {
        "Category" => "dismissed_channel_retention_reminder",
        "DirectMessage" => "dismissed_dm_retention_reminder",
        _ => {
            return Ok(super::search::invalid_parameters(
                &state,
                "Discourse::InvalidParameters",
            ));
        }
    };
    sqlx::query(&format!(
        "UPDATE user_options SET {field} = TRUE WHERE user_id = $1 AND {field} IS DISTINCT FROM TRUE"
    ))
    .bind(guardian.user_id().unwrap_or(0))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({"success": "OK"})).into_response())
}

/// GET /chat/direct_messages(.json): Chat::DirectMessagesController#index,
/// the one-to-one (or self) direct message of the member and the named
/// users, with the member's membership; an empty 404 when there is none.
pub async fn direct_messages(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = match begin(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let p = params::parse(uri.query(), &headers, &[]);
    let usernames: Vec<String> = match p.get("usernames") {
        Some(serde_json::Value::Array(names)) => names.iter().filter_map(params::scalar).collect(),
        Some(v) => params::scalar(v)
            .unwrap_or_default()
            .split(',')
            .map(str::to_string)
            .collect(),
        None => Vec::new(),
    };
    if usernames.iter().all(|u| u.is_empty()) {
        return Ok(super::accounts::param_missing("usernames"));
    }
    let Some(me) = guardian.user() else {
        return Ok(super::login_required::not_logged_in(&state));
    };
    // users = [current_user] + User.where(username: others)
    let others: Vec<String> = usernames
        .into_iter()
        .filter(|u| *u != me.username)
        .collect();
    let mut ids: Vec<i32> = vec![me.id];
    if !others.is_empty() {
        ids.extend(
            sqlx::query_scalar::<_, i32>("SELECT id FROM users WHERE username = ANY($1)")
                .bind(&others)
                .fetch_all(&mut *conn)
                .await?,
        );
    }
    ids.sort();
    ids.dedup();
    // Chat::DirectMessage.for_user_ids(ids): the participants exactly.
    let sql = format!(
        "SELECT {} FROM chat_channels WHERE chat_channels.deleted_at IS NULL \
           AND chat_channels.chatable_type = 'DirectMessage' AND chat_channels.chatable_id = ( \
             SELECT direct_message_channels.id FROM direct_message_channels \
             JOIN direct_message_users ON direct_message_users.direct_message_channel_id = direct_message_channels.id \
             JOIN users ON users.id = direct_message_users.user_id \
             WHERE direct_message_channels.\"group\" = FALSE \
             GROUP BY direct_message_channels.id \
             HAVING ARRAY_AGG(users.id ORDER BY users.id) = $1::int[] \
             ORDER BY direct_message_channels.id LIMIT 1)",
        crate::plugins::chat::channels::CHANNEL_COLUMNS
    );
    let channel: Option<crate::plugins::chat::channels::ChannelRow> = sqlx::query_as(&sql)
        .bind(&ids)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(channel) = channel else {
        return Ok(axum::http::StatusCode::NOT_FOUND.into_response());
    };
    let mut cx = context(&state, &mut conn, &settings, &guardian);
    Ok(Json(cx.show(&channel).await?).into_response())
}

/// POST /chat/api/direct-message-channels:
/// Chat::Api::DirectMessagesController#create.
pub async fn create_direct_message_channel(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    use crate::plugins::chat::dm_create::{Outcome, Params, cast_array};
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let params = Params {
        name: p.get("name").and_then(params::scalar),
        target_usernames: cast_array(p.get("target_usernames")),
        target_groups: cast_array(p.get("target_groups")),
        upsert: p
            .get("upsert")
            .and_then(params::scalar)
            .is_some_and(|v| cast_boolean(Some(&v)) == Some(true)),
    };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .create_direct_message_channel(&params)
        .await?;
    Ok(match outcome {
        Outcome::Created(body) => {
            tx.commit().await?;
            Json(body).into_response()
        }
        Outcome::NotFound => super::topics::not_found_response(&state),
        Outcome::Refused(error) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({ "error": error })),
        )
            .into_response(),
        Outcome::Unprocessable(error) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "errors": [error] })),
        )
            .into_response(),
        Outcome::RecordInvalid(errors) => {
            tx.commit().await?;
            (
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "errors": errors, "error_type": "record_invalid" })),
            )
                .into_response()
        }
    })
}

fn dm_groups_response(
    state: &AppState,
    outcome: crate::plugins::chat::dm_groups::Outcome,
) -> Response {
    use crate::plugins::chat::dm_groups::Outcome;
    use axum::http::StatusCode;
    match outcome {
        Outcome::Done(body) => Json(body).into_response(),
        Outcome::NotFound => super::topics::not_found_response(state),
        Outcome::Forbidden => super::search::invalid_access(state),
        Outcome::Failed => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"failed": "FAILED"})),
        )
            .into_response(),
        Outcome::Invalid(errors) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response(),
        Outcome::Error(error, status) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY),
            Json(json!({"errors": [error]})),
        )
            .into_response(),
        Outcome::Refused(error) => {
            (StatusCode::BAD_REQUEST, Json(json!({"error": error}))).into_response()
        }
        Outcome::RateLimited(refused) => refused.into_response(&state.i18n),
        Outcome::RecordInvalid(errors) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"errors": errors, "error_type": "record_invalid"})),
        )
            .into_response(),
    }
}

/// POST /chat/api/channels/:channel_id/memberships: Chat::AddUsersToChannel.
pub async fn add_members(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    use crate::plugins::chat::dm_create::cast_array;
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let usernames = cast_array(p.get("usernames"));
    let groups = cast_array(p.get("groups"));
    let host = crate::pretty_text::Host::from_state(&state);
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .add_users_to_channel(&host, &state.bus, path_channel_id(&id), &usernames, &groups)
        .await?;
    if matches!(outcome, crate::plugins::chat::dm_groups::Outcome::Done(_)) {
        tx.commit().await?;
    }
    Ok(dm_groups_response(&state, outcome))
}

/// DELETE /chat/api/channels/:channel_id/memberships/:user_id:
/// Chat::RemoveUserFromChannel.
pub async fn remove_member(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, user_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, _p) =
        match begin_write(&state, &guardian, &headers, &uri, "DELETE", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let user_id = crate::ruby::to_i(strip_format(&user_id));
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .remove_user_from_channel(path_channel_id(&id), user_id)
        .await?;
    if matches!(outcome, crate::plugins::chat::dm_groups::Outcome::Done(_)) {
        tx.commit().await?;
    }
    Ok(dm_groups_response(&state, outcome))
}

/// PUT /chat/api/channels/:channel_id: Chat::UpdateChannel.
pub async fn update_channel(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    // params.require(:channel)
    let Some(serde_json::Value::Object(edits)) = p.get("channel").cloned() else {
        return Ok(super::accounts::param_missing("channel"));
    };
    let edits: serde_json::Map<String, serde_json::Value> = edits
        .into_iter()
        .filter(|(k, _)| {
            // editable_params: the category-only ones the service drops
            // for a DM.
            [
                "name",
                "description",
                "slug",
                "threading_enabled",
                "emoji",
                "auto_join_users",
                "allow_channel_wide_mentions",
            ]
            .contains(&k.as_str())
        })
        .collect();
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .update_channel(&state, path_channel_id(&id), &edits)
        .await?;
    if matches!(outcome, crate::plugins::chat::dm_groups::Outcome::Done(_)) {
        tx.commit().await?;
    }
    Ok(dm_groups_response(&state, outcome))
}

/// GET /chat/api/chatables: Chat::Api::ChatablesController#index.
pub async fn chatables(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    // The controller declares ensure_logged_in again, which moves it after
    // the base controller's ensure_can_chat: anonymous is invalid access.
    if guardian.is_anonymous() {
        let settings =
            SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
        if !crate::plugins::chat::enabled(&settings)? {
            return Ok(super::topics::not_found_response(&state));
        }
        return Ok(super::search::invalid_access(&state));
    }
    let settings = match begin(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let p = params::parse(uri.query(), &headers, &body);
    let get = |key: &str| p.get(key).and_then(params::scalar);
    // :boolean attributes defaulting to true: absent is true, a value
    // casts (blank is nil, so false).
    let flag = |key: &str| match get(key) {
        None => true,
        Some(v) => cast_boolean(Some(&v)) == Some(true),
    };
    let params = crate::plugins::chat::chatables::Params {
        term: get("term").unwrap_or_default(),
        include_users: flag("include_users"),
        include_groups: flag("include_groups"),
        include_category_channels: flag("include_category_channels"),
        include_direct_message_channels: flag("include_direct_message_channels"),
        excluded_memberships_channel_id: get("excluded_memberships_channel_id")
            .and_then(|v| v.trim().parse::<i64>().ok()),
    };
    let body = context(&state, &mut conn, &settings, &guardian)
        .search_chatables(&params)
        .await?;
    Ok(Json(body).into_response())
}

/// A thread action's outcome as its controller answers it.
fn thread_response(state: &AppState, outcome: crate::plugins::chat::threads::Outcome) -> Response {
    use crate::plugins::chat::threads::Outcome;
    match outcome {
        Outcome::Done(body) => Json(body).into_response(),
        Outcome::NotFound => super::topics::not_found_response(state),
        Outcome::Forbidden => super::search::invalid_access(state),
        Outcome::Invalid(errors) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response(),
        Outcome::Unprocessable(None) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"failed": "FAILED"})),
        )
            .into_response(),
        Outcome::Unprocessable(Some(error)) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"failed": "FAILED", "errors": [error]})),
        )
            .into_response(),
    }
}

/// Commits a thread write that went through, else drops it.
async fn finish_thread(
    state: &AppState,
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    outcome: crate::plugins::chat::threads::Outcome,
) -> Result<Response, AppError> {
    if matches!(outcome, crate::plugins::chat::threads::Outcome::Done(_)) {
        tx.commit().await?;
    }
    Ok(thread_response(state, outcome))
}

/// GET /chat/api/channels/:channel_id/threads:
/// Chat::Api::ChannelThreadsController#index (Chat::LookupChannelThreads).
pub async fn channel_threads(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Response, AppError> {
    use crate::plugins::chat::threads::cast_param;
    let mut conn = state.pool.acquire().await?;
    let settings = match begin(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let p = uri.query().map(params::parse_query).unwrap_or_default();
    let scalar = |key: &str| p.get(key).and_then(params::scalar);
    let outcome = context(&state, &mut conn, &settings, &guardian)
        .channel_threads(
            path_channel_id(&id),
            cast_param(scalar("limit").as_deref()),
            cast_param(scalar("offset").as_deref()),
        )
        .await?;
    Ok(thread_response(&state, outcome))
}

/// GET /chat/api/channels/:channel_id/threads/:thread_id:
/// Chat::Api::ChannelThreadsController#show (Chat::LookupThread).
pub async fn show_thread(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path((id, thread_id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = match begin_anonymous(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let outcome = context(&state, &mut conn, &settings, &guardian)
        .show_thread(path_channel_id(&id), path_channel_id(&thread_id))
        .await?;
    Ok(thread_response(&state, outcome))
}

/// PUT /chat/api/channels/:channel_id/threads/:thread_id:
/// Chat::Api::ChannelThreadsController#update (Chat::UpdateThread).
pub async fn update_thread(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((_id, thread_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let title = p.get("title").and_then(params::scalar);
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .update_thread(
            &state.bus,
            cast_integer(Some(strip_format(&thread_id))),
            title.as_deref(),
        )
        .await?;
    finish_thread(&state, tx, outcome).await
}

/// POST /chat/api/channels/:channel_id/threads:
/// Chat::Api::ChannelThreadsController#create (Chat::CreateThread).
pub async fn create_thread(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let scalar = |key: &str| p.get(key).and_then(params::scalar);
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .create_thread(
            &state.bus,
            cast_integer(Some(strip_format(&id))),
            crate::plugins::chat::threads::cast_param(scalar("original_message_id").as_deref()),
            scalar("title").as_deref(),
        )
        .await?;
    finish_thread(&state, tx, outcome).await
}

/// GET /chat/api/channels/:channel_id/threads/:thread_id/messages:
/// Chat::Api::ChannelThreadMessagesController#index
/// (Chat::ListChannelThreadMessages).
pub async fn thread_messages(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path((id, thread_id)): Path<(String, String)>,
    uri: Uri,
) -> Result<Response, AppError> {
    use crate::plugins::chat::messages::{Listed, ThreadListParams};
    /// `ChannelThreadMessagesController::MAX_PAGE_SIZE`
    const MAX_PAGE_SIZE: i64 = 50;

    let mut conn = state.pool.acquire().await?;
    let settings = match begin_anonymous(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let p = uri.query().map(params::parse_query).unwrap_or_default();
    let scalar = |key: &str| p.get(key).and_then(params::scalar);
    // The contract.
    let page_size = cast_integer(scalar("page_size").as_deref());
    let direction = scalar("direction");
    let mut errors = Vec::new();
    if page_size.is_some_and(|n| n < 1) {
        errors.push("Page size must be greater than or equal to 1");
    }
    if direction
        .as_deref()
        .is_some_and(|d| d != "past" && d != "future")
    {
        errors.push("Direction is not included in the list");
    }
    if !errors.is_empty() {
        return Ok((
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response());
    }
    let flag = |key: &str| cast_boolean(scalar(key).as_deref()) == Some(true);
    let list = ThreadListParams {
        page_size: page_size.unwrap_or(MAX_PAGE_SIZE).min(MAX_PAGE_SIZE),
        target_message_id: cast_integer(scalar("target_message_id").as_deref()),
        direction,
        fetch_from_last_read: flag("fetch_from_last_read"),
        fetch_from_last_message: flag("fetch_from_last_message"),
        fetch_from_first_message: flag("fetch_from_first_message"),
        target_date: scalar("target_date"),
    };
    let listed = context(&state, &mut conn, &settings, &guardian)
        .list_thread_messages(path_channel_id(&id), path_channel_id(&thread_id), &list)
        .await?;
    Ok(match listed {
        Listed::Messages(body) => Json(body).into_response(),
        Listed::NotFound => super::topics::not_found_response(&state),
        Listed::Forbidden => super::search::invalid_access(&state),
    })
}

/// PUT /chat/api/channels/:channel_id/threads/:thread_id/read:
/// Chat::Api::ChannelsThreadsReadController#update
/// (Chat::UpdateUserThreadLastRead).
pub async fn thread_read(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, thread_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let message_id = cast_integer(p.get("message_id").and_then(params::scalar).as_deref());
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .mark_thread_read(
            &state.bus,
            path_channel_id(&id),
            path_channel_id(&thread_id),
            message_id,
        )
        .await?;
    finish_thread(&state, tx, outcome).await
}

/// POST /chat/api/channels/:channel_id/threads/:thread_id/drafts:
/// Chat::Api::ChannelsThreadsDraftsController#create (Chat::UpsertDraft).
pub async fn thread_draft(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, thread_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .upsert_draft(
            path_channel_id(&id),
            p.get("data"),
            Some(strip_format(&thread_id)),
            true,
        )
        .await?;
    tx.commit().await?;
    Ok(membership_response(&state, outcome))
}

/// PUT .../threads/:thread_id/notifications-settings/me:
/// Chat::Api::ChannelThreadsCurrentUserNotificationsSettingsController
/// (Chat::UpdateThreadNotificationSettings).
pub async fn thread_notification_level(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, thread_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let level = cast_integer(
        p.get("notification_level")
            .and_then(params::scalar)
            .as_deref(),
    );
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .set_thread_notification_level(
            &state.bus,
            path_channel_id(&id),
            path_channel_id(&thread_id),
            level,
        )
        .await?;
    finish_thread(&state, tx, outcome).await
}

/// POST .../threads/:thread_id/mark-thread-title-prompt-seen/me:
/// Chat::Api::ChannelThreadsCurrentUserTitlePromptSeenController
/// (Chat::MarkThreadTitlePromptSeen).
pub async fn thread_title_prompt_seen(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, thread_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, _) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .mark_thread_title_prompt_seen(
            &state.bus,
            path_channel_id(&id),
            path_channel_id(&thread_id),
        )
        .await?;
    finish_thread(&state, tx, outcome).await
}

/// DELETE /chat/api/channels/:channel_id/messages
/// (Chat::Api::ChannelMessagesController#bulk_destroy, Chat::TrashMessages).
pub async fn trash_messages(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "DELETE", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    // An :array attribute keeps the values as given.
    let message_ids: Vec<serde_json::Value> = match p.get("message_ids") {
        Some(serde_json::Value::Array(ids)) => ids.clone(),
        Some(serde_json::Value::Null) | None => Vec::new(),
        Some(v) => vec![v.clone()],
    };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .trash_messages(
            &state.bus,
            cast_integer(Some(strip_format(&id))),
            &message_ids,
        )
        .await?;
    finish(&state, tx, outcome).await
}

/// POST /chat/api/channels/:channel_id/messages/moves
/// (Chat::Api::ChannelsMessagesMovesController#create, Chat::MessageMover).
pub async fn move_messages(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    use crate::plugins::chat::mover::Moved;
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    // params.require(:move)
    let Some(serde_json::Value::Object(move_params)) = p.get("move") else {
        return Ok(super::accounts::param_missing("move"));
    };
    let message_ids: Option<Vec<String>> = match move_params.get("message_ids") {
        Some(serde_json::Value::Array(ids)) => {
            Some(ids.iter().filter_map(params::scalar).collect())
        }
        Some(v) => params::scalar(v).map(|v| vec![v]),
        None => None,
    };
    let destination = move_params
        .get("destination_channel_id")
        .and_then(params::scalar);
    let host = crate::pretty_text::Host::from_state(&state);
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .move_messages(
            &host,
            &state.bus,
            strip_format(&id),
            message_ids.as_deref(),
            destination.as_deref(),
        )
        .await?;
    Ok(match outcome {
        Moved::Done(body) => {
            tx.commit().await?;
            Json(body).into_response()
        }
        Moved::NotFound => super::topics::not_found_response(&state),
        Moved::Forbidden => super::search::invalid_access(&state),
        Moved::ParamMissing(name) => super::accounts::param_missing(name),
        Moved::Failed(error) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"errors": [error]})),
        )
            .into_response(),
    })
}

/// POST /chat/api/channels/:channel_id/messages/:message_id/flags
/// (Chat::Api::ChannelsMessagesFlagsController#create, Chat::FlagMessage):
/// four a minute, then the flag; the author's auto silence follows its
/// commit.
pub async fn flag_message(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    use crate::plugins::chat::flags::{FlagParams, Flagged};
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let Some(user) = guardian.user().cloned() else {
        return Ok(super::search::invalid_access(&state));
    };
    let limiter = crate::rate_limiter::RateLimiter::new(
        Some(crate::likes::limit_user(&guardian, &user)),
        "flag_chat_message",
        4,
        60,
    );
    if let Err(refused) = limiter
        .performed(&state.pool, state.config.rate_limits)
        .await?
    {
        return Ok(refused.into_response(&state.i18n));
    }
    let get = |key: &str| p.get(key).and_then(params::scalar);
    let flag = |key: &str| cast_boolean(get(key).as_deref()) == Some(true);
    let params = FlagParams {
        message_id: cast_integer(Some(strip_format(&message_id))),
        channel_id: cast_integer(Some(strip_format(&id))),
        flag_type_id: cast_integer(get("flag_type_id").as_deref()),
        message: get("message"),
        is_warning: flag("is_warning"),
        take_action: flag("take_action"),
        queue_for_review: flag("queue_for_review"),
    };
    let host = crate::pretty_text::Host::from_state(&state);
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .flag_message(&host, &state.bus, &params)
        .await?;
    Ok(match outcome {
        Flagged::Done(silence) => {
            tx.commit().await?;
            if let Some((author_id, reviewable_id)) = silence {
                let ctx = crate::posting::Ctx {
                    host: &host,
                    settings: &settings,
                    config: &state.config,
                    i18n: &state.i18n,
                    bus: &state.bus,
                };
                let minutes = settings
                    .get("chat_auto_silence_from_flags_duration")?
                    .to_i();
                let reason = state
                    .i18n
                    .t("chat.errors.auto_silence_from_flags")
                    .unwrap_or_default()
                    .to_string();
                crate::user_penalties::silencer_silence(
                    &state.pool,
                    &ctx,
                    -1,
                    author_id,
                    crate::clock::now_naive() + chrono::Duration::minutes(minutes),
                    &reason,
                    Some(reviewable_id),
                    false,
                )
                .await?;
            }
            Json(json!({"success": "OK"})).into_response()
        }
        Flagged::NotFound => super::topics::not_found_response(&state),
        Flagged::InvalidFlagType => super::search::invalid_parameters(&state, "flag_type"),
        Flagged::Invalid(errors) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response(),
        Flagged::Failed(errors) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"errors": errors})),
        )
            .into_response(),
    })
}

fn acted_response(state: &AppState, acted: crate::plugins::chat::interact::Acted) -> Response {
    use crate::plugins::chat::interact::Acted;
    match acted {
        Acted::Done(body) => Json(body).into_response(),
        Acted::NotFound => super::topics::not_found_response(state),
        Acted::Forbidden => super::search::invalid_access(state),
        Acted::Invalid(errors) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response(),
    }
}

/// ChatController's set_channel_and_chatable_with_access_check: the
/// channel by id or slug, one the member can join.
async fn chat_controller_channel(
    state: &AppState,
    cx: &mut Context<'_>,
    id: &str,
) -> Result<Result<crate::plugins::chat::channels::ChannelRow, Response>, AppError> {
    let Some(channel) = cx.find_by_id_or_slug(id).await? else {
        return Ok(Err(super::topics::not_found_response(state)));
    };
    if !cx.can_join(&channel, None).await? {
        return Ok(Err(super::search::invalid_access(state)));
    }
    Ok(Ok(channel))
}

/// GET /chat/:chat_channel_id/:message_id/reactions-users
/// (ChatController#message_reactions_users).
pub async fn reaction_users(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = match begin(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    let p = uri.query().map(params::parse_query).unwrap_or_default();
    let scalar = |key: &str| p.get(key).and_then(params::scalar);
    let mut cx = context(&state, &mut conn, &settings, &guardian);
    let channel = match chat_controller_channel(&state, &mut cx, &id).await? {
        Ok(channel) => channel,
        Err(refused) => return Ok(refused),
    };
    let page = scalar("page").map_or(0, |p| crate::ruby::to_i(&p)).max(0);
    let limit = match scalar("limit").filter(|l| !l.trim().is_empty()) {
        Some(l) => crate::ruby::to_i(&l).clamp(1, 50),
        None => 30,
    };
    let acted = cx
        .reaction_users(
            &channel,
            crate::ruby::to_i(strip_format(&message_id)),
            page,
            limit,
        )
        .await?;
    Ok(acted_response(&state, acted))
}

/// POST /chat/:chat_channel_id/quote (ChatController#quote_messages):
/// the selection's transcript.
pub async fn quote_messages(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let mut cx = context(&state, &mut tx, &settings, &guardian);
    let channel = match chat_controller_channel(&state, &mut cx, strip_format(&id)).await? {
        Ok(channel) => channel,
        Err(refused) => return Ok(refused),
    };
    // params.require(:message_ids)
    let ids: Vec<i64> = match p.get("message_ids") {
        Some(serde_json::Value::Array(ids)) if !ids.is_empty() => ids
            .iter()
            .filter_map(params::scalar)
            .map(|id| crate::ruby::to_i(&id))
            .collect(),
        _ => return Ok(super::accounts::param_missing("message_ids")),
    };
    let markdown = cx.transcript_markdown(&channel, &ids).await?;
    Ok(Json(json!({"success": "OK", "markdown": markdown})).into_response())
}

/// DELETE /chat/api/channels/:channel_id/messages/:message_id/streaming
/// (Chat::Api::ChannelsMessagesStreamingController#destroy).
pub async fn stop_streaming(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, _) =
        match begin_write(&state, &guardian, &headers, &uri, "DELETE", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let mut cx = context(&state, &mut tx, &settings, &guardian);
    // channel_from_params
    if let Err(refused) = channel(&state, &mut cx, &id).await? {
        return Ok(refused);
    }
    let acted = cx
        .stop_streaming(&state.bus, cast_integer(Some(strip_format(&message_id))))
        .await?;
    if matches!(acted, crate::plugins::chat::interact::Acted::Done(_)) {
        tx.commit().await?;
    }
    Ok(acted_response(&state, acted))
}

/// POST /chat/api/channels/:channel_id/messages/:message_id/interactions
/// (Chat::Api::ChannelsMessagesInteractionsController#create).
pub async fn create_interaction(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let action_id = p.get("action_id").and_then(params::scalar);
    let acted = context(&state, &mut tx, &settings, &guardian)
        .create_interaction(
            cast_integer(Some(strip_format(&id))),
            cast_integer(Some(strip_format(&message_id))),
            action_id.as_deref(),
        )
        .await?;
    if matches!(acted, crate::plugins::chat::interact::Acted::Done(_)) {
        tx.commit().await?;
    }
    Ok(acted_response(&state, acted))
}

/// GET /chat/api/mentions/groups (Chat::Api::HintsController
/// #check_group_mentions): requires_plugin and ensure_logged_in only, five
/// every ten seconds.
pub async fn group_mention_hints(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if !crate::plugins::chat::enabled(&settings)? {
        return Ok(super::topics::not_found_response(&state));
    }
    let Some(user) = guardian.user().cloned() else {
        return Ok(super::login_required::not_logged_in(&state));
    };
    let limiter = crate::rate_limiter::RateLimiter::new(
        Some(crate::likes::limit_user(&guardian, &user)),
        "group_mention_hints",
        5,
        10,
    );
    if let Err(refused) = limiter
        .performed(&state.pool, state.config.rate_limits)
        .await?
    {
        return Ok(refused.into_response(&state.i18n));
    }
    let p = params::parse(uri.query(), &headers, &body);
    // `group_names.blank?`: no param, an empty list or a blank string.
    let names: Vec<String> = match p.get("mentions") {
        Some(serde_json::Value::Array(names)) => names.iter().filter_map(params::scalar).collect(),
        Some(v) => params::scalar(v)
            .filter(|n| !n.trim().is_empty())
            .into_iter()
            .collect(),
        None => Vec::new(),
    };
    if names.is_empty() {
        return Ok(super::search::invalid_parameters(&state, "mentions"));
    }
    let body = crate::plugins::chat::interact::group_mention_hints(
        &mut conn, &settings, &guardian, &names,
    )
    .await?;
    Ok(Json(body).into_response())
}

fn pin_response(state: &AppState, outcome: crate::plugins::chat::pins::PinOutcome) -> Response {
    use crate::plugins::chat::pins::PinOutcome;
    match outcome {
        PinOutcome::Done(body) => Json(body).into_response(),
        PinOutcome::NotFound => super::topics::not_found_response(state),
        PinOutcome::Forbidden => super::search::invalid_access(state),
        PinOutcome::Invalid(errors) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response(),
        PinOutcome::Failed(error) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"failed": "FAILED", "error": error})),
        )
            .into_response(),
    }
}

/// GET /chat/api/channels/:channel_id/pins: Chat::Api::ChannelPinsController
/// #index, 404 while chat_pinned_messages is off.
pub async fn pins(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = match begin(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    if !settings.get("chat_pinned_messages")?.truthy() {
        return Ok(super::topics::not_found_response(&state));
    }
    let outcome = context(&state, &mut conn, &settings, &guardian)
        .list_pins(cast_integer(Some(strip_format(&id))))
        .await?;
    Ok(pin_response(&state, outcome))
}

/// PUT /chat/api/channels/:channel_id/pins/read (#mark_read), POST and
/// DELETE /chat/api/channels/:channel_id/messages/:message_id/pin (#create,
/// #destroy).
#[allow(clippy::too_many_arguments)]
async fn pin_write(
    state: AppState,
    guardian: crate::guardian::Guardian,
    headers: axum::http::HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
    method: &str,
    channel_id: &str,
    message_id: Option<&str>,
) -> Result<Response, AppError> {
    let (mut tx, settings, _) =
        match begin_write(&state, &guardian, &headers, &uri, method, &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    if !settings.get("chat_pinned_messages")?.truthy() {
        return Ok(super::topics::not_found_response(&state));
    }
    let channel_id = cast_integer(Some(strip_format(channel_id)));
    let message_id = message_id.and_then(|id| cast_integer(Some(strip_format(id))));
    let mut cx = context(&state, &mut tx, &settings, &guardian);
    let outcome = match method {
        "PUT" => cx.mark_pins_read(channel_id).await?,
        "POST" => cx.pin_message(&state.bus, channel_id, message_id).await?,
        _ => cx.unpin_message(&state.bus, channel_id, message_id).await?,
    };
    if matches!(outcome, crate::plugins::chat::pins::PinOutcome::Done(_)) {
        tx.commit().await?;
    }
    Ok(pin_response(&state, outcome))
}

pub async fn mark_pins_read(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    pin_write(state, guardian, headers, uri, body, "PUT", &id, None).await
}

pub async fn pin_message(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    pin_write(
        state,
        guardian,
        headers,
        uri,
        body,
        "POST",
        &id,
        Some(&message_id),
    )
    .await
}

pub async fn unpin_message(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path((id, message_id)): Path<(String, String)>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    pin_write(
        state,
        guardian,
        headers,
        uri,
        body,
        "DELETE",
        &id,
        Some(&message_id),
    )
    .await
}

/// GET /chat/api/search: Chat::Api::SearchController#index
/// (Chat::SearchMessage), 404 while chat_search_enabled is off.
pub async fn search(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    use crate::plugins::chat::search::{SearchParams, Searched};
    let mut conn = state.pool.acquire().await?;
    let settings = match begin(&state, &mut conn, &guardian).await? {
        Ok(settings) => settings,
        Err(refused) => return Ok(refused),
    };
    if !settings.get("chat_search_enabled")?.truthy() {
        return Ok(super::topics::not_found_response(&state));
    }
    let p = params::parse(uri.query(), &headers, &body);
    let get = |key: &str| p.get(key).and_then(params::scalar);
    // Attributes with a default take it when absent; a value given casts.
    let integer = |key: &str, default: i64| match get(key) {
        None => Some(default),
        Some(v) => cast_integer(Some(&v)),
    };
    let search = SearchParams {
        query: get("query"),
        channel_id: cast_integer(get("channel_id").as_deref()),
        limit: integer("limit", 20),
        offset: integer("offset", 0),
        exclude_threads: cast_boolean(get("exclude_threads").as_deref()) == Some(true),
        sort: Some(get("sort").unwrap_or_else(|| "relevance".into())),
    };
    Ok(
        match context(&state, &mut conn, &settings, &guardian)
            .search_messages(search)
            .await?
        {
            Searched::Found(body) => Json(body).into_response(),
            Searched::NotFound => super::topics::not_found_response(&state),
            Searched::Invalid(errors) => (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({"failed": "FAILED", "errors": errors})),
            )
                .into_response(),
        },
    )
}

/// Commits a dm_groups-style outcome that went through and answers it.
async fn finish_channel(
    state: &AppState,
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    outcome: crate::plugins::chat::dm_groups::Outcome,
) -> Result<Response, AppError> {
    if matches!(outcome, crate::plugins::chat::dm_groups::Outcome::Done(_)) {
        tx.commit().await?;
    }
    Ok(dm_groups_response(state, outcome))
}

/// PUT /chat/api/channels/:channel_id/notifications-settings/me:
/// ChannelsCurrentUserNotificationsSettingsController#update.
pub async fn notifications_settings(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    // params.require(:notifications_settings).permit(...)
    let edits = match p.get("notifications_settings") {
        Some(serde_json::Value::Object(edits)) if !edits.is_empty() => edits.clone(),
        _ => return Ok(super::accounts::param_missing("notifications_settings")),
    };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .update_notifications_settings(strip_format(&id), &edits)
        .await?;
    if matches!(outcome, crate::plugins::chat::membership::Outcome::Done(_)) {
        tx.commit().await?;
    }
    Ok(membership_response(&state, outcome))
}

/// PUT /chat/api/channels/:channel_id/status: Chat::UpdateChannelStatus.
pub async fn update_status(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let status = p.get("status").and_then(params::scalar);
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .update_status(&state.bus, contract_integer(&id), status.as_deref())
        .await?;
    finish_channel(&state, tx, outcome).await
}

/// DELETE /chat/api/channels/:channel_id: Chat::TrashChannel.
pub async fn trash_channel(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, settings, _) =
        match begin_write(&state, &guardian, &headers, &uri, "DELETE", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .trash_channel(&state.bus, contract_integer(&id))
        .await?;
    finish_channel(&state, tx, outcome).await
}

/// POST /chat/api/channels/:channel_id/invites: the invite rate limit (5 a
/// minute), then Chat::InviteUsersToChannel.
pub async fn invite_users(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    use crate::plugins::chat::dm_create::cast_array;
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    if let Some(user) = guardian.user() {
        let limiter = crate::rate_limiter::RateLimiter::new(
            Some(crate::rate_limiter::LimitUser {
                id: user.id,
                staff: guardian.is_staff(),
            }),
            "invite_to_chat_channel",
            5,
            60,
        );
        if let Err(refused) = limiter
            .performed(&state.pool, state.config.rate_limits)
            .await?
        {
            return Ok(refused.into_response(&state.i18n));
        }
    }
    let user_ids = cast_array(p.get("user_ids"));
    let message_id = p
        .get("message_id")
        .and_then(params::scalar)
        .and_then(|v| contract_integer(&v));
    let outcome = context(&state, &mut tx, &settings, &guardian)
        .invite_users(&state, contract_integer(&id), &user_ids, message_id)
        .await?;
    finish_channel(&state, tx, outcome).await
}

/// PUT /chat/user_chat_enabled/:user_id: ChatController#
/// set_user_chat_status, the current user's chat_enabled whatever the id.
pub async fn user_chat_enabled(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let (mut tx, _, p) = match begin_write(&state, &guardian, &headers, &uri, "PUT", &body).await? {
        Ok(begun) => begun,
        Err(refused) => return Ok(refused),
    };
    let Some(value) = p
        .get("chat_enabled")
        .and_then(params::scalar)
        .filter(|v| !v.trim().is_empty())
    else {
        return Ok(super::accounts::param_missing("chat_enabled"));
    };
    let enabled = cast_boolean(Some(&value)).unwrap_or(false);
    let user_id = guardian.user_id().unwrap_or(0);
    sqlx::query(
        "UPDATE user_options SET chat_enabled = $2 WHERE user_id = $1 AND chat_enabled IS DISTINCT FROM $2",
    )
    .bind(user_id)
    .bind(enabled)
    .execute(&mut *tx)
    .await?;
    let saved: bool =
        sqlx::query_scalar("SELECT chat_enabled FROM user_options WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(Json(json!({ "chat_enabled": saved })).into_response())
}

/// POST /chat/api/channels: Chat::Api::ChannelsController#create
/// (Chat::CreateCategoryChannel).
pub async fn create_channel(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    use crate::plugins::chat::channel_create::{Created, Params};
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    // params.require(:channel)
    let Some(serde_json::Value::Object(channel)) = p.get("channel").cloned() else {
        return Ok(super::accounts::param_missing("channel"));
    };
    let params = Params::from_map(&channel);
    let created = context(&state, &mut tx, &settings, &guardian)
        .create_category_channel(&state, &params)
        .await?;
    Ok(match created {
        Created::Outcome(outcome) => return finish_channel(&state, tx, outcome).await,
        Created::PublicChannelsDisabled => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "errors": [state.i18n.t("chat.errors.public_channels_disabled").unwrap_or_default()]
            })),
        )
            .into_response(),
        Created::ChannelExists => super::search::invalid_parameters(
            &state,
            state
                .i18n
                .t("chat.errors.channel_exists_for_category")
                .unwrap_or_default(),
        ),
    })
}

/// GET /chat/api/category-chatables/:id/permissions:
/// Chat::Api::CategoryChatablesController#permissions, behind
/// StaffConstraint (anyone else finds no route).
pub async fn category_permissions(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if !guardian.is_staff() || !crate::plugins::chat::enabled(&settings)? {
        return Ok(super::topics::not_found_response(&state));
    }
    let body = context(&state, &mut conn, &settings, &guardian)
        .category_permissions(crate::ruby::to_i(strip_format(&id)))
        .await?;
    Ok(match body {
        Some(Ok(body)) => Json(body).into_response(),
        Some(Err(())) => super::search::invalid_access(&state),
        None => super::topics::not_found_response(&state),
    })
}

/// POST /chat/api/channels/:channel_id/archives:
/// ChannelsArchivesController#create (plugins/chat/archive.rs).
pub async fn archive_channel(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    use crate::plugins::chat::archive::Archived;
    let (mut tx, settings, p) =
        match begin_write(&state, &guardian, &headers, &uri, "POST", &body).await? {
            Ok(begun) => begun,
            Err(refused) => return Ok(refused),
        };
    let archived = context(&state, &mut tx, &settings, &guardian)
        .archive_channel(&state, strip_format(&id), p.get("archive"))
        .await?;
    Ok(match archived {
        Archived::Done => {
            tx.commit().await?;
            Json(json!({"success": "OK"})).into_response()
        }
        Archived::NotFound => super::topics::not_found_response(&state),
        Archived::Forbidden => super::search::invalid_access(&state),
        Archived::ParamMissing(name) => super::accounts::param_missing(name),
        Archived::InvalidParameters(name) => super::search::invalid_parameters(
            &state,
            name.unwrap_or("Discourse::InvalidParameters"),
        ),
        Archived::Invalid(errors) => (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"failed": "FAILED", "errors": errors})),
        )
            .into_response(),
    })
}
