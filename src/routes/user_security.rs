//! The preferences security endpoints: UsersController#trusted_session,
//! #confirm_session (a password, a passkey or an emailed code, with
//! #send_confirm_session_email_code and the second factor after a code,
//! #complete_confirm_session_second_factor), #list_second_factors
//! (the second factor page's lists; adding, editing and removing them is
//! 155's), #remove_password and #revoke_auth_token, and
//! CalendarSubscriptionsController (the calendar tab's private feed URLs).

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::search::Peer;
use super::session::{bad_csrf, csrf_ok};
use crate::auth::session_confirmation::{self as confirmation, Current};
use crate::params;
use crate::rate_limiter::{LimitUser, RateLimiter};
use crate::session::current::{AuthGuardian, Incoming};
use crate::session::forum::load_forum_session;
use crate::site_settings::SiteSettings;
use crate::topic_list::time_json;
use crate::{AppError, AppState, Unsupported};

fn form_pairs(map: &Map<String, Value>) -> Vec<(String, String)> {
    map.iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect()
}

fn success() -> Response {
    Json(json!({ "success": "OK" })).into_response()
}

/// `enable_discourse_connect || !enable_local_logins`: the session
/// confirmation endpoints are not found.
fn local_logins_off(s: &SiteSettings) -> Result<bool, AppError> {
    Ok(s.get("enable_discourse_connect")?.truthy() || !s.get("enable_local_logins")?.truthy())
}

/// `second_factor_management_enabled?`
fn second_factor_management_enabled(s: &SiteSettings) -> Result<bool, AppError> {
    Ok(!s.get("enable_discourse_connect")?.truthy()
        && (s.get("enable_local_logins")?.truthy()
            || s.get("enforce_second_factor_on_external_auth")?.truthy()))
}

/// `CONFIRM_SESSION_EMAIL_CODE_SECOND_FACTOR_FLOW`
const EMAIL_CODE_SECOND_FACTOR_FLOW: &str = "confirm_session_email_code";

/// The request's user for the confirmation checks.
async fn current(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    incoming: &Incoming,
    headers: &HeaderMap,
) -> Result<Option<Current>, AppError> {
    Current::load(conn, settings, incoming, headers).await
}

/// `session_is_trusted?`: confirmed for this browser's token, or a login
/// on it younger than five minutes. Never for an anonymous shadow, an
/// impersonation, an API key or a DiscourseConnect site.
pub async fn session_is_trusted(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    current: Option<&Current>,
    session_id: &str,
) -> Result<bool, AppError> {
    let Some(current) = current.filter(|c| !c.refused()) else {
        return Ok(false);
    };
    if settings.get("enable_discourse_connect")?.truthy() {
        return Ok(false);
    }
    let local = settings.get("enable_local_logins")?.truthy();
    if confirmation::confirmed(&mut *conn, session_id, current, local).await? {
        return Ok(true);
    }
    Ok(confirmation::fresh_login(conn, session_id, current).await?)
}

/// `session_is_trusted?` for a request, from its session layer state.
pub async fn request_is_trusted(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    incoming: &Incoming,
    headers: &HeaderMap,
    session_id: &str,
) -> Result<bool, AppError> {
    let current = current(&mut *conn, settings, incoming, headers).await?;
    session_is_trusted(conn, settings, current.as_ref(), session_id).await
}

/// `email_code_confirmation_allowed?`
async fn email_code_allowed(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    current: Option<&Current>,
) -> Result<bool, AppError> {
    let Some(current) = current else {
        return Ok(false);
    };
    if settings.get("enable_discourse_connect")?.truthy()
        || !settings.get("enable_local_logins")?.truthy()
        || !settings.get("enable_local_logins_via_email")?.truthy()
    {
        return Ok(false);
    }
    let active: bool = sqlx::query_scalar("SELECT active FROM users WHERE id = $1")
        .bind(current.user_id)
        .fetch_one(&mut *conn)
        .await?;
    Ok(active && crate::groups::manager::email_confirmed(conn, current.user_id).await?)
}

/// `params.key?(:webauthn_supported) ? params[:webauthn_supported].to_s
/// == "true" : true`
fn webauthn_supported(p: &Map<String, Value>) -> bool {
    match p.get("webauthn_supported") {
        None => true,
        Some(v) => params::scalar(v).as_deref() == Some("true"),
    }
}

/// `confirm_session_methods(webauthn_supported:)`: how this user may
/// confirm the session.
async fn confirm_session_methods(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    current: Option<&Current>,
    webauthn_supported: bool,
) -> Result<Value, AppError> {
    let none = json!({
        "password": false,
        "passkey": false,
        "email_code": false,
        "external_providers": [],
    });
    let Some(c) = current.filter(|c| !c.refused()) else {
        return Ok(none);
    };
    if settings.get("enable_discourse_connect")?.truthy() {
        return Ok(none);
    }
    let local = settings.get("enable_local_logins")?.truthy();
    let (has_password, has_passkey): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM user_passwords WHERE user_id = $1), \
                EXISTS (SELECT 1 FROM user_security_keys WHERE user_id = $1 AND factor_type = 1)",
    )
    .bind(c.user_id)
    .fetch_one(&mut *conn)
    .await?;
    let passkey =
        local && webauthn_supported && settings.get("enable_passkeys")?.truthy() && has_passkey;
    Ok(json!({
        "password": local && has_password,
        "passkey": passkey,
        "email_code": email_code_allowed(&mut *conn, settings, Some(c)).await?,
        "external_providers":
            confirmation::connected_external_providers(conn, settings, Some(c)).await?,
    }))
}

/// `any_confirm_session_method?(methods)`
fn any_method(methods: &Value) -> bool {
    methods["password"] == true
        || methods["passkey"] == true
        || methods["email_code"] == true
        || methods["external_providers"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
}

/// `second_factor_management_access(webauthn_supported:)`
enum Access {
    Denied,
    Allowed,
    /// With the methods that would confirm it.
    ConfirmationRequired(Value),
    ExternalLoginRequired,
}

async fn second_factor_management_access(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    current: Option<&Current>,
    session_id: &str,
    webauthn_supported: bool,
) -> Result<Access, AppError> {
    if current.is_none_or(Current::refused) || settings.get("enable_discourse_connect")?.truthy() {
        return Ok(Access::Denied);
    }
    if session_is_trusted(&mut *conn, settings, current, session_id).await? {
        return Ok(Access::Allowed);
    }
    let methods = confirm_session_methods(conn, settings, current, webauthn_supported).await?;
    Ok(if any_method(&methods) {
        Access::ConfirmationRequired(methods)
    } else {
        Access::ExternalLoginRequired
    })
}

/// `check_second_factor_management_session`: a refusal for an
/// untrusted session, else None.
async fn check_second_factor_management_session(
    state: &AppState,
    conn: &mut PgConnection,
    settings: &SiteSettings,
    current: Option<&Current>,
    session_id: &str,
) -> Result<Option<Response>, AppError> {
    if !second_factor_management_enabled(settings)? {
        return Ok(Some(super::topics::not_found_response(state)));
    }
    Ok(
        match second_factor_management_access(conn, settings, current, session_id, true).await? {
            Access::Allowed => None,
            Access::ExternalLoginRequired => Some(
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "errors": [state
                            .i18n
                            .t("login.second_factor_external_login_required")
                            .unwrap_or_default()],
                        "error_type": "second_factor_external_login_required",
                    })),
                )
                    .into_response(),
            ),
            Access::Denied | Access::ConfirmationRequired(_) => {
                Some(super::search::invalid_access(state))
            }
        },
    )
}

/// GET /u/trusted-session(.json): success, or failed with the methods
/// that would confirm the session.
pub async fn trusted_session(
    State(state): State<AppState>,
    axum::Extension(incoming): axum::Extension<Incoming>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if !super::session::is_xhr_or_json(&headers, uri.path()) {
        return Ok(super::session::render_empty());
    }
    if incoming.guardian.user_id().is_none() {
        return Ok(super::login_required::not_logged_in(&state));
    }
    let p = params::parse(uri.query(), &headers, &[]);
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let current = current(&mut conn, &settings, &incoming, &headers).await?;
    let mut session = load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let body = if session_is_trusted(&mut conn, &settings, current.as_ref(), &session_id).await? {
        json!({ "success": "OK" })
    } else {
        let methods = confirm_session_methods(
            &mut conn,
            &settings,
            current.as_ref(),
            webauthn_supported(&p),
        )
        .await?;
        json!({ "failed": "FAILED", "methods": methods })
    };
    let cookie = session.set_cookie(&state, &settings)?;
    super::accounts::with_session_cookie(Json(body).into_response(), cookie)
}

/// The `login-hr-<ip>` and `login-min-<ip>` limits confirm_server_session
/// counts.
async fn login_limits(
    state: &AppState,
    settings: &SiteSettings,
    ip: &str,
) -> Result<Option<Response>, AppError> {
    let refused = crate::rate_limiter::perform_each(
        &state.pool,
        state.config.rate_limits,
        [
            RateLimiter::new(
                None,
                &format!("login-hr-{ip}"),
                settings.get("max_logins_per_ip_per_hour")?.to_i(),
                3600,
            ),
            RateLimiter::new(
                None,
                &format!("login-min-{ip}"),
                settings.get("max_logins_per_ip_per_minute")?.to_i(),
                60,
            ),
        ],
    )
    .await?;
    Ok(refused.err().map(|r| r.into_response(&state.i18n)))
}

/// `confirm_session_origin`: a path on this site to come back to after
/// the second factor, else the root.
fn confirm_session_origin(state: &AppState, raw: Option<&str>) -> String {
    let base = state.config.globals.relative_url_root();
    let raw = raw.map(str::trim).unwrap_or_default();
    if !raw.is_empty()
        && let Some(uri) = crate::wildcard_url::parse(raw)
        && valid_confirm_session_origin(base, &uri)
    {
        let mut origin = uri.path.clone();
        if let Some(q) = &uri.query {
            origin.push('?');
            origin.push_str(q);
        }
        return origin;
    }
    format!("{base}/")
}

/// `valid_confirm_session_origin?(uri)`: a relative path under the base,
/// not a login, auth or second factor one.
fn valid_confirm_session_origin(base: &str, uri: &crate::wildcard_url::Uri) -> bool {
    if !uri.scheme.is_empty() || uri.host.as_deref().is_some_and(|h| !h.is_empty()) {
        return false;
    }
    let path = uri.path.as_str();
    if !path.starts_with('/') || path.starts_with("//") || path.contains('\\') {
        return false;
    }
    if !base.is_empty() && path != base && !path.starts_with(&format!("{base}/")) {
        return false;
    }
    !(path.starts_with(&format!("{base}/auth/"))
        || path.starts_with(&format!("{base}/login"))
        || path.starts_with(&format!("{base}/session/2fa")))
}

/// POST /u/confirm-session(.json): a password, a passkey or the emailed
/// code confirms the session for this browser's token. A code for a user
/// with a second factor goes on to /session/2fa first.
#[allow(clippy::too_many_arguments)]
pub async fn confirm_session(
    State(state): State<AppState>,
    axum::Extension(incoming): axum::Extension<Incoming>,
    Peer(peer): Peer,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    if incoming.guardian.user_id().is_none() {
        return Ok(super::login_required::not_logged_in(&state));
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if local_logins_off(&settings)? {
        return Ok(super::topics::not_found_response(&state));
    }
    let Some(current) = current(&mut conn, &settings, &incoming, &headers)
        .await?
        .filter(|c| !c.refused())
    else {
        return Ok(super::search::invalid_access(&state));
    };
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    if let Some(refused) = login_limits(&state, &settings, &ip).await? {
        return Ok(refused);
    }
    let present = |key: &str| params::string(&p, key).filter(|v| !v.trim().is_empty());
    let password = present("password");
    // The code is posted as login_code since Discourse 4da9aa0a50d.
    let email_code = present("login_code");
    let credential = p.get("publicKeyCredential").is_some_and(|v| match v {
        Value::String(s) => !s.trim().is_empty(),
        Value::Null => false,
        _ => true,
    });
    if password.is_none() && !credential && email_code.is_none() {
        return Ok(super::search::invalid_parameters(
            &state,
            "Missing password, passkey, or email code",
        ));
    }
    if email_code.is_some() && !email_code_allowed(&mut conn, &settings, Some(&current)).await? {
        return Ok(super::topics::not_found_response(&state));
    }
    if credential && !settings.get("enable_passkeys")?.truthy() {
        return Ok(super::topics::not_found_response(&state));
    }
    let mut session = load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let failed = |error: Option<&str>| {
        let error = error.map(str::to_string).unwrap_or_else(|| {
            state
                .i18n
                .t("login.incorrect_password_or_passkey")
                .unwrap_or_default()
                .to_string()
        });
        Json(json!({ "failed": "FAILED", "error": error })).into_response()
    };
    if let Some(password) = &password {
        let check = crate::session::token::confirm_password(&mut conn, current.user_id, password)
            .await
            .map_err(AppError::from)?;
        if !check.is_some_and(|c| c.matches) {
            let cookie = session.set_cookie(&state, &settings)?;
            return super::accounts::with_session_cookie(failed(None), cookie);
        }
    }
    if credential {
        let rp = crate::webauthn::RelyingParty::new(&state.config, &settings)?;
        let passkey = crate::webauthn::authenticate(
            &mut conn,
            &rp,
            &session_id,
            Some(current.user_id),
            p.get("publicKeyCredential"),
            &[crate::webauthn::FIRST_FACTOR],
        )
        .await?;
        if let Err(e) = passkey {
            // rescue SecurityKeyError: render_json_error(err.message, 401)
            let cookie = session.set_cookie(&state, &settings)?;
            return super::accounts::with_session_cookie(
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "errors": [e.message(&state.i18n)] })),
                )
                    .into_response(),
                cookie,
            );
        }
    }
    if let Some(code) = email_code {
        let verified =
            confirmation::verify_email_code(&mut conn, &state, &session_id, &current, &code, false)
                .await?;
        if !verified {
            let error = state
                .i18n
                .t("email_login_code.invalid_code")
                .unwrap_or_default()
                .to_string();
            let cookie = session.set_cookie(&state, &settings)?;
            return super::accounts::with_session_cookie(failed(Some(&error)), cookie);
        }
        if password.is_none()
            && !credential
            && crate::second_factor::Enabled::load(&mut conn, &settings, current.user_id)
                .await?
                .any()
        {
            // start_login_second_factor!: the code alone does not stand in
            // for the user's second factor.
            let Some(token_id) = current.token_id else {
                let cookie = session.set_cookie(&state, &settings)?;
                return super::accounts::with_session_cookie(failed(None), cookie);
            };
            let email = confirmation::primary_email(&mut conn, current.user_id)
                .await?
                .unwrap_or_default();
            let base = state.config.globals.relative_url_root();
            let origin = confirm_session_origin(&state, params::string(&p, "origin").as_deref());
            let description = state
                .i18n
                .t("second_factor_auth.actions.confirm_session.description")
                .map(str::to_string);
            let nonce = crate::second_factor_auth::initiate_login(
                &mut conn,
                &session_id,
                crate::second_factor_auth::Initiator::of(&incoming),
                EMAIL_CODE_SECOND_FACTOR_FLOW,
                &format!("{base}/u/confirm-session/second-factor"),
                json!({ "origin": origin, "token_id": token_id, "email": email }),
                current.user_id,
                description,
            )
            .await?;
            let urls = crate::url::Urls {
                config: &state.config,
                settings: &settings,
            };
            let response = crate::second_factor_auth::required_response(
                is_xhr(&headers),
                &urls.base_url()?,
                &nonce,
            );
            let cookie = session.set_cookie(&state, &settings)?;
            return super::accounts::with_session_cookie(response, cookie);
        }
    }
    let confirmed = confirmation::mark_confirmed(&mut conn, &session_id, &current, true).await?;
    let cookie = session.set_cookie(&state, &settings)?;
    super::accounts::with_session_cookie(if confirmed { success() } else { failed(None) }, cookie)
}

/// `request.xhr?`
fn is_xhr(headers: &HeaderMap) -> bool {
    headers
        .get("x-requested-with")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("XMLHttpRequest"))
}

/// POST /u/confirm-session/email-code(.json): a code mailed to the
/// user's address for this browser to confirm the session with.
pub async fn send_confirm_session_email_code(
    State(state): State<AppState>,
    axum::Extension(incoming): axum::Extension<Incoming>,
    Peer(peer): Peer,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    let Some(user) = incoming.guardian.user() else {
        return Ok(super::login_required::not_logged_in(&state));
    };
    let limit_user = LimitUser {
        id: user.id,
        staff: user.admin || user.moderator,
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let Some(current) = current(&mut conn, &settings, &incoming, &headers)
        .await?
        .filter(|c| !c.refused())
    else {
        return Ok(super::search::invalid_access(&state));
    };
    if !email_code_allowed(&mut conn, &settings, Some(&current)).await? {
        return Ok(super::topics::not_found_response(&state));
    }
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    if let Err(refused) = crate::rate_limiter::perform_each(
        &state.pool,
        state.config.rate_limits,
        [
            RateLimiter::new(None, &format!("confirm-session-email-hr-{ip}"), 30, 3600),
            RateLimiter::new(None, &format!("confirm-session-email-min-{ip}"), 6, 60),
            RateLimiter::new(Some(limit_user), "confirm-session-email-user-hr", 6, 3600),
            RateLimiter::new(Some(limit_user), "confirm-session-email-user-min", 3, 60),
        ],
    )
    .await?
    {
        return Ok(refused.into_response(&state.i18n));
    }
    let mut session = load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let issued = confirmation::issue_email_code(&mut conn, &state, &session_id, &current).await?;
    let cookie = session.set_cookie(&state, &settings)?;
    if issued.is_none() {
        return super::accounts::with_session_cookie(super::search::invalid_access(&state), cookie);
    }
    let email = confirmation::primary_email(&mut conn, current.user_id).await?;
    super::accounts::with_session_cookie(
        Json(json!({ "success": "OK", "email": email })).into_response(),
        cookie,
    )
}

/// POST /u/confirm-session/second-factor(.json): the second factor after
/// an emailed code, completed at /session/2fa; the session confirmed for
/// the same browser token and address.
#[allow(clippy::too_many_arguments)]
pub async fn complete_confirm_session_second_factor(
    State(state): State<AppState>,
    axum::Extension(incoming): axum::Extension<Incoming>,
    mode: Option<axum::Extension<crate::readonly::Mode>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    if incoming.guardian.user_id().is_none() {
        return Ok(super::login_required::not_logged_in(&state));
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let Some(current) = current(&mut conn, &settings, &incoming, &headers)
        .await?
        .filter(|c| !c.refused())
    else {
        return Ok(super::search::invalid_access(&state));
    };
    if !email_code_allowed(&mut conn, &settings, Some(&current)).await? {
        return Ok(super::topics::not_found_response(&state));
    }
    let Some(nonce) = params::string(&p, "second_factor_nonce").filter(|n| !n.trim().is_empty())
    else {
        return Ok(super::accounts::param_missing("second_factor_nonce"));
    };
    let mut session = load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let completed = crate::second_factor_auth::complete_login(
        &mut conn,
        &session_id,
        &nonce,
        EMAIL_CODE_SECOND_FACTOR_FLOW,
        crate::second_factor_auth::Initiator::of(&incoming),
    )
    .await?;
    let cookie = session.set_cookie(&state, &settings)?;
    let (user_id, payload) = match completed {
        Ok(done) => done,
        Err(bad) => {
            return super::accounts::with_session_cookie(bad.response(&state.i18n), cookie);
        }
    };
    let (staged, staff, suspended): (bool, bool, bool) = sqlx::query_as(
        "SELECT staged, admin OR moderator, COALESCE(suspended_till > now(), false) \
         FROM users WHERE id = $1",
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    if staged {
        return super::accounts::with_session_cookie(
            super::topics::not_found_response(&state),
            cookie,
        );
    }
    if mode.is_some_and(|m| m.0.staff_writes_only) && !staff {
        return Err(crate::readonly::ReadOnly.into());
    }
    let email = confirmation::primary_email(&mut conn, current.user_id)
        .await?
        .unwrap_or_default();
    let payload_email = payload
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if current.user_id != user_id
        || current.token_id.map(i64::from) != payload.get("token_id").and_then(Value::as_i64)
        || current.token_id.is_none()
        || email.to_lowercase() != payload_email.to_lowercase()
        || suspended
    {
        return super::accounts::with_session_cookie(super::search::invalid_access(&state), cookie);
    }
    if !confirmation::mark_confirmed(&mut conn, &session_id, &current, true).await? {
        return super::accounts::with_session_cookie(super::search::invalid_access(&state), cookie);
    }
    let origin = payload.get("origin").cloned().unwrap_or(Value::Null);
    super::accounts::with_session_cookie(
        Json(json!({ "redirect_url": origin })).into_response(),
        cookie,
    )
}

/// POST /u/second_factors(.json): the enabled authenticators and second
/// factor security keys once the session is trusted, else how to trust
/// it.
pub async fn list_second_factors(
    State(state): State<AppState>,
    axum::Extension(incoming): axum::Extension<Incoming>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    let Some(user_id) = incoming.guardian.user_id() else {
        return Ok(super::login_required::not_logged_in(&state));
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if !second_factor_management_enabled(&settings)? {
        return Ok(super::topics::not_found_response(&state));
    }
    let current = current(&mut conn, &settings, &incoming, &headers).await?;
    let mut session = load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let access = second_factor_management_access(
        &mut conn,
        &settings,
        current.as_ref(),
        &session_id,
        webauthn_supported(&p),
    )
    .await?;
    let response = match access {
        Access::Allowed => {
            let lists = second_factors(&mut conn, user_id).await?;
            Json(json!({
                "success": "OK",
                "totps": lists.totps,
                "security_keys": lists.security_keys,
            }))
            .into_response()
        }
        Access::ExternalLoginRequired => {
            Json(json!({ "success": "OK", "external_login_required": true })).into_response()
        }
        Access::ConfirmationRequired(methods) => Json(json!({
            "success": "OK",
            "unconfirmed_session": true,
            "methods": methods,
        }))
        .into_response(),
        Access::Denied => super::search::invalid_access(&state),
    };
    let cookie = session.set_cookie(&state, &settings)?;
    super::accounts::with_session_cookie(response, cookie)
}

/// The second factor page's lists, as list_second_factors' as_json has
/// them.
pub struct SecondFactors {
    pub totps: Vec<Value>,
    pub security_keys: Vec<Value>,
}

pub async fn second_factors(
    conn: &mut PgConnection,
    user_id: i32,
) -> Result<SecondFactors, sqlx::Error> {
    type Totp = (i64, Option<String>, Option<chrono::NaiveDateTime>, i32);
    let totps: Vec<Totp> = sqlx::query_as(
        "SELECT id, name, last_used, method FROM user_second_factors \
         WHERE user_id = $1 AND method = 1 AND enabled ORDER BY created_at",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    type Key = (
        i64,
        i64,
        String,
        String,
        i32,
        bool,
        String,
        Option<chrono::NaiveDateTime>,
    );
    let keys: Vec<Key> = sqlx::query_as(
        "SELECT id, user_id, credential_id, public_key, factor_type, enabled, name, last_used \
         FROM user_security_keys WHERE user_id = $1 AND enabled AND factor_type = 0 ORDER BY created_at",
    )
    .bind(i64::from(user_id))
    .fetch_all(&mut *conn)
    .await?;
    Ok(SecondFactors {
        totps: totps
            .into_iter()
            .map(|(id, name, last_used, method)| {
                json!({
                    "id": id,
                    "name": name,
                    "last_used": last_used.map(time_json),
                    "method": method,
                })
            })
            .collect(),
        security_keys: keys
            .into_iter()
            .map(
                |(
                    id,
                    user_id,
                    credential_id,
                    public_key,
                    factor_type,
                    enabled,
                    name,
                    last_used,
                )| {
                    json!({
                        "id": id,
                        "user_id": user_id,
                        "credential_id": credential_id,
                        "public_key": public_key,
                        "factor_type": factor_type,
                        "enabled": enabled,
                        "name": name,
                        "last_used": last_used.map(time_json),
                    })
                },
            )
            .collect(),
    })
}

/// The second factor and passkey writes, after the filters Rails runs
/// first (login, then the confirmed session where check_confirmed_session
/// applies): the security key and passkey ones here, the authenticator
/// and backup code ones refused.
pub async fn second_factor_write(
    State(state): State<AppState>,
    axum::Extension(incoming): axum::Extension<Incoming>,
    Peer(peer): Peer,
    method: axum::http::Method,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    let path = uri.path().to_string();
    if !csrf_ok(&state, &headers, &form_pairs(&p), &path, method.as_str()) {
        return Ok(bad_csrf());
    }
    let Some(user_id) = incoming.guardian.user_id() else {
        return Ok(super::login_required::not_logged_in(&state));
    };
    // The action: the segment after /u or /users, less .json; the id after
    // it for rename_passkey and delete_passkey.
    let mut segments = path.trim_start_matches('/').split('/').skip(1);
    let action = segments
        .next()
        .unwrap_or_default()
        .trim_end_matches(".json")
        .to_string();
    let id = segments
        .next()
        .map(|s| s.trim_end_matches(".json").to_string());
    // check_second_factor_management_session: every action here but
    // rename_passkey.
    let checked = action != "rename_passkey";
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let mut session = load_forum_session(&state, &headers);
    if checked {
        let current = current(&mut conn, &settings, &incoming, &headers).await?;
        let session_id = session.server_session_id();
        if let Some(refused) = check_second_factor_management_session(
            &state,
            &mut conn,
            &settings,
            current.as_ref(),
            &session_id,
        )
        .await?
        {
            let cookie = session.set_cookie(&state, &settings)?;
            return super::accounts::with_session_cookie(refused, cookie);
        }
    }
    let response = match action.as_str() {
        "create_second_factor_security_key" => {
            create_webauthn(&state, &settings, &mut conn, &mut session, user_id, false).await?
        }
        "create_passkey" => {
            if !settings.get("enable_passkeys")?.truthy() {
                return Ok(super::topics::not_found_response(&state));
            }
            create_webauthn(&state, &settings, &mut conn, &mut session, user_id, true).await?
        }
        "register_second_factor_security_key" | "register_passkey" => {
            let passkey = action == "register_passkey";
            if passkey && !settings.get("enable_passkeys")?.truthy() {
                return Ok(super::topics::not_found_response(&state));
            }
            for required in ["name", "attestation", "clientData"] {
                if params::string(&p, required).is_none_or(|v| v.trim().is_empty()) {
                    return Ok(super::accounts::param_missing(required));
                }
            }
            let rp = crate::webauthn::RelyingParty::new(&state.config, &settings)?;
            let session_id = session.server_session_id();
            let factor_type = if passkey {
                crate::webauthn::FIRST_FACTOR
            } else {
                crate::webauthn::SECOND_FACTOR
            };
            let registered =
                crate::webauthn::register(&mut conn, &rp, &session_id, user_id, &p, factor_type)
                    .await?;
            match (registered, passkey) {
                (Ok(_), false) => success(),
                (Ok(key), true) => Json(json!({
                    "success": "OK",
                    "id": key.id,
                    "name": key.name,
                }))
                .into_response(),
                // failed_json.merge(error:)
                (Err(e), false) => {
                    Json(json!({ "failed": "FAILED", "error": e.message(&state.i18n) }))
                        .into_response()
                }
                // render_json_error(err.message, status: 401)
                (Err(e), true) => (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "errors": [e.message(&state.i18n)] })),
                )
                    .into_response(),
            }
        }
        "rename_passkey" => {
            if !settings.get("enable_passkeys")?.truthy() {
                return Ok(super::topics::not_found_response(&state));
            }
            // params.require(:id), params.require(:name)
            let Some(name) = params::string(&p, "name").filter(|n| !n.trim().is_empty()) else {
                return Ok(super::accounts::param_missing("name"));
            };
            let id = id.as_deref().map(crate::ruby::to_i).unwrap_or(0);
            if name.chars().count() > 300 {
                return Err(
                    Unsupported("a passkey name over 300 characters (RecordInvalid)").into(),
                );
            }
            let renamed = sqlx::query(
                "UPDATE user_security_keys SET name = $3, updated_at = CASE WHEN name IS DISTINCT FROM $3 THEN clock_timestamp() ELSE updated_at END \
                 WHERE id = $1 AND user_id = $2 AND enabled AND factor_type = 1",
            )
            .bind(id)
            .bind(i64::from(user_id))
            .bind(&name)
            .execute(&mut *conn)
            .await?;
            if renamed.rows_affected() == 0 {
                return Ok(super::search::invalid_parameters(&state, "id"));
            }
            success()
        }
        "delete_passkey" => {
            if !settings.get("enable_passkeys")?.truthy() {
                return Ok(super::topics::not_found_response(&state));
            }
            let id = id.as_deref().map(crate::ruby::to_i).unwrap_or(0);
            delete_passkey(&state, &mut conn, user_id, id).await?
        }
        "security_key" => {
            // update_security_key
            let id = params::string(&p, "id")
                .map(|v| crate::ruby::to_i(&v))
                .unwrap_or(0);
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM user_security_keys \
                 WHERE id = $1 AND user_id = $2 AND enabled AND factor_type = 0)",
            )
            .bind(id)
            .bind(i64::from(user_id))
            .fetch_one(&mut *conn)
            .await?;
            if !exists {
                return Ok(super::search::invalid_parameters(
                    &state,
                    "Discourse::InvalidParameters",
                ));
            }
            if let Some(name) = params::string(&p, "name").filter(|n| !n.trim().is_empty()) {
                if name.chars().count() > 300 {
                    return Err(Unsupported(
                        "a security key name over 300 characters (RecordInvalid)",
                    )
                    .into());
                }
                sqlx::query(
                    "UPDATE user_security_keys SET name = $2, updated_at = CASE WHEN name IS DISTINCT FROM $2 THEN clock_timestamp() ELSE updated_at END \
                     WHERE id = $1",
                )
                .bind(id)
                .bind(&name)
                .execute(&mut *conn)
                .await?;
            }
            if params::string(&p, "disable").as_deref() == Some("true") {
                sqlx::query(
                    "UPDATE user_security_keys SET enabled = false, updated_at = clock_timestamp() \
                     WHERE id = $1",
                )
                .bind(id)
                .execute(&mut *conn)
                .await?;
            }
            success()
        }
        "create_second_factor_totp" => {
            // ROTP::Base32.random, staged for enable_second_factor_totp.
            let secret = crate::second_factor::random_secret();
            let session_id = session.server_session_id();
            crate::session::server::set(
                &mut conn,
                &session_id,
                &format!("staged-totp-{user_id}"),
                &json!(secret),
                crate::session::server::EXPIRY_SECONDS,
            )
            .await?;
            let email: Option<String> = sqlx::query_scalar(
                "SELECT email FROM user_emails WHERE user_id = $1 AND \"primary\"",
            )
            .bind(user_id)
            .fetch_optional(&mut *conn)
            .await?;
            let uri = crate::second_factor::provisioning_uri(
                &secret,
                &settings.get("title")?.to_s(),
                email.as_deref().unwrap_or_default(),
            );
            let key = secret
                .as_bytes()
                .chunks(4)
                .filter(|c| c.len() == 4)
                .map(|c| std::str::from_utf8(c).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(" ");
            Json(json!({
                "success": "OK",
                "key": key,
                "qr": crate::second_factor::qr_data_url(&uri)?,
            }))
            .into_response()
        }
        "enable_second_factor_totp" => {
            enable_totp(&state, &mut conn, &mut session, &p, peer, &headers, user_id).await?
        }
        "disable_second_factor" => {
            // user_second_factors.destroy_all, second_factor_security_keys
            // .destroy_all, then the email.
            sqlx::query("DELETE FROM user_second_factors WHERE user_id = $1")
                .bind(user_id)
                .execute(&mut *conn)
                .await?;
            sqlx::query(
                "DELETE FROM user_security_keys WHERE user_id = $1 AND enabled AND factor_type = 0",
            )
            .bind(i64::from(user_id))
            .execute(&mut *conn)
            .await?;
            crate::jobs::enqueue(
                &mut conn,
                "critical_user_email",
                json!({"type": "account_second_factor_disabled", "user_id": user_id}),
            )
            .await?;
            success()
        }
        "second_factor" => update_second_factor(&state, &mut conn, &p, user_id).await?,
        "second_factors_backup" => {
            let codes = crate::second_factor::generate_backup_codes(
                &mut conn,
                user_id,
                crate::second_factor::backup_code_iterations(state.config.rails_env),
            )
            .await?;
            Json(json!({ "success": "OK", "backup_codes": codes })).into_response()
        }
        _ => return Ok(super::topics::not_found_response(&state)),
    };
    let cookie = session.set_cookie(&state, &settings)?;
    super::accounts::with_session_cookie(response, cookie)
}

/// #create_second_factor_security_key and #create_passkey: a challenge
/// staged, with what navigator.credentials.create needs.
async fn create_webauthn(
    state: &AppState,
    settings: &SiteSettings,
    conn: &mut PgConnection,
    session: &mut crate::session::forum::ForumSession,
    user_id: i32,
    passkey: bool,
) -> Result<Response, AppError> {
    let factor_type = if passkey {
        crate::webauthn::FIRST_FACTOR
    } else {
        // all_security_keys.count >= MAX_KEYS_PER_USER
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM user_security_keys WHERE user_id = $1")
                .bind(i64::from(user_id))
                .fetch_one(&mut *conn)
                .await?;
        if count >= 50 {
            let error = state
                .i18n
                .t("login.too_many_security_keys")
                .unwrap_or_default();
            return Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "errors": [error] })),
            )
                .into_response());
        }
        crate::webauthn::SECOND_FACTOR
    };
    let session_id = session.server_session_id();
    let challenge =
        crate::webauthn::stage_challenge(&mut *conn, &session_id, Some(user_id)).await?;
    let rp = crate::webauthn::RelyingParty::new(&state.config, settings)?;
    let secure_id = crate::webauthn::secure_identifier(&mut *conn, user_id).await?;
    let existing: Vec<String> = sqlx::query_scalar(
        "SELECT credential_id FROM user_security_keys WHERE user_id = $1 AND enabled \
         AND factor_type = $2 ORDER BY id",
    )
    .bind(i64::from(user_id))
    .bind(factor_type)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Map::new();
    out.insert("success".into(), json!("OK"));
    out.insert("challenge".into(), json!(challenge));
    out.insert("rp_id".into(), json!(rp.id));
    out.insert("rp_name".into(), json!(rp.name));
    out.insert(
        "supported_algorithms".into(),
        json!(crate::webauthn::SUPPORTED_ALGORITHMS),
    );
    out.insert("user_secure_id".into(), json!(secure_id));
    out.insert(
        if passkey {
            "existing_passkey_credential_ids"
        } else {
            "existing_active_credential_ids"
        }
        .into(),
        json!(existing),
    );
    Ok(Json(Value::Object(out)).into_response())
}

/// #enable_second_factor_totp: the staged secret saved as an authenticator
/// once a code from it checks out.
#[allow(clippy::too_many_arguments)]
async fn enable_totp(
    state: &AppState,
    conn: &mut PgConnection,
    session: &mut crate::session::forum::ForumSession,
    p: &Map<String, Value>,
    peer: Option<std::net::SocketAddr>,
    headers: &HeaderMap,
    user_id: i32,
) -> Result<Response, AppError> {
    let failed = |key: &str| {
        Json(json!({
            "failed": "FAILED",
            "error": state.i18n.t(key).unwrap_or_default(),
        }))
        .into_response()
    };
    let Some(token) = params::string(p, "second_factor_token").filter(|t| !t.trim().is_empty())
    else {
        return Ok(failed("login.missing_second_factor_code"));
    };
    let Some(name) = params::string(p, "name").filter(|n| !n.trim().is_empty()) else {
        return Ok(failed("login.missing_second_factor_name"));
    };
    let session_id = session.server_session_id();
    let staged =
        crate::session::server::get(&mut *conn, &session_id, &format!("staged-totp-{user_id}"))
            .await?;
    let Some(Value::String(secret)) = staged else {
        return Err(Unsupported("enabling an authenticator that was never staged").into());
    };
    // rate_limit_second_factor!(current_user)
    let ip = crate::remote_ip::remote_ip(headers, peer)?;
    let username: String = sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await?;
    if let Err(refused) = crate::rate_limiter::perform_each(
        &state.pool,
        state.config.rate_limits,
        [
            RateLimiter::new(None, &format!("second-factor-min-{ip}"), 6, 60),
            RateLimiter::new(None, &format!("second-factor-min-{username}"), 6, 60),
        ],
    )
    .await?
    {
        return Ok(refused.into_response(&state.i18n));
    }
    let now = crate::clock::now().timestamp();
    if !crate::second_factor::verify_code(&secret, &token, now)? {
        return Ok(failed("login.invalid_second_factor_code"));
    }
    // create_totp: UserSecondFactor's validations.
    if name.chars().count() > 300 {
        return Err(
            Unsupported("an authenticator name over 300 characters (RecordInvalid)").into(),
        );
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM user_second_factors WHERE user_id = $1 AND method = 1",
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    if count >= 50 {
        return Err(Unsupported("a 51st authenticator (RecordInvalid)").into());
    }
    sqlx::query(
        "INSERT INTO user_second_factors (user_id, method, data, enabled, name, created_at, updated_at) \
         VALUES ($1, 1, $2, TRUE, $3, clock_timestamp(), clock_timestamp())",
    )
    .bind(user_id)
    .bind(&secret)
    .bind(&name)
    .execute(&mut *conn)
    .await?;
    Ok(success())
}

/// #update_second_factor: an authenticator (by id) or the backup codes
/// renamed or disabled; disabling backup codes deletes them all.
async fn update_second_factor(
    state: &AppState,
    conn: &mut PgConnection,
    p: &Map<String, Value>,
    user_id: i32,
) -> Result<Response, AppError> {
    let Some(target) = params::string(p, "second_factor_target").filter(|t| !t.trim().is_empty())
    else {
        return Ok(super::accounts::param_missing("second_factor_target"));
    };
    let invalid = || super::search::invalid_parameters(state, "Discourse::InvalidParameters");
    let ids: Vec<i64> =
        match crate::ruby::to_i(&target) {
            crate::second_factor::TOTP => {
                let Some(id) = params::string(p, "id").filter(|t| !t.trim().is_empty()) else {
                    return Ok(super::accounts::param_missing("id"));
                };
                let found: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM user_second_factors WHERE user_id = $1 AND method = 1 AND enabled \
                 AND id = $2",
            )
            .bind(user_id)
            .bind(crate::ruby::to_i(&id))
            .fetch_optional(&mut *conn)
            .await?;
                match found {
                    Some(id) => vec![id],
                    None => return Ok(invalid()),
                }
            }
            crate::second_factor::BACKUP_CODES => sqlx::query_scalar(
                "SELECT id FROM user_second_factors WHERE user_id = $1 AND method = 2 AND enabled \
                 ORDER BY id",
            )
            .bind(user_id)
            .fetch_all(&mut *conn)
            .await?,
            _ => return Ok(invalid()),
        };
    let backup = crate::ruby::to_i(&target) == crate::second_factor::BACKUP_CODES;
    if let Some(name) = params::string(p, "name").filter(|n| !n.trim().is_empty()) {
        if name.chars().count() > 300 {
            return Err(
                Unsupported("an authenticator name over 300 characters (RecordInvalid)").into(),
            );
        }
        sqlx::query(
            "UPDATE user_second_factors SET name = $2, updated_at = clock_timestamp() \
             WHERE id = ANY($1) AND name IS DISTINCT FROM $2",
        )
        .bind(&ids)
        .bind(&name)
        .execute(&mut *conn)
        .await?;
    }
    if params::string(p, "disable").as_deref() == Some("true") {
        if backup {
            sqlx::query("DELETE FROM user_second_factors WHERE user_id = $1 AND method = 2")
                .bind(user_id)
                .execute(&mut *conn)
                .await?;
        } else {
            sqlx::query(
                "UPDATE user_second_factors SET enabled = false, updated_at = clock_timestamp() \
                 WHERE id = ANY($1)",
            )
            .bind(&ids)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(success())
}

/// #delete_passkey: the user's own passkey by id, unless it is the last passkey of a user with no password and no associated
/// account.
async fn delete_passkey(
    state: &AppState,
    conn: &mut PgConnection,
    user_id: i32,
    id: i64,
) -> Result<Response, AppError> {
    let found: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM user_security_keys \
         WHERE id = $1 AND user_id = $2 AND enabled AND factor_type = 1)",
    )
    .bind(id)
    .bind(i64::from(user_id))
    .fetch_one(&mut *conn)
    .await?;
    if found {
        let (passkeys, password): (i64, bool) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM user_security_keys WHERE user_id = $1 AND enabled \
                     AND factor_type = 1), \
                    EXISTS (SELECT 1 FROM user_passwords WHERE user_id = $1)",
        )
        .bind(i64::from(user_id))
        .fetch_one(&mut *conn)
        .await?;
        let accounts = crate::auth::associated_accounts(&mut *conn, &state.i18n, user_id)
            .await?
            .as_array()
            .is_some_and(|a| !a.is_empty());
        if passkeys == 1 && !password && !accounts {
            return Ok(Json(json!({
                "success": false,
                "message": state.i18n.t("user.cannot_remove_all_auth").unwrap_or_default(),
            }))
            .into_response());
        }
    }
    if found {
        sqlx::query("DELETE FROM user_security_keys WHERE id = $1")
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(success())
}

/// PUT /u/:username/remove-password(.json)
#[allow(clippy::too_many_arguments)]
pub async fn remove_password(
    state: AppState,
    guardian: crate::guardian::Guardian,
    incoming: Incoming,
    username: String,
    headers: HeaderMap,
    peer: Option<std::net::SocketAddr>,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "PUT") {
        return Ok(bad_csrf());
    }
    if guardian.user_id().is_none() {
        return Ok(super::login_required::not_logged_in(&state));
    }
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    let ip_limits = [
        RateLimiter::new(None, &format!("remove-password-hr-{ip}"), 6, 3600),
        RateLimiter::new(None, &format!("remove-password-min-{ip}"), 3, 3600),
    ];
    if let Err(refused) =
        crate::rate_limiter::perform_each(&state.pool, state.config.rate_limits, ip_limits).await?
    {
        return Ok(refused.into_response(&state.i18n));
    }
    let mut tx = state.pool.begin().await?;
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    let Some(user) = crate::user_updater::find_target(&mut tx, &guardian, &username).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    if !crate::user_updater::can_edit_user(&guardian, &user) {
        return Ok(super::search::invalid_access(&state));
    }
    let limit = RateLimiter::new(
        None,
        &format!("remove-password-hr-{}", user.username),
        6,
        3600,
    );
    if let Err(refused) = limit
        .performed(&state.pool, state.config.rate_limits)
        .await?
    {
        return Ok(refused.into_response(&state.i18n));
    }
    let has_password: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM user_passwords WHERE user_id = $1)")
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;
    if !has_password {
        return Ok(super::topics::not_found_response(&state));
    }
    let mut session = load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    if !request_is_trusted(&mut tx, &settings, &incoming, &headers, &session_id).await? {
        return Ok(super::search::invalid_access(&state));
    }
    // User#can_remove_password?: an associated account or a passkey.
    let other_login: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM user_associated_accounts WHERE user_id = $1) \
         OR EXISTS (SELECT 1 FROM user_security_keys WHERE user_id = $1 AND factor_type = 1)",
    )
    .bind(user.id)
    .fetch_one(&mut *tx)
    .await?;
    if !other_login {
        return Ok(super::search::invalid_access(&state));
    }
    // Without a password the account's login tokens are bound to no salt,
    // as they were before it had one: any from then must have expired.
    let too_soon: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM user_passwords WHERE user_id = $1 \
            AND created_at > now() - make_interval(secs => $2))",
    )
    .bind(user.id)
    .bind(super::user_api_key_auth::ONE_TIME_PASSWORD_LIFETIME as f64)
    .fetch_one(&mut *tx)
    .await?;
    if too_soon {
        let minutes = super::user_api_key_auth::ONE_TIME_PASSWORD_LIFETIME / 60;
        let text = state
            .i18n
            .t_count("remove_password_too_soon", minutes, &[])
            .unwrap_or_default();
        return Ok(super::search::invalid_access_saying(&text));
    }
    sqlx::query("DELETE FROM user_passwords WHERE user_id = $1")
        .bind(user.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let cookie = session.set_cookie(&state, &settings)?;
    super::accounts::with_session_cookie(success(), cookie)
}

/// POST /u/:username/preferences/revoke-auth-token(.json): one device
/// (not the current one) or, without a token_id, all of them.
pub async fn revoke_auth_token(
    state: AppState,
    incoming: &crate::session::current::Incoming,
    username: String,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let guardian = &incoming.guardian;
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    if guardian.is_anonymous() {
        return Ok(super::login_required::not_logged_in(&state));
    }
    let mut tx = state.pool.begin().await?;
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    let Some(user) = crate::user_updater::find_target(&mut tx, guardian, &username).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    if !crate::user_updater::can_edit_user(guardian, &user) {
        return Ok(super::search::invalid_access(&state));
    }
    if settings.get("verbose_auth_token_logging")?.truthy() {
        return Err(Unsupported("verbose auth token logging").into());
    }
    match params::string(&p, "token_id").filter(|t| !t.is_empty()) {
        Some(token_id) => {
            let current = incoming
                .session
                .as_ref()
                .map(|s| s.token.auth_token.as_str());
            let token: Option<String> =
                match token_id.parse::<i64>() {
                    Ok(id) => sqlx::query_scalar(
                        "SELECT auth_token FROM user_auth_tokens WHERE id = $1 AND user_id = $2",
                    )
                    .bind(id)
                    .bind(user.id)
                    .fetch_optional(&mut *tx)
                    .await?,
                    Err(_) => None,
                };
            let Some(token) = token.filter(|t| Some(t.as_str()) != current) else {
                return Ok(super::search::invalid_parameters(&state, "token_id"));
            };
            sqlx::query("DELETE FROM user_auth_tokens WHERE auth_token = $1 AND user_id = $2")
                .bind(&token)
                .bind(user.id)
                .execute(&mut *tx)
                .await?;
            state
                .bus
                .publish(
                    &mut tx,
                    "/file-change",
                    &json!(["refresh"]),
                    Some(&[crate::bus::user_tag(user.id)]),
                )
                .await?;
        }
        None => {
            sqlx::query("DELETE FROM user_auth_tokens WHERE user_id = $1")
                .bind(user.id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM push_subscriptions WHERE user_id = $1")
                .bind(user.id)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(success())
}

/// CalendarSubscriptionsController::CLIENT_ID
const CALENDAR_CLIENT_ID: &str = "calendar-subscriptions";

/// CalendarSubscriptionsController::BOOKMARKS_SCOPE
const CALENDAR_SCOPE: &str = "bookmarks_calendar";

/// calendar_api_keys: the user's active keys with the calendar scope. Not
/// by client, which a feed request with a User-Api-Client-Id changes.
async fn calendar_keys(conn: &mut PgConnection, user_id: i32) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT k.id FROM user_api_keys k \
         WHERE k.user_id = $1 AND k.revoked_at IS NULL \
           AND (k.expires_at IS NULL OR k.expires_at > now()) \
           AND k.id IN (SELECT user_api_key_id FROM user_api_key_scopes WHERE name = $2) \
         ORDER BY k.id",
    )
    .bind(user_id)
    .bind(CALENDAR_SCOPE)
    .fetch_all(conn)
    .await
}

/// The calendar tab's `has_subscription`.
pub async fn has_calendar_subscription(
    conn: &mut PgConnection,
    user_id: i32,
) -> Result<bool, sqlx::Error> {
    Ok(!calendar_keys(conn, user_id).await?.is_empty())
}

/// revoke_existing_key!: every one of them.
async fn revoke_calendar_keys(conn: &mut PgConnection, user_id: i32) -> Result<(), sqlx::Error> {
    let ids = calendar_keys(conn, user_id).await?;
    sqlx::query("UPDATE user_api_keys SET revoked_at = now() WHERE id = ANY($1)")
        .bind(ids)
        .execute(conn)
        .await?;
    Ok(())
}

/// GET, POST and DELETE /calendar-subscriptions(.json). The only feed is
/// the bookmarks one: no plugin here registers another.
pub async fn calendar_subscriptions(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    method: axum::http::Method,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if method != axum::http::Method::GET
        && !csrf_ok(
            &state,
            &headers,
            &form_pairs(&p),
            uri.path(),
            method.as_str(),
        )
    {
        return Ok(bad_csrf());
    }
    if method == axum::http::Method::GET && !super::session::is_xhr_or_json(&headers, uri.path()) {
        return Ok(super::session::render_empty());
    }
    let Some(user) = guardian.user() else {
        return Ok(super::login_required::not_logged_in(&state));
    };
    let mut tx = state.pool.begin().await?;
    match method {
        axum::http::Method::GET => {
            let subscribed = has_calendar_subscription(&mut tx, user.id).await?;
            let generated: Vec<&str> = Vec::new();
            Ok(Json(json!({
                "has_subscription": subscribed,
                "feeds": ["bookmarks"],
                "generated_feeds": generated,
            }))
            .into_response())
        }
        axum::http::Method::POST => {
            let limit = RateLimiter::new(
                Some(LimitUser {
                    id: user.id,
                    staff: guardian.is_staff(),
                }),
                "calendar-subscriptions-create",
                5,
                60,
            );
            if let Err(refused) = limit
                .performed(&state.pool, state.config.rate_limits)
                .await?
            {
                return Ok(refused.into_response(&state.i18n));
            }
            let settings =
                SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals)
                    .await?;
            if !crate::session::credentials::revalidated(
                &mut tx, &state, &settings, &headers, user.id,
            )
            .await?
            {
                return Ok(super::search::invalid_access(&state));
            }
            revoke_calendar_keys(&mut tx, user.id).await?;
            let client: Option<i64> =
                sqlx::query_scalar("SELECT id FROM user_api_key_clients WHERE client_id = $1")
                    .bind(CALENDAR_CLIENT_ID)
                    .fetch_optional(&mut *tx)
                    .await?;
            let client = match client {
                Some(id) => id,
                None => {
                    let name = state
                        .i18n
                        .t("calendar_subscriptions.application_name")
                        .unwrap_or("Calendar Subscriptions");
                    sqlx::query_scalar(
                        "INSERT INTO user_api_key_clients (client_id, application_name, created_at, updated_at) \
                         VALUES ($1, $2, now(), now()) RETURNING id",
                    )
                    .bind(CALENDAR_CLIENT_ID)
                    .bind(name)
                    .fetch_one(&mut *tx)
                    .await?
                }
            };
            let key = crate::accounts::random_hex();
            let key_id: i32 = sqlx::query_scalar(
                "INSERT INTO user_api_keys (user_id, created_at, updated_at, key_hash, user_api_key_client_id) \
                 VALUES ($1, now(), now(), $2, $3) RETURNING id",
            )
            .bind(user.id)
            .bind(crate::session::user_api_key::hash_key(&key))
            .bind(client)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO user_api_key_scopes (user_api_key_id, name, created_at, updated_at) \
                 VALUES ($1, 'bookmarks_calendar', now(), now())",
            )
            .bind(key_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            let urls = crate::url::Urls {
                config: &state.config,
                settings: &settings,
            };
            let base = urls.base_url()?;
            Ok(Json(json!({
                "key": key,
                "urls": {
                    "bookmarks": format!(
                        "{base}/u/{}/bookmarks.ics?user_api_key={key}",
                        user.username.to_lowercase()
                    ),
                },
            }))
            .into_response())
        }
        axum::http::Method::DELETE => {
            revoke_calendar_keys(&mut tx, user.id).await?;
            tx.commit().await?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        _ => Ok(super::topics::not_found_response(&state)),
    }
}
