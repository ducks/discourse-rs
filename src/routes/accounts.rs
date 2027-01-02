//! Port of the account endpoints of users_controller.rb and
//! session_controller.rb: email login so far.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::session::{bad_csrf, csrf_ok};
use crate::accounts::{self, token_scopes};
use crate::params;
use crate::rate_limiter::RateLimiter;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

/// `expires_now`
const NO_STORE: &str = "no-cache, no-store";

fn form_pairs(map: &Map<String, Value>) -> Vec<(String, String)> {
    map.iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect()
}

/// `ActionController::ParameterMissing`, as ApplicationController renders it.
pub(crate) fn param_missing(name: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"errors": [format!("param is missing or the value is empty or invalid: {name}")]})),
    )
        .into_response()
}

/// POST /u/email-login(.json): a login link for the user, said to have
/// worked either way when hide_email_address_taken is on.
pub async fn email_login(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    super::search::Peer(peer): super::search::Peer,
    uri: Uri,
    mode: Option<axum::Extension<crate::readonly::Mode>>,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if !settings.get("enable_local_logins_via_email")?.truthy() {
        return Ok(super::topics::not_found_response(&state));
    }
    if guardian.is_authenticated() {
        // redirect_to path("/"): a 302 to the absolute URL.
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("localhost");
        let base_path = state.config.globals.relative_url_root();
        return Ok((
            StatusCode::FOUND,
            [(header::LOCATION, format!("http://{host}{base_path}/"))],
        )
            .into_response());
    }
    let Some(login) = params::string(&p, "login").filter(|l| !l.trim().is_empty()) else {
        return Ok(param_missing("login"));
    };
    // Per IP and per login given, whether or not it finds anyone; a refusal
    // is rescued as slow_down (after expires_now).
    let slow_down = || {
        let mut response = crate::rate_limiter::slow_down(&state.i18n);
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static(NO_STORE),
        );
        response
    };
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    let enabled = state.config.rate_limits;
    let login_key = {
        use sha2::Digest as _;
        use unicode_normalization::UnicodeNormalization as _;
        // User.normalize_username
        let normalized = login.trim().nfc().collect::<String>().to_lowercase();
        format!("{:x}", sha2::Sha256::digest(normalized))
    };
    if crate::rate_limiter::perform_each(
        &state.pool,
        enabled,
        [
            RateLimiter::new(None, &format!("email-login-hour-{ip}"), 6, 3600),
            RateLimiter::new(None, &format!("email-login-min-{ip}"), 3, 60),
            RateLimiter::new(
                None,
                &format!("email-login-param-hour-{login_key}"),
                6,
                3600,
            ),
            RateLimiter::new(None, &format!("email-login-param-min-{login_key}"), 3, 60),
        ],
    )
    .await?
    .is_err()
    {
        return Ok(slow_down());
    }
    let user = accounts::find_by_username_or_email(&mut conn, &login).await?;
    let hide_taken = settings.get("hide_email_address_taken")?.truthy();
    // Per account: told only where the site says who has one; otherwise the
    // email is silently not sent.
    let mut limited = false;
    if let Some(user) = &user {
        for limiter in [
            RateLimiter::new(None, &format!("email-login-hour-{}", user.id), 6, 3600),
            RateLimiter::new(None, &format!("email-login-min-{}", user.id), 3, 60),
        ] {
            if limiter.performed(&state.pool, enabled).await?.is_err() {
                if !hide_taken {
                    return Ok(slow_down());
                }
                limited = true;
            }
        }
    }
    if mode.is_some_and(|m| m.0.staff_writes_only) && user.as_ref().is_some_and(|u| !u.staff) {
        return Err(crate::readonly::ReadOnly.into());
    }
    let user_presence = user.as_ref().is_some_and(|u| !u.staged);
    if let Some(user) = user.filter(|u| !u.staged && !limited) {
        let email = user.email.clone().unwrap_or_default();
        let mut tx = state.pool.begin().await?;
        let token =
            accounts::create_email_token(&mut tx, user.id, &email, token_scopes::EMAIL_LOGIN)
                .await?;
        crate::jobs::enqueue(
            &mut tx,
            "critical_user_email",
            json!({"type": "email_login", "user_id": user.id, "email_token": token}),
        )
        .await?;
        tx.commit().await?;
    }
    let mut out = Map::new();
    out.insert("success".into(), json!("OK"));
    out.insert("hide_taken".into(), json!(hide_taken));
    if !hide_taken {
        out.insert("user_found".into(), json!(user_presence));
    }
    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(Value::Object(out)),
    )
        .into_response())
}

/// `SessionController::FORGOT_PASSWORD_EMAIL_LIMIT_PER_DAY`
const FORGOT_PASSWORD_EMAIL_LIMIT_PER_DAY: i64 = 6;

/// The `password_reset_code` server-session value.
const RESET_CODE_KEY: &str = "password_reset_code";

/// `normalized_login_param`
fn normalized_login(p: &Map<String, Value>) -> Result<Option<String>, AppError> {
    let Some(login) = params::string(p, "login").filter(|l| !l.trim().is_empty()) else {
        return Ok(None);
    };
    let login = login.strip_prefix('@').unwrap_or(&login).trim().to_string();
    let lower = if login.is_ascii() {
        login.to_ascii_lowercase()
    } else {
        return Err(crate::Unsupported("non-ASCII logins (unicode normalization)").into());
    };
    Ok(Some(lower.chars().take(101).collect()))
}

/// The response with the session cookie when the session changed.
pub(crate) fn with_session_cookie(
    mut response: Response,
    cookie: Option<String>,
) -> Result<Response, AppError> {
    if let Some(cookie) = cookie {
        response.headers_mut().append(
            header::SET_COOKIE,
            cookie
                .parse()
                .map_err(|_| crate::Unsupported("an unencodable cookie"))?,
        );
    }
    Ok(response)
}

/// POST /session/forgot_password(.json): a reset code (or link) for the
/// address, said to have worked either way.
pub async fn forgot_password(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    super::search::Peer(peer): super::search::Peer,
    uri: Uri,
    mode: Option<axum::Extension<crate::readonly::Mode>>,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if let Some(forbidden) = super::session::check_local_login_allowed(&state, &settings)? {
        return Ok(forbidden);
    }
    let Some(login) = normalized_login(&p)? else {
        return Ok(param_missing("login"));
    };
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    let mut tx = state.pool.begin().await?;
    if accounts::ip_blocked(&mut tx, &ip).await? {
        tx.commit().await?;
        return Ok(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            vec![
                state
                    .i18n
                    .t("login.reset_not_allowed_from_ip_address")
                    .unwrap_or("")
                    .to_string(),
            ],
        ));
    }
    let enabled = state.config.rate_limits;
    if crate::rate_limiter::perform_each(
        &state.pool,
        enabled,
        [
            RateLimiter::new(None, &format!("forgot-password-hr-{ip}"), 6, 3600),
            RateLimiter::new(None, &format!("forgot-password-min-{ip}"), 3, 60),
            RateLimiter::new(
                None,
                &format!("forgot-password-param-day-{login}"),
                FORGOT_PASSWORD_EMAIL_LIMIT_PER_DAY,
                86_400,
            ),
        ],
    )
    .await?
    .is_err()
    {
        tx.commit().await?;
        return Ok(crate::rate_limiter::slow_down(&state.i18n));
    }
    let hide_taken = settings.get("hide_email_address_taken")?.truthy();
    let user = if hide_taken && !guardian.is_staff() {
        if !accounts::valid_email(&login) {
            tx.commit().await?;
            return Ok(super::search::invalid_parameters(&state, "login"));
        }
        accounts::find_by_username_or_email(&mut tx, &login).await?
    } else {
        accounts::find_by_username_or_email(&mut tx, &login).await?
    }
    .filter(|u| !u.staged);
    if mode.is_some_and(|m| m.0.staff_writes_only) && user.as_ref().is_some_and(|u| !u.staff) {
        return Err(crate::readonly::ReadOnly.into());
    }
    // enqueue_password_reset_for_user's own limit: told to staff and where
    // the site says who has an account; otherwise nothing is sent, silently.
    let mut limited = false;
    if let Some(user) = &user {
        limited = RateLimiter::new(
            None,
            &format!("forgot-password-login-day-{}", user.username),
            FORGOT_PASSWORD_EMAIL_LIMIT_PER_DAY,
            86_400,
        )
        .performed(&state.pool, enabled)
        .await?
        .is_err();
        if limited && (!hide_taken || guardian.is_staff()) {
            tx.commit().await?;
            return Ok(crate::rate_limiter::slow_down(&state.i18n));
        }
    }
    // password_reset_via_code?: the upcoming change, for the requester.
    let via_code = guardian
        .upcoming_change_enabled(&mut tx, &settings, "enable_local_logins_via_code")
        .await?
        && guardian
            .user_id()
            .is_none_or(|id| user.as_ref().is_some_and(|u| u.id == id));
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    match user.as_ref().filter(|_| !limited) {
        Some(user) => {
            let email = user.email.clone().unwrap_or_default();
            if via_code {
                sqlx::query(
                    "UPDATE email_tokens SET expired = TRUE WHERE user_id = $1 AND (scope IS NULL OR scope = $2)",
                )
                .bind(user.id)
                .bind(token_scopes::PASSWORD_RESET)
                .execute(&mut *tx)
                .await?;
                let (code_id, code) = accounts::generate_login_code(
                    &mut tx,
                    &email,
                    accounts::code_purposes::PASSWORD_RESET,
                    &state.keys.secret_key_base,
                )
                .await?;
                crate::session::server::set(
                    &mut tx,
                    &session_id,
                    RESET_CODE_KEY,
                    &json!({"login_code_id": code_id, "user_id": user.id}),
                    crate::session::server::EXPIRY_SECONDS,
                )
                .await?;
                crate::jobs::enqueue(
                    &mut tx,
                    "send_email_login_code",
                    json!({"to_address": email, "code": code, "password_reset": true}),
                )
                .await?;
            } else {
                let token = accounts::create_email_token(
                    &mut tx,
                    user.id,
                    &email,
                    token_scopes::PASSWORD_RESET,
                )
                .await?;
                crate::jobs::enqueue(
                    &mut tx,
                    "critical_user_email",
                    json!({"type": "forgot_password", "user_id": user.id, "email_token": token}),
                )
                .await?;
            }
        }
        None => {
            crate::session::server::delete(&mut tx, &session_id, RESET_CODE_KEY).await?;
        }
    }
    tx.commit().await?;
    let mut out = Map::new();
    out.insert("success".into(), json!("OK"));
    if via_code {
        out.insert("email_code".into(), json!(true));
    }
    if !hide_taken {
        out.insert("user_found".into(), json!(user.is_some()));
    }
    let cookie = session.set_cookie(&state, &settings)?;
    with_session_cookie(
        (StatusCode::OK, Json(Value::Object(out))).into_response(),
        cookie,
    )
}

/// POST /session/password-reset-code/verify(.json): the emailed code
/// traded for a password reset token (User::CreatePasswordResetToken).
pub async fn redeem_password_reset_code(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    super::search::Peer(peer): super::search::Peer,
    uri: Uri,
    mode: Option<axum::Extension<crate::readonly::Mode>>,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if let Some(forbidden) = super::session::check_local_login_allowed(&state, &settings)? {
        return Ok(forbidden);
    }
    // rate_limit_login_code_verify
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    if let Err(refused) = crate::rate_limiter::perform_each(
        &state.pool,
        state.config.rate_limits,
        [
            RateLimiter::new(None, &format!("login-code-verify-hour-{ip}"), 30, 3600),
            RateLimiter::new(None, &format!("login-code-verify-min-{ip}"), 6, 60),
        ],
    )
    .await?
    {
        return Ok(refused.into_response(&state.i18n));
    }
    if !guardian
        .upcoming_change_enabled(&mut conn, &settings, "enable_local_logins_via_code")
        .await?
    {
        return Ok(super::topics::not_found_response(&state));
    }
    let invalid = || {
        (
            StatusCode::OK,
            [(header::CACHE_CONTROL, NO_STORE)],
            Json(json!({"error": state.i18n.t("email_login_code.invalid_code").unwrap_or("")})),
        )
            .into_response()
    };
    // login_code since Discourse 4da9aa0a50d (kept out of the logs).
    let code = params::string(&p, "login_code")
        .unwrap_or_default()
        .trim()
        .to_string();
    if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) {
        return Ok(invalid());
    }
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let mut tx = state.pool.begin().await?;
    let stored = crate::session::server::get(&mut tx, &session_id, RESET_CODE_KEY).await?;
    let login_code_id = stored.as_ref().and_then(|v| v["login_code_id"].as_i64());
    let user_id = stored.as_ref().and_then(|v| v["user_id"].as_i64());
    // fetch_login_code: an active password reset code.
    let login_code: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT id, email, code_hash FROM email_login_codes WHERE id = $1 AND purpose = 1 \
           AND consumed_at IS NULL AND expires_at > clock_timestamp() AND attempts < 5",
    )
    .bind(login_code_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((code_id, code_email, code_hash)) = login_code else {
        tx.commit().await?;
        return Ok(invalid());
    };
    // verify: one more attempt, reset on a match.
    let attempts: Option<i32> = sqlx::query_scalar(
        "UPDATE email_login_codes SET attempts = attempts + 1 WHERE id = $1 AND attempts < 5 RETURNING attempts",
    )
    .bind(code_id)
    .fetch_optional(&mut *tx)
    .await?;
    let matches = attempts.is_some()
        && accounts::hash_login_code(&code, &state.keys.secret_key_base) == code_hash;
    if !matches {
        tx.commit().await?;
        return Ok(invalid());
    }
    sqlx::query("UPDATE email_login_codes SET attempts = 0 WHERE id = $1")
        .bind(code_id)
        .execute(&mut *tx)
        .await?;
    // fetch_user: the real user the code was sent to.
    let user: Option<(i32, Option<String>, bool)> = sqlx::query_as(
        "SELECT u.id, (SELECT email FROM user_emails WHERE user_id = u.id AND \"primary\" LIMIT 1), \
                u.admin OR u.moderator \
         FROM users u WHERE u.id = $1 AND u.id > 0 AND NOT u.staged",
    )
    .bind(user_id.map(|v| v as i32))
    .fetch_optional(&mut *tx)
    .await?;
    let Some((uid, Some(email), staff)) = user.filter(|(_, e, _)| {
        e.as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case(&code_email))
    }) else {
        tx.commit().await?;
        return Ok(invalid());
    };
    // policy :can_write: `!Discourse.staff_writes_only_mode? || user.staff?`.
    if mode.is_some_and(|m| m.0.staff_writes_only) && !staff {
        tx.commit().await?;
        return Err(crate::readonly::ReadOnly.into());
    }
    let consumed = sqlx::query(
        "UPDATE email_login_codes SET consumed_at = clock_timestamp() WHERE id = $1 AND consumed_at IS NULL",
    )
    .bind(code_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if consumed != 1 {
        return Ok(invalid());
    }
    let token =
        accounts::create_email_token(&mut tx, uid, &email, token_scopes::PASSWORD_RESET).await?;
    crate::session::server::delete(&mut tx, &session_id, RESET_CODE_KEY).await?;
    tx.commit().await?;
    let cookie = session.set_cookie(&state, &settings)?;
    let response = (
        StatusCode::OK,
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(json!({
            "success": "OK",
            "redirect_url": format!("{}/u/password-reset/{token}", state.config.globals.relative_url_root()),
        })),
    )
        .into_response();
    with_session_cookie(response, cookie)
}

/// `render_json_error(message)`
fn json_error(status: StatusCode, errors: Vec<String>) -> Response {
    (status, Json(json!({"errors": errors}))).into_response()
}

/// PUT /u/password-reset/:token(.json): the token confirmed, the new
/// password set, every session ended, and the user logged in.
pub async fn password_reset_update(
    State(state): State<AppState>,
    axum::extract::Path(token): axum::extract::Path<String>,
    headers: HeaderMap,
    super::search::Peer(peer): super::search::Peer,
    uri: Uri,
    mode: Option<axum::Extension<crate::readonly::Mode>>,
    body: Bytes,
) -> Result<Response, AppError> {
    let token = token.strip_suffix(".json").unwrap_or(&token).to_string();
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "PUT") {
        return Ok(bad_csrf());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    drop(conn);
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let mut tx = state.pool.begin().await?;

    // password_reset_find_user(token, committing_change: true)
    let user_id = match confirm_email_token_with(
        &state,
        &mut tx,
        &settings,
        &token,
        token_scopes::PASSWORD_RESET,
        Confirm {
            invalidate_unverified_password: true,
            ..Confirm::default()
        },
    )
    .await?
    {
        Some(user_id) => {
            crate::session::server::set(
                &mut tx,
                &session_id,
                &format!("password-{token}"),
                &json!(user_id),
                crate::session::server::EXPIRY_SECONDS,
            )
            .await?;
            Some(user_id)
        }
        None => {
            match crate::session::server::get(&mut tx, &session_id, &format!("password-{token}"))
                .await?
            {
                Some(id) => {
                    let confirmed: Option<i32> = sqlx::query_scalar(
                    "SELECT user_id FROM email_tokens WHERE user_id = $1 AND token_hash = $2 AND scope = $3 AND confirmed",
                )
                .bind(id.as_i64().unwrap_or(0) as i32)
                .bind(accounts::hash_token(&token))
                .bind(token_scopes::PASSWORD_RESET)
                .fetch_optional(&mut *tx)
                .await?;
                    confirmed
                }
                None => None,
            }
        }
    };
    let Some(user_id) = user_id else {
        tx.commit().await?;
        return Err(crate::Unsupported("password reset with an unknown or used token").into());
    };
    // rate_limit_second_factor!(@user)
    if params::string(&p, "second_factor_token").is_some_and(|t| !t.trim().is_empty())
        || p.get("second_factor_token").is_some_and(Value::is_object)
    {
        let ip = crate::remote_ip::remote_ip(&headers, peer)?;
        let username: String = sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        if let Err(refused) = crate::rate_limiter::perform_each(
            &state.pool,
            state.config.rate_limits,
            [
                crate::rate_limiter::RateLimiter::new(
                    None,
                    &format!("second-factor-min-{ip}"),
                    6,
                    60,
                ),
                crate::rate_limiter::RateLimiter::new(
                    None,
                    &format!("second-factor-min-{username}"),
                    6,
                    60,
                ),
            ],
        )
        .await?
        {
            tx.commit().await?;
            return Ok(refused.into_response(&state.i18n));
        }
    }
    // `raise Discourse::ReadOnly if @staff_writes_only_mode && !@user&.staff?`,
    // the token's confirmation kept.
    if mode.is_some_and(|m| m.0.staff_writes_only) {
        let staff: bool = sqlx::query_scalar("SELECT admin OR moderator FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        if !staff {
            tx.commit().await?;
            return Err(crate::readonly::ReadOnly.into());
        }
    }
    // Unless this reset already passed it: authenticate_second_factor, its
    // failure an error on the user (on :user_second_factors for a security
    // key's, :security_keys otherwise, as Rails has them).
    let mut errors: Vec<(&str, &str)> = Vec::new();
    let mut error_message: Option<String> = None;
    let passed =
        crate::session::server::get(&mut tx, &session_id, &format!("second-factor-{token}"))
            .await?
            .is_some_and(|v| !v.is_null() && v != json!(false));
    if !passed {
        let enabled = crate::second_factor::Enabled::load(&mut tx, &settings, user_id).await?;
        let rp = crate::webauthn::RelyingParty::new(&state.config, &settings)?;
        let attempt = crate::second_factor::Attempt::new(&p, &state.config, &rp, &mut session);
        match crate::second_factor::authenticate(&mut tx, &state.i18n, user_id, &enabled, attempt)
            .await?
        {
            Ok(_) => {
                crate::session::server::set(
                    &mut tx,
                    &session_id,
                    &format!("second-factor-{token}"),
                    &json!(true),
                    crate::session::server::EXPIRY_SECONDS,
                )
                .await?;
            }
            Err(failure) => {
                errors.push(if failure["reason"] == "invalid_security_key" {
                    ("user_second_factors", "User second factors")
                } else {
                    ("security_keys", "Security keys")
                });
                error_message = failure["error"].as_str().map(str::to_string);
            }
        }
    }
    let password = params::string(&p, "password").unwrap_or_default();
    if password.trim().is_empty() || password.chars().count() > 200 {
        errors.push(("password", "Password"));
    }
    if !errors.is_empty() {
        // The JSON answer to a reset with errors.
        let (admin, email): (bool, Option<String>) = sqlx::query_as(
            "SELECT admin, (SELECT email FROM user_emails WHERE user_id = u.id AND \"primary\") \
             FROM users u WHERE id = $1",
        )
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
        let developer = state
            .config
            .globals
            .get("developer_emails")
            .zip(email.as_deref())
            .is_some_and(|(list, email)| list.split(',').any(|d| d.trim() == email));
        tx.commit().await?;
        let mut by_attribute = serde_json::Map::new();
        for (attribute, _) in &errors {
            by_attribute.insert((*attribute).into(), json!(["is invalid"]));
        }
        let friendly: Vec<String> = errors
            .iter()
            .map(|(_, label)| format!("{label} is invalid"))
            .collect();
        let cookie = session.set_cookie(&state, &settings)?;
        return with_session_cookie(
            (
                StatusCode::OK,
                [(header::CACHE_CONTROL, NO_STORE)],
                Json(json!({
                    "success": false,
                    "message": error_message,
                    "errors": by_attribute,
                    "friendly_messages": friendly,
                    "is_developer": developer,
                    "admin": admin,
                })),
            )
                .into_response(),
            cookie,
        );
    }
    #[derive(sqlx::FromRow)]
    struct Owner {
        admin: bool,
        moderator: bool,
        approved: bool,
        username: String,
        name: Option<String>,
        email: Option<String>,
        password_hash: Option<String>,
        password_salt: Option<String>,
        password_algorithm: Option<String>,
    }
    let owner: Owner = sqlx::query_as(
        "SELECT u.admin, u.moderator, u.approved, u.username, u.name, \
                (SELECT email FROM user_emails WHERE user_id = u.id AND \"primary\" LIMIT 1) AS email, \
                p.password_hash, p.password_salt, p.password_algorithm \
         FROM users u LEFT JOIN user_passwords p ON p.user_id = u.id WHERE u.id = $1",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    let current = match (
        &owner.password_hash,
        &owner.password_salt,
        &owner.password_algorithm,
    ) {
        (Some(h), Some(s), Some(a)) => Some((h.as_str(), s.as_str(), a.as_str())),
        _ => None,
    };
    let error = accounts::password_error(
        &settings,
        &password,
        &accounts::PasswordOwner {
            admin: owner.admin,
            username: &owner.username,
            name: owner.name.as_deref(),
            email: owner.email.as_deref(),
            current,
        },
    )?;
    if error.is_some() {
        return Err(crate::Unsupported("password reset error responses").into());
    }
    accounts::update_timezone_if_missing(
        &mut tx,
        user_id,
        params::string(&p, "timezone").as_deref(),
    )
    .await?;
    accounts::set_password(&mut tx, user_id, &password).await?;
    let revoke_apps =
        crate::ruby::cast_boolean(params::string(&p, "revoke_connected_apps").as_deref())
            == Some(true);
    let revoked =
        crate::session::credentials::revoke_after_password_change(&mut tx, user_id, revoke_apps)
            .await?;
    // Invite.invalidate_for_email: the invite link can't log in anymore.
    let Some(owner_email) = owner.email.as_deref() else {
        return Err(crate::Unsupported("a password reset for a user without an email").into());
    };
    crate::invites::invalidate_for_email(&mut tx, owner_email).await?;
    crate::session::server::delete(&mut tx, &session_id, &format!("password-{token}")).await?;
    crate::session::server::delete(&mut tx, &session_id, &format!("second-factor-{token}")).await?;
    if settings
        .get("delete_associated_accounts_on_password_reset")?
        .truthy()
    {
        let gone: Vec<i64> = sqlx::query_scalar(
            "DELETE FROM user_associated_accounts WHERE user_id = $1 RETURNING id",
        )
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await?;
        crate::user_avatar::associated_accounts_destroyed(&mut tx, &gone).await?;
    }
    // UserHistory.actions[:change_password]
    sqlx::query(
        "INSERT INTO user_histories (action, acting_user_id, target_user_id, details, admin_only, created_at, updated_at) \
         VALUES (67, $1, $1, $2, FALSE, clock_timestamp(), clock_timestamp())",
    )
    .bind(user_id)
    .bind(revoked.details())
    .execute(&mut *tx)
    .await?;
    // reset_csrf_token, then logon_after_password_reset.
    session.map.remove("_csrf_token");
    session.changed = true;
    let can_access = owner.admin
        || owner.moderator
        || owner.approved
        || !settings.get("must_approve_users")?.truthy();
    let mut cookies = Vec::new();
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    // An admin outside the IP allowlist is refused the logon
    // (3b829579941), the reset still done.
    let mut login_error: Option<String> = None;
    let message = if !can_access {
        "password_reset.success_unapproved"
    } else if crate::accounts::block_admin_login(
        &mut tx,
        &settings,
        &state.config.globals,
        user_id,
        &ip,
    )
    .await?
    {
        login_error = state.i18n.t_with(
            "login.admin_not_allowed_from_ip_address",
            &[("username", owner.username.as_str())],
        );
        "password_reset.success_unapproved"
    } else {
        let user_agent = headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let (token, unhashed) = crate::session::token::generate(
            &mut tx,
            user_id,
            &state.keys.secret_key_base,
            user_agent.as_deref(),
            &ip,
            Some(uri.path()),
        )
        .await?;
        crate::auth::session_confirmation::mark_fresh_login(
            &mut tx,
            &headers,
            &session_id,
            user_id,
            token.id,
            None,
        )
        .await?;
        crate::roles::bootstrap_first_admin(
            &mut tx,
            &state.i18n,
            &state.config.globals,
            &state.site_setting_defs,
            &settings,
            user_id,
            &ip,
        )
        .await?;
        crate::session::token::enforce_session_count_limit(
            &mut tx,
            user_id,
            settings.get("maximum_session_age")?.to_i(),
        )
        .await?;
        // log_on_user: user.logged_in, its web hooks.
        crate::web_hooks::enqueue_user_hooks(
            &mut tx,
            &crate::web_hooks::Payloads {
                settings: &settings,
                i18n: &state.i18n,
                config: &state.config,
            },
            "user_logged_in",
            user_id,
        )
        .await?;
        crate::plugins::narrative_bot::user_logged_in(&mut tx, &settings, user_id).await?;
        let session_user = crate::session::current::SessionUser::load(&mut tx, user_id)
            .await?
            .ok_or(crate::Unsupported("a user that vanished"))?;
        cookies.push(crate::session::current::auth_cookie(
            &state.keys,
            &settings,
            &session_user,
            &unhashed,
        )?);
        "password_reset.success"
    };
    // Wizard.user_requires_completion?: the first admin goes to the wizard,
    // unless refused the logon.
    let redirect_to = if login_error.is_none()
        && crate::wizard::requires_completion(&mut tx, &state.site_setting_defs, &settings, user_id)
            .await?
    {
        Some(format!(
            "{}/wizard",
            state.config.globals.relative_url_root()
        ))
    } else {
        None
    };
    tx.commit().await?;
    let mut response = (
        StatusCode::OK,
        [(header::CACHE_CONTROL, NO_STORE)],
        Json(json!({
            "success": true,
            "message": state.i18n.t(message).unwrap_or(""),
            "requires_approval": !can_access,
            "login_error": login_error,
            "redirect_to": redirect_to,
        })),
    )
        .into_response();
    for cookie in cookies {
        response.headers_mut().append(
            header::SET_COOKIE,
            cookie
                .parse()
                .map_err(|_| crate::Unsupported("an unencodable cookie"))?,
        );
    }
    let cookie = session.set_cookie(&state, &settings)?;
    with_session_cookie(response, cookie)
}

/// `EmailToken.confirm`'s options.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Confirm {
    /// `invalidate_unverified_password:`: what whoever registered the
    /// address could log in with goes, when they never confirmed it.
    pub invalidate_unverified_password: bool,
    /// `preserve_associated_account_id:`
    pub preserve_associated_account_id: Option<i64>,
    /// `InviteRedeemer.redemption_in_progress_for?(user.email)`
    pub redeeming: bool,
}

/// `User#unverified_registration?`: an account no one has shown to be the
/// address's owner's.
async fn unverified_registration(
    conn: &mut sqlx::PgConnection,
    user_id: i32,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT NOT u.active AND u.last_seen_at IS NULL \
            AND NOT EXISTS (SELECT 1 FROM email_tokens WHERE user_id = u.id AND confirmed) \
            AND NOT EXISTS (SELECT 1 FROM single_sign_on_records \
                            WHERE user_id = u.id AND external_email ~ '\\S') \
         FROM users u WHERE u.id = $1",
    )
    .bind(user_id)
    .fetch_one(conn)
    .await
}

/// `User#unverified_registration_password?`
pub(crate) async fn unverified_registration_password(
    conn: &mut sqlx::PgConnection,
    user_id: i32,
) -> Result<bool, sqlx::Error> {
    Ok(unverified_registration(&mut *conn, user_id).await?
        && sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM user_passwords WHERE user_id = $1)")
            .bind(user_id)
            .fetch_one(conn)
            .await?)
}

/// `EmailToken.confirm(token, scope:)`: an unconfirmed, unexpired token of
/// the scope (or none) confirmed, its user activated; the user's id.
pub(crate) async fn confirm_email_token(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    token: &str,
    scope: i32,
) -> Result<Option<i32>, AppError> {
    confirm_email_token_with(state, conn, settings, token, scope, Confirm::default()).await
}

/// The same with options.
pub(crate) async fn confirm_email_token_with(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    token: &str,
    scope: i32,
    how: Confirm,
) -> Result<Option<i32>, AppError> {
    if token.is_empty() {
        return Ok(None);
    }
    let valid_hours = settings.get("email_token_valid_hours")?.to_i();
    // confirmable: read again once the user is locked, for the address may
    // have been changed meanwhile, and its tokens gone with it.
    let mut found: Option<(i32, i32, String)> = None;
    for _ in 0..2 {
        if let Some((_, user_id, _)) = &found {
            sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
                .bind(user_id)
                .execute(&mut *conn)
                .await?;
        }
        found = sqlx::query_as(
            "SELECT id, user_id, email FROM email_tokens \
             WHERE token_hash = $1 AND NOT confirmed AND NOT expired \
               AND created_at >= now() - make_interval(hours => $2) AND (scope = $3 OR scope IS NULL) \
             ORDER BY (scope = $3) DESC NULLS LAST LIMIT 1",
        )
        .bind(accounts::hash_token(token))
        .bind(valid_hours as i32)
        .bind(scope)
        .fetch_optional(&mut *conn)
        .await?;
        if found.is_none() {
            return Ok(None);
        }
    }
    let Some((id, user_id, email)) = found else {
        return Ok(None);
    };
    // The address must still be one of theirs.
    let theirs: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM user_emails WHERE user_id = $1 AND email = $2)",
    )
    .bind(user_id)
    .bind(&email)
    .fetch_one(&mut *conn)
    .await?;
    if !theirs {
        return Ok(None);
    }
    if how.invalidate_unverified_password && unverified_registration(&mut *conn, user_id).await? {
        sqlx::query("DELETE FROM user_passwords WHERE user_id = $1")
            .bind(user_id)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "DELETE FROM user_associated_accounts WHERE user_id = $1 AND id IS DISTINCT FROM $2",
        )
        .bind(user_id)
        .bind(how.preserve_associated_account_id)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        "UPDATE email_tokens SET confirmed = TRUE, updated_at = clock_timestamp() WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *conn)
    .await?;
    let (active, primary): (bool, Option<String>) = sqlx::query_as(
        "SELECT active, (SELECT email FROM user_emails WHERE user_id = u.id AND \"primary\" LIMIT 1) \
         FROM users u WHERE id = $1",
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    if primary.as_deref() != Some(email.as_str()) {
        return Err(crate::Unsupported("confirming a token for another address").into());
    }
    if settings.get("must_approve_users")?.truthy() {
        return Err(
            crate::Unsupported("reviewables for confirmed users (must_approve_users)").into(),
        );
    }
    sqlx::query(
        "DELETE FROM user_custom_fields WHERE user_id = $1 AND name = 'activation_reminder'",
    )
    .bind(user_id)
    .execute(&mut *conn)
    .await?;
    if !active {
        crate::signup::activate_user(&mut *conn, settings, user_id).await?;
    } else {
        // user.save! with nothing changed still runs after_save.
        crate::signup::refresh_gravatar(&mut *conn, settings, user_id).await?;
    }
    // set_automatic_groups
    let host = crate::pretty_text::Host::from_state(state);
    let promotion = crate::promotion::Ctx {
        settings,
        i18n: &state.i18n,
        host: &host,
        config: &state.config,
    };
    let cx = crate::group_manager::Cx {
        state,
        promotion: &promotion,
    };
    crate::group_manager::set_automatic_groups(conn, &cx, user_id).await?;
    // DiscourseEvent :user_confirmed_email: its web hooks.
    let payloads = crate::web_hooks::Payloads {
        settings,
        i18n: &state.i18n,
        config: &state.config,
    };
    crate::web_hooks::enqueue_user_hooks(conn, &payloads, "user_confirmed_email", user_id).await?;
    let invited: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM invited_users WHERE user_id = $1)")
            .bind(user_id)
            .fetch_one(&mut *conn)
            .await?;
    if scope == token_scopes::SIGNUP && !how.redeeming && !invited {
        Box::pin(super::invite_redeem::redeem_for_existing_user(
            conn, state, settings, user_id,
        ))
        .await?;
    } else {
        super::invite_grants::complete_private_topic_grants_for(
            conn, state, settings, user_id, true, None,
        )
        .await?;
    }
    Ok(Some(user_id))
}

/// `HONEYPOT_KEY` and `CHALLENGE_KEY` in the server session.
const HONEYPOT_KEY: &str = "HONEYPOT_KEY";
const CHALLENGE_KEY: &str = "CHALLENGE_KEY";

/// `server_session[key] ||= SecureRandom.hex`
async fn server_session_value(
    conn: &mut sqlx::PgConnection,
    session_id: &str,
    key: &str,
) -> Result<String, AppError> {
    if let Some(v) = crate::session::server::get(&mut *conn, session_id, key)
        .await?
        .and_then(|v| v.as_str().map(str::to_string))
    {
        return Ok(v);
    }
    let value = accounts::random_hex();
    crate::session::server::set(
        &mut *conn,
        session_id,
        key,
        &json!(value),
        crate::session::server::EXPIRY_SECONDS,
    )
    .await?;
    Ok(value)
}

/// `honeypot_or_challenge_fails?(params)`
pub(crate) async fn honeypot_or_challenge_fails(
    conn: &mut sqlx::PgConnection,
    session_id: &str,
    p: &Map<String, Value>,
) -> Result<bool, AppError> {
    let honeypot = server_session_value(&mut *conn, session_id, HONEYPOT_KEY).await?;
    if params::string(p, "password_confirmation").as_deref() != Some(honeypot.as_str()) {
        return Ok(true);
    }
    let challenge = server_session_value(&mut *conn, session_id, CHALLENGE_KEY).await?;
    let reversed: String = challenge.chars().rev().collect();
    Ok(params::string(p, "challenge").as_deref() != Some(reversed.as_str()))
}

/// GET /session/hp(.json): the honeypot value and challenge signup and
/// activation must echo back.
pub async fn honeypot(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let value = server_session_value(&mut conn, &session_id, HONEYPOT_KEY).await?;
    let challenge = server_session_value(&mut conn, &session_id, CHALLENGE_KEY).await?;
    let cookie = session.set_cookie(&state, &settings)?;
    with_session_cookie(
        Json(json!({
            "value": value,
            "challenge": challenge,
            "expires_in": crate::session::server::EXPIRY_SECONDS,
        }))
        .into_response(),
        cookie,
    )
}

/// POST /u(.json): users#create for a local signup (no CSRF check).
pub async fn create_user(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    super::search::Peer(peer): super::search::Peer,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    drop(conn);
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let mut tx = state.pool.begin().await?;
    // `is_api?`: an admin API key's request (not a user API key's).
    let api = guardian.is_authenticated()
        && headers.contains_key(crate::session::api_key::HEADER_API_KEY);
    let admin_api = api && guardian.is_admin();
    // respond_to_suspicious_request runs before the action's own checks;
    // an admin's API request is never suspicious, and no API request has
    // a honeypot to fail.
    if !admin_api
        && ((!api && honeypot_or_challenge_fails(&mut tx, &session_id, &p).await?)
            || settings.get("invite_only")?.truthy())
    {
        tx.commit().await?;
        let email = params::string(&p, "email").unwrap_or_default();
        let message = state
            .i18n
            .t_with("login.activate_email", &[("email", &email)])
            .unwrap_or_default();
        let cookie = session.set_cookie(&state, &settings)?;
        return with_session_cookie(
            Json(json!({"success": true, "active": false, "message": message})).into_response(),
            cookie,
        );
    }
    // The plugins' before actions (discourse-captcha's check_captcha),
    // on a connection of their own: what they take out of the server
    // session stays out whatever the signup does.
    let refusal = {
        let mut conn = state.pool.acquire().await?;
        crate::plugins::users_create_refusal(&mut conn, &state, &settings, &session_id).await?
    };
    if let Some(key) = refusal {
        tx.commit().await?;
        let message = state.i18n.t(key).unwrap_or(key);
        let cookie = session.set_cookie(&state, &settings)?;
        return with_session_cookie(
            Json(json!({"success": false, "message": message})).into_response(),
            cookie,
        );
    }
    if guardian.is_authenticated() && !api {
        return Ok(super::search::invalid_access(&state));
    }
    let Some(email) = params::string(&p, "email").filter(|e| !e.is_empty()) else {
        return Ok(param_missing("email"));
    };
    let Some(username) = params::string(&p, "username").filter(|u| !u.is_empty()) else {
        return Ok(param_missing("username"));
    };
    // params.require(:invite_code) if SiteSetting.require_invite_code
    let invite_code = params::string(&p, "invite_code").filter(|c| !c.is_empty());
    if settings.get("invite_code")?.presence().is_some() && invite_code.is_none() {
        return Ok(param_missing("invite_code"));
    }
    let name = params::string(&p, "name");
    let password = params::string(&p, "password");
    let locale = params::string(&p, "locale");
    let timezone = params::string(&p, "timezone");
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    // UserAuthenticator: the external login the callback kept.
    let mut enrollment_proof_expires_at: Option<i64> = None;
    let auth = match crate::session::server::get(&mut tx, &session_id, "authentication").await? {
        Some(data @ Value::Object(_)) => {
            enrollment_proof_expires_at = data["enrollment_proof_expires_at"].as_i64();
            Some(crate::auth::managed::AuthResult::from_session_data(&data))
        }
        _ => None,
    };
    let provides_groups = match auth.as_ref().and_then(|a| a.authenticator_name.as_deref()) {
        Some(name) => {
            // has_authenticator?: the login must still be enabled.
            if !crate::auth::enabled(&settings)?
                .iter()
                .any(|p| p.name == name)
            {
                return Ok(super::search::invalid_access_with(
                    &state,
                    "authenticator_not_found",
                ));
            }
            super::omniauth::provides_groups(&settings, name)?
        }
        None => false,
    };
    // user_params: an admin's API request may set active and staged
    // (approved is crate::signup's approval, not ported), never for a
    // developer's email.
    let developer = crate::roles::is_developer(&state.config.globals, &email);
    let permitted_flag = |key: &str| {
        admin_api
            && !developer
            && crate::ruby::cast_boolean(p.get(key).and_then(params::scalar).as_deref())
                == Some(true)
    };
    if admin_api && !developer && p.get("approved").is_some() {
        return Err(crate::Unsupported("approved at signup").into());
    }
    let full_access_key =
        admin_api && crate::session::api_key::full_access(&mut tx, &headers).await?;
    let created = crate::signup::create(
        &mut tx,
        &settings,
        &state.i18n,
        &state,
        &crate::signup::Signup {
            name: name.as_deref(),
            email: &email,
            password: password.as_deref(),
            username: &username,
            locale: locale.as_deref(),
            timezone: timezone.as_deref(),
            ip: &ip,
            user_fields: p.get("user_fields"),
            auth: auth.as_ref().map(|a| (a, provides_groups)),
            invite_code: invite_code.as_deref(),
            api,
            admin_api,
            full_access_key,
            external_ids: p.get("external_ids").and_then(Value::as_object),
            active: permitted_flag("active"),
            staged: permitted_flag("staged"),
        },
    )
    .await?;
    // authentication.finish: the kept login forgotten, the session marked
    // as authenticated with OAuth.
    let finish_auth = |session: &mut crate::session::forum::ForumSession| {
        if auth.is_some() {
            session.map.insert(
                "authenticated_with_oauth".into(),
                crate::session::cookie::Scalar::Bool(true),
            );
            session.changed = true;
        }
    };
    let mut extra_cookies: Vec<String> = Vec::new();
    let body = match created {
        crate::signup::Created::Json(body) => {
            tx.commit().await?;
            body
        }
        crate::signup::Created::Forbidden => {
            tx.commit().await?;
            return Ok(StatusCode::FORBIDDEN.into_response());
        }
        crate::signup::Created::InvalidAccess => {
            tx.commit().await?;
            return Ok(super::search::invalid_access(&state));
        }
        crate::signup::Created::Active {
            user_id,
            authenticated,
        } => {
            if authenticated {
                crate::session::server::delete(&mut tx, &session_id, "authentication").await?;
                finish_auth(&mut session);
                // confirm_email: user.activate.
                user_activate(&state, &mut tx, &settings, user_id, &email).await?;
            }
            // activation.finish: LoginActivator.
            let (token_id, cookie) = crate::session::login::log_on_user_with_token(
                &state,
                &settings,
                &mut tx,
                &headers,
                peer,
                uri.path(),
                user_id,
                true,
            )
            .await?;
            extra_cookies.push(cookie);
            // The provider's verified address proves a fresh login until
            // the callback's five minutes run out.
            crate::auth::session_confirmation::mark_fresh_login(
                &mut tx,
                &headers,
                &session_id,
                user_id,
                token_id,
                enrollment_proof_expires_at.filter(|_| authenticated),
            )
            .await?;
            if settings.get("send_welcome_message")?.truthy() {
                crate::jobs::enqueue(
                    &mut tx,
                    "send_system_message",
                    json!({"user_id": user_id, "message_type": "welcome_user"}),
                )
                .await?;
            }
            crate::accounts::update_timezone_if_missing(&mut tx, user_id, timezone.as_deref())
                .await?;
            crate::session::server::delete(&mut tx, &session_id, HONEYPOT_KEY).await?;
            crate::session::server::delete(&mut tx, &session_id, CHALLENGE_KEY).await?;
            // The request's I18n.locale: the acting user's effective_locale
            // (an API request's key user) when it is their own.
            let mut own_locale: Option<String> = None;
            if let Some(acting) = guardian.user_id() {
                let own = sqlx::query_scalar::<_, Option<String>>(
                    "SELECT locale FROM users WHERE id = $1",
                )
                .bind(acting)
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
                let effective = settings.effective_locale(own.as_deref())?;
                own_locale = own.filter(|l| *l == effective);
            }
            let message = match own_locale.as_deref() {
                Some(l) => state.i18n.locale(l).t("login.active"),
                None => state.i18n.t("login.active"),
            }
            .unwrap_or_default()
            .to_string();
            crate::session::server::set(
                &mut tx,
                &session_id,
                "user_created_message",
                &json!(message),
                crate::session::server::EXPIRY_SECONDS,
            )
            .await?;
            // `user.activate if user.active?`
            user_activate(&state, &mut tx, &settings, user_id, &email).await?;
            tx.commit().await?;
            session.map.insert(
                "activate_user".into(),
                crate::session::cookie::Scalar::Int(user_id.into()),
            );
            session.changed = true;
            let mut body = json!({"success": true, "active": true, "message": message});
            if !settings.get("hide_email_address_taken")?.truthy() {
                body["user_id"] = json!(user_id);
            }
            body
        }
        crate::signup::Created::Signed { user_id, body } => {
            if auth.is_some() {
                crate::session::server::delete(&mut tx, &session_id, "authentication").await?;
            }
            finish_auth(&mut session);
            crate::session::server::delete(&mut tx, &session_id, HONEYPOT_KEY).await?;
            crate::session::server::delete(&mut tx, &session_id, CHALLENGE_KEY).await?;
            crate::session::server::set(
                &mut tx,
                &session_id,
                "user_created_message",
                &body["message"],
                crate::session::server::EXPIRY_SECONDS,
            )
            .await?;
            tx.commit().await?;
            session.map.insert(
                "activate_user".into(),
                crate::session::cookie::Scalar::Int(user_id.into()),
            );
            session.changed = true;
            body
        }
    };
    let cookie = session.set_cookie(&state, &settings)?;
    let mut response = with_session_cookie(Json(body).into_response(), cookie)?;
    for c in extra_cookies {
        response.headers_mut().append(
            header::SET_COOKIE,
            c.parse()
                .map_err(|_| crate::Unsupported("an unencodable cookie"))?,
        );
    }
    Ok(response)
}

/// `User#activate`: a signup token for the email, confirmed.
async fn user_activate(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    user_id: i32,
    email: &str,
) -> Result<(), AppError> {
    let token = crate::accounts::create_email_token(
        &mut *conn,
        user_id,
        &email.to_lowercase(),
        token_scopes::SIGNUP,
    )
    .await?;
    confirm_email_token(state, conn, settings, &token, token_scopes::SIGNUP).await?;
    Ok(())
}

/// PUT /u/activate-account/:token(.json): the signup token confirmed, the
/// user activated and logged in.
pub async fn perform_account_activation(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path(token): axum::extract::Path<String>,
    headers: HeaderMap,
    super::search::Peer(peer): super::search::Peer,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let token = token.strip_suffix(".json").unwrap_or(&token).to_string();
    // The route's `constraints: { token: /[0-9a-f]+/ }`: no route otherwise.
    if token.is_empty()
        || !token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Ok(super::topics::not_found_response(&state));
    }
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "PUT") {
        return Ok(bad_csrf());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    drop(conn);
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let mut tx = state.pool.begin().await?;
    if honeypot_or_challenge_fails(&mut tx, &session_id, &p).await? {
        tx.commit().await?;
        return Ok(super::search::invalid_access(&state));
    }
    if guardian.is_authenticated() {
        tx.commit().await?;
        return Ok(super::topics::not_found_response(&state));
    }
    let Some(user_id) =
        confirm_email_token(&state, &mut tx, &settings, &token, token_scopes::SIGNUP).await?
    else {
        tx.commit().await?;
        return Ok(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            vec![
                state
                    .i18n
                    .t("activation.already_done")
                    .unwrap_or("")
                    .to_string(),
            ],
        ));
    };
    let username: String = sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    if accounts::block_admin_login(&mut tx, &settings, &state.config.globals, user_id, &ip).await? {
        tx.commit().await?;
        return Ok(json_error(
            StatusCode::FORBIDDEN,
            state
                .i18n
                .t_with(
                    "login.admin_not_allowed_from_ip_address",
                    &[("username", username.as_str())],
                )
                .into_iter()
                .collect(),
        ));
    }
    // A second factor is asked for by the login page, not skipped here.
    if crate::second_factor::Enabled::load(&mut tx, &settings, user_id)
        .await?
        .any()
    {
        tx.commit().await?;
        return Ok(Json(json!({
            "success": "OK",
            "redirect_to": format!("{}/login", state.config.globals.relative_url_root()),
            "needs_approval": false,
        }))
        .into_response());
    }
    let session_user = crate::session::current::SessionUser::load(&mut tx, user_id)
        .await?
        .ok_or(crate::Unsupported("a user that vanished"))?;
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let (token, unhashed) = crate::session::token::generate(
        &mut tx,
        user_id,
        &state.keys.secret_key_base,
        user_agent.as_deref(),
        &ip,
        Some(uri.path()),
    )
    .await?;
    crate::auth::session_confirmation::mark_fresh_login(
        &mut tx,
        &headers,
        &session_id,
        user_id,
        token.id,
        None,
    )
    .await?;
    crate::roles::bootstrap_first_admin(
        &mut tx,
        &state.i18n,
        &state.config.globals,
        &state.site_setting_defs,
        &settings,
        user_id,
        &ip,
    )
    .await?;
    crate::session::token::enforce_session_count_limit(
        &mut tx,
        user_id,
        settings.get("maximum_session_age")?.to_i(),
    )
    .await?;
    // log_on_user: user.logged_in, its web hooks.
    crate::web_hooks::enqueue_user_hooks(
        &mut tx,
        &crate::web_hooks::Payloads {
            settings: &settings,
            i18n: &state.i18n,
            config: &state.config,
        },
        "user_logged_in",
        user_id,
    )
    .await?;
    crate::plugins::narrative_bot::user_logged_in(&mut tx, &settings, user_id).await?;
    let auth =
        crate::session::current::auth_cookie(&state.keys, &settings, &session_user, &unhashed)?;
    // cookies.delete(:destination_url), else the topic of the invite the
    // user came in by: a browser changed on the way loses the cookie.
    let cookie_value = |name: &str| {
        crate::session::current::cookie(&headers, name).map(|v| {
            form_urlencoded::parse(format!("v={v}").as_bytes())
                .next()
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        })
    };
    let base_path = state.config.globals.relative_url_root();
    let mut spent: Vec<&str> = Vec::new();
    let mut destination = cookie_value("destination_url");
    if destination.is_some() {
        spent.push("destination_url");
    }
    if destination.as_deref().is_none_or(crate::ruby::is_blank) {
        let invite_id: Option<i32> = sqlx::query_scalar(
            "SELECT i.id FROM invites i JOIN invited_users iu ON iu.invite_id = i.id \
             WHERE iu.user_id = $1 AND i.deleted_at IS NULL ORDER BY i.id LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        destination = None;
        if let Some(id) = invite_id
            && let Some(invite) = crate::invites::Invite::find(&mut tx, id).await?
        {
            destination = super::invite_redeem::visible_topic_path(
                &mut tx, &state, &settings, &invite, user_id,
            )
            .await?;
        }
    }
    // Wizard.user_requires_completion?: the first admin goes to the wizard.
    let redirect_to = if crate::wizard::requires_completion(
        &mut tx,
        &state.site_setting_defs,
        &settings,
        user_id,
    )
    .await?
    {
        Some(format!("{base_path}/wizard"))
    } else if destination.is_some() {
        destination
    } else if settings.get("enable_discourse_connect_provider")?.truthy()
        && let Some(payload) = cookie_value("sso_payload")
    {
        spent.push("sso_payload");
        Some(format!("{base_path}/session/sso_provider?{payload}"))
    } else {
        None
    };
    tx.commit().await?;
    let mut response = with_session_cookie(
        Json(json!({"success": "OK", "redirect_to": redirect_to, "needs_approval": false}))
            .into_response(),
        Some(auth),
    )?;
    for name in spent {
        response.headers_mut().append(
            header::SET_COOKIE,
            header::HeaderValue::from_str(&format!(
                "{name}=; path={}; max-age=0; expires=Thu, 01 Jan 1970 00:00:00 GMT",
                if base_path.is_empty() { "/" } else { base_path }
            ))?,
        );
    }
    let cookie = session.set_cookie(&state, &settings)?;
    with_session_cookie(response, cookie)
}

/// `SessionController::ACTIVATE_USER_KEY`: the account a signup or a
/// refused login left in the session.
pub(crate) const ACTIVATE_USER_KEY: &str = "activate_user";

/// The account the activation endpoints act on.
#[derive(sqlx::FromRow)]
struct ActivationUser {
    id: i32,
    active: bool,
    approved: bool,
    admin: bool,
    username_lower: String,
    name: Option<String>,
    email: Option<String>,
    from_staged: bool,
}

const ACTIVATION_USER: &str = "SELECT u.id, u.active, u.approved, u.admin, u.username_lower, u.name, \
       (SELECT email FROM user_emails WHERE user_id = u.id AND \"primary\" LIMIT 1) AS email, \
       EXISTS (SELECT 1 FROM user_custom_fields WHERE user_id = u.id AND name = 'from_staged' AND value = 't') AS from_staged \
     FROM users u";

/// `User.find_by_username_or_email(login)` (system and anonymous users
/// too): by any of the user's emails when the login has an `@`, else by
/// username.
async fn activation_user_by_login(
    conn: &mut sqlx::PgConnection,
    login: &str,
) -> Result<Option<ActivationUser>, AppError> {
    let user = if login.contains('@') {
        sqlx::query_as(&format!(
            "{ACTIVATION_USER} WHERE u.id = (SELECT e.user_id FROM user_emails e WHERE lower(e.email) = $1 \
             ORDER BY e.user_id LIMIT 1)"
        ))
        .bind(login.to_lowercase())
        .fetch_optional(&mut *conn)
        .await?
    } else {
        sqlx::query_as(&format!("{ACTIVATION_USER} WHERE u.username_lower = $1"))
            .bind(accounts::normalize_username(login)?)
            .fetch_optional(&mut *conn)
            .await?
    };
    Ok(user)
}

/// `@user.email_tokens.create!(email: @user.email, scope: signup)` and
/// `EmailToken.enqueue_signup_email(token, to_address: @user.email)`:
/// the signup's activation email again, the earlier signup tokens expired.
async fn send_signup_email(
    conn: &mut sqlx::PgConnection,
    user_id: i32,
    email: &str,
) -> Result<(), AppError> {
    let token =
        accounts::create_email_token(&mut *conn, user_id, email, token_scopes::SIGNUP).await?;
    crate::jobs::enqueue(
        &mut *conn,
        "critical_user_email",
        json!({"type": "signup", "user_id": user_id, "email_token": token, "to_address": email}),
    )
    .await?;
    Ok(())
}

/// POST /u/action/send_activation_email(.json): another activation email
/// for the account the session names (any account, for staff). An empty
/// 200; no account is a 404, another's or a site that approves its users
/// a 403, an activated one a 409.
pub async fn send_activation_email(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    super::search::Peer(peer): super::search::Peer,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let staff = guardian.is_staff();
    if !staff {
        let ip = crate::remote_ip::remote_ip(&headers, peer)?;
        if let Err(refused) = crate::rate_limiter::perform_each(
            &state.pool,
            state.config.rate_limits,
            [
                RateLimiter::new(None, &format!("activate-hr-{ip}"), 30, 3600),
                RateLimiter::new(None, &format!("activate-min-{ip}"), 6, 60),
            ],
        )
        .await?
        {
            return Ok(refused.into_response(&state.i18n));
        }
    }
    if settings.get("must_approve_users")?.truthy() {
        return Ok(super::search::invalid_access(&state));
    }
    let user = match params::string(&p, "username").filter(|u| !u.trim().is_empty()) {
        Some(login) => activation_user_by_login(&mut conn, &login).await?,
        None => None,
    };
    let Some(user) = user else {
        return Ok(super::topics::not_found_response(&state));
    };
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_user = match session.map.get(ACTIVATE_USER_KEY) {
        Some(crate::session::cookie::Scalar::Int(id)) => Some(*id),
        _ => None,
    };
    if !staff && session_user != Some(i64::from(user.id)) {
        return Ok(super::search::invalid_access(&state));
    }
    if session.map.remove(ACTIVATE_USER_KEY).is_some() {
        session.changed = true;
    }
    let cookie = session.set_cookie(&state, &settings)?;
    if user.active
        && super::session::email_confirmed(&mut conn, user.id, user.email.as_deref()).await?
    {
        return with_session_cookie(
            json_error(
                StatusCode::CONFLICT,
                vec![
                    state
                        .i18n
                        .t("activation.activated")
                        .unwrap_or_default()
                        .to_string(),
                ],
            ),
            cookie,
        );
    }
    let Some(email) = user.email.as_deref() else {
        return Err(crate::Unsupported("an activation email for a user without an email").into());
    };
    let mut tx = state.pool.begin().await?;
    send_signup_email(&mut tx, user.id, email).await?;
    tx.commit().await?;
    // `render body: nil`
    with_session_cookie(StatusCode::OK.into_response(), cookie)
}

/// PUT /u/update-activation-email(.json): another address for an account
/// that is not active yet, named by the session or by a username and its
/// password, and the activation email sent there. The tokens sent to the
/// old address are gone with it (UserEmail#destroy_email_tokens).
pub async fn update_activation_email(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    super::search::Peer(peer): super::search::Peer,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "PUT") {
        return Ok(bad_csrf());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let enabled = state.config.rate_limits;
    let hourly = |key: String| RateLimiter::new(None, &key, 5, 3600);
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    if let Err(refused) = hourly(format!("activate-edit-email-hr-{ip}"))
        .performed(&state.pool, enabled)
        .await?
    {
        return Ok(refused.into_response(&state.i18n));
    }
    let session = crate::session::forum::load_forum_session(&state, &headers);
    let session_user = match session.map.get(ACTIVATE_USER_KEY) {
        Some(crate::session::cookie::Scalar::Int(id)) => Some(id.to_string()),
        Some(crate::session::cookie::Scalar::Str(id)) => Some(id.clone()),
        _ => None,
    };
    let username = match p.get("username") {
        None | Some(Value::Null) => None,
        Some(v) => match params::scalar(v) {
            Some(u) => Some(u).filter(|u| !u.trim().is_empty()),
            None => return Err(crate::Unsupported("a username that isn't a string").into()),
        },
    };
    let user = if let Some(username) = username {
        if let Err(refused) = hourly(format!("activate-edit-email-hr-username-{username}"))
            .performed(&state.pool, enabled)
            .await?
        {
            return Ok(refused.into_response(&state.i18n));
        }
        let Some(user) = activation_user_by_login(&mut conn, &username).await? else {
            return Ok(super::search::invalid_access(&state));
        };
        let has_password: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM user_passwords WHERE user_id = $1)")
                .bind(user.id)
                .fetch_one(&mut *conn)
                .await?;
        if !has_password {
            return Ok(super::search::invalid_access(&state));
        }
        let Some(password) = params::string(&p, "password") else {
            return Err(crate::Unsupported(
                "update_activation_email with a username and no password (NoMethodError)",
            )
            .into());
        };
        let check = crate::session::token::confirm_password(&mut conn, user.id, &password)
            .await
            .map_err(|e| match e {
                crate::session::token::PasswordError::Db(e) => AppError::from(e),
                crate::session::token::PasswordError::Unsupported(u) => AppError::from(u),
            })?;
        if !check.is_some_and(|c| c.matches) {
            return Ok(super::search::invalid_access(&state));
        }
        Some(user)
    } else if let Some(key) = session_user {
        if let Err(refused) = hourly(format!("activate-edit-email-hr-user-key-{key}"))
            .performed(&state.pool, enabled)
            .await?
        {
            return Ok(refused.into_response(&state.i18n));
        }
        // `user_key.to_i`
        match i32::try_from(crate::ruby::to_i(&key)) {
            Ok(id) => {
                sqlx::query_as(&format!("{ACTIVATION_USER} WHERE u.id = $1"))
                    .bind(id)
                    .fetch_optional(&mut *conn)
                    .await?
            }
            Err(_) => None,
        }
    } else {
        None
    };
    let Some(user) = user.filter(|u| !u.active && !guardian.is_authenticated() && !u.from_staged)
    else {
        return Ok(super::search::invalid_access(&state));
    };
    drop(conn);

    let mut tx = state.pool.begin().await?;
    // @user.lock!: an account activated meanwhile keeps its address.
    let (active, seen, deactivated): (bool, bool, bool) = sqlx::query_as(
        "SELECT active, last_seen_at IS NOT NULL, \
                EXISTS (SELECT 1 FROM user_histories WHERE action = 39 AND target_user_id = users.id) \
         FROM users WHERE id = $1 FOR UPDATE",
    )
    .bind(user.id)
    .fetch_one(&mut *tx)
    .await?;
    if active {
        return Ok(super::search::invalid_access(&state));
    }
    // One used before (UserHistory.actions[:deactivate_user]) comes back
    // with the address it had, whoever knows its password.
    if seen || deactivated {
        return Ok(super::search::invalid_access_with(
            &state,
            "activation.email_change_not_allowed",
        ));
    }
    let Some((email_id, old_email)): Option<(i32, String)> = sqlx::query_as(
        "SELECT id, email FROM user_emails WHERE user_id = $1 AND \"primary\" LIMIT 1",
    )
    .bind(user.id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(crate::Unsupported("an activation email for a user without an email").into());
    };
    let revoke_approval = settings.get("must_approve_users")?.truthy()
        && user.approved
        && super::session::email_confirmed(&mut tx, user.id, Some(&old_email)).await?;

    // primary_email.save: UserEmail's validations, in their order.
    let given = params::string(&p, "email");
    let email = given.as_deref().unwrap_or("").trim().to_lowercase();
    let mut errors: Vec<String> = Vec::new();
    if email.trim().is_empty() {
        errors.push(format!(
            "Email {}",
            state
                .i18n
                .t("errors.messages.blank")
                .unwrap_or("can't be blank")
        ));
    }
    // The address validated and looked up only when it changes.
    let changed = email != old_email;
    if changed {
        errors.extend(
            crate::email_updater::email_validator_errors(&mut tx, &settings, &state.i18n, &email)
                .await?,
        );
        let normalized = crate::signup::normalize_email(&email);
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM user_emails WHERE id <> $1 \
               AND (lower(email) = $2 OR ($4 AND lower(normalized_email) = $3)))",
        )
        .bind(email_id)
        .bind(&email)
        .bind(&normalized)
        .bind(settings.get("normalize_emails")?.truthy())
        .fetch_one(&mut *tx)
        .await?;
        if taken {
            errors.push(format!(
                "Email {}",
                state
                    .i18n
                    .t("errors.messages.taken")
                    .unwrap_or("has already been taken")
            ));
        }
    }
    if !errors.is_empty() {
        // The screened address's match stays recorded.
        tx.commit().await?;
        return Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, errors));
    }
    if changed {
        // What an invite gave was for the address it was redeemed with.
        let invited: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM invited_users WHERE user_id = $1)")
                .bind(user.id)
                .fetch_one(&mut *tx)
                .await?;
        if invited {
            return Ok(super::search::invalid_access_with(
                &state,
                "activation.email_change_not_allowed_after_invite",
            ));
        }
        crate::email_updater::destroy_email_tokens(&mut tx, &old_email).await?;
        let normalized = Some(crate::signup::normalize_email(&email)).filter(|n| !n.is_empty());
        sqlx::query(
            "UPDATE user_emails SET email = $2, normalized_email = $3, updated_at = clock_timestamp() WHERE id = $1",
        )
        .bind(email_id)
        .bind(&email)
        .bind(normalized)
        .execute(&mut *tx)
        .await?;
    }
    // An automatic approval goes with an address that wouldn't get one;
    // a staff member's stands.
    let auto_approved: bool = settings.get("must_approve_users")?.truthy()
        && sqlx::query_scalar(
            "SELECT approved AND COALESCE(approved_by_id, -1) = -1 FROM users WHERE id = $1",
        )
        .bind(user.id)
        .fetch_one(&mut *tx)
        .await?;
    if revoke_approval || (auto_approved && !crate::signup::can_auto_approve(&settings, &email)?) {
        sqlx::query(
            "UPDATE users SET approved = FALSE, approved_by_id = NULL, approved_at = NULL, \
             updated_at = clock_timestamp() WHERE id = $1",
        )
        .bind(user.id)
        .execute(&mut *tx)
        .await?;
        crate::user_updater::after_save(
            &mut tx,
            &settings,
            user.id,
            // Never an active admin: the account is not active.
            user.admin && user.active,
            &user.username_lower,
            user.name.as_deref(),
        )
        .await?;
    }
    send_signup_email(&mut tx, user.id, &email).await?;
    tx.commit().await?;
    Ok(Json(json!({"success": "OK"})).into_response())
}
