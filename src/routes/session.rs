//! Port of session_controller.rb (#create, #destroy, #csrf, #current) and
//! static_controller.rb#enter for local logins. Successful
//! second factors are not ported; a user with 2FA enabled gets Rails'
//! failure payload so the client shows its 2FA prompt, which then fails.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::search::Peer;
use crate::guardian::Guardian;
use crate::rate_limiter::RateLimiter;
use crate::session::cookie::Scalar;
use crate::session::current::{self, Incoming, SESSION_USER_COLUMNS, SessionUser};
use crate::session::forum::load_forum_session;
use crate::session::{csrf, token};
use crate::site_settings::SiteSettings;
use crate::url::Urls;
use crate::{AppError, AppState, Unsupported};

/// `Cache-Control` on every session response.
const NO_STORE: &str = "no-store, must-revalidate, private, max-age=0";

/// `verify_authenticity_token` for a non-GET request: the session's token
/// against `X-CSRF-Token` or the `authenticity_token` field.
pub(crate) fn csrf_ok(
    state: &AppState,
    headers: &HeaderMap,
    form: &[(String, String)],
    path: &str,
    method: &str,
) -> bool {
    // API requests are not checked (handle_unverified_request); a key that
    // reached a handler was valid, the session middleware saw to it.
    if headers.contains_key(crate::session::api_key::HEADER_API_KEY)
        || headers.contains_key(crate::session::user_api_key::HEADER_USER_API_KEY)
    {
        return true;
    }
    let session = load_forum_session(state, headers);
    let Some(Scalar::Str(stored)) = session.map.get("_csrf_token") else {
        return false;
    };
    let presented = headers
        .get("x-csrf-token")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            form.iter()
                .find(|(k, _)| k == "authenticity_token")
                .map(|(_, v)| v.clone())
        });
    presented.is_some_and(|p| csrf::valid(stored, &p, path, method))
}

/// `handle_unverified_request`
pub(crate) fn bad_csrf() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "[\"BAD CSRF\"]",
    )
        .into_response()
}

pub(super) fn is_xhr_or_json(headers: &HeaderMap, path: &str) -> bool {
    path.ends_with(".json")
        || headers
            .get("x-requested-with")
            .is_some_and(|v| v.as_bytes() == b"XMLHttpRequest")
        || headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.contains("application/json"))
}

/// `check_xhr`'s RenderEmpty: the empty HTML template.
pub(super) fn render_empty() -> Response {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], "").into_response()
}

pub(super) fn json_response(body: serde_json::Value) -> Response {
    ([(header::CACHE_CONTROL, NO_STORE)], Json(body)).into_response()
}

/// The body's top-level params as strings, a form or a JSON object alike.
fn parse_form(headers: &HeaderMap, body: &Bytes) -> Vec<(String, String)> {
    crate::params::parse(None, headers, body)
        .iter()
        .filter_map(|(k, v)| crate::params::scalar(v).map(|v| (k.clone(), v)))
        .collect()
}

/// SessionController#destroy keeps a return_url that `URI()` parses as a
/// relative reference with no scheme or host and a path from "/": RFC 3986
/// characters only, so a backslash (which browsers read as a slash) fails.
/// Rails would also keep "///host" (an empty authority); that is refused.
fn local_return_url(url: &str) -> bool {
    fn pchar(c: u8) -> bool {
        c.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&c)
    }
    fn valid(part: &str, extra: &[u8]) -> bool {
        let bytes = part.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            if c == b'%' {
                if !(i + 2 < bytes.len()
                    && bytes[i + 1].is_ascii_hexdigit()
                    && bytes[i + 2].is_ascii_hexdigit())
                {
                    return false;
                }
                i += 3;
            } else if pchar(c) || extra.contains(&c) {
                i += 1;
            } else {
                return false;
            }
        }
        true
    }
    let (rest, fragment) = url.split_once('#').unwrap_or((url, ""));
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    path.starts_with('/')
        && !path.starts_with("//")
        && valid(path, b"/")
        && valid(query, b"/?")
        && valid(fragment, b"/?")
}

/// SessionController#check_local_login_allowed, for create, forgot_password
/// and redeem_password_reset_code: a 403 while DiscourseConnect takes over
/// or local logins are off.
pub(crate) fn check_local_login_allowed(
    state: &AppState,
    settings: &SiteSettings,
) -> Result<Option<Response>, AppError> {
    if settings.get("enable_discourse_connect")?.truthy()
        || !settings.get("enable_local_logins")?.truthy()
    {
        return Ok(Some(super::search::invalid_access(state)));
    }
    Ok(None)
}

fn param<'a>(form: &'a [(String, String)], name: &str) -> Option<&'a str> {
    form.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// GET /session/csrf(.json)
pub async fn csrf(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let mut session = load_forum_session(&state, &headers);
    let stored = session.csrf_token();
    let masked = csrf::mask(&stored).ok_or(Unsupported("session csrf token not decodable"))?;
    let mut response = json_response(json!({"csrf": masked}));
    if let Some(cookie) = session.set_cookie(&state, &settings)? {
        response
            .headers_mut()
            .append(header::SET_COOKIE, HeaderValue::from_str(&cookie)?);
    }
    Ok(response)
}

/// A masked CSRF token for an anonymous visitor's form, and the
/// `_forum_session` cookie to set when minting it created the session. Only
/// for pages that are never cached, such as the login page.
pub(crate) fn anonymous_csrf(
    state: &AppState,
    headers: &HeaderMap,
    settings: &SiteSettings,
) -> Result<(String, Option<String>), AppError> {
    let mut session = load_forum_session(state, headers);
    let stored = session.csrf_token();
    let masked = csrf::mask(&stored).ok_or(Unsupported("session csrf token not decodable"))?;
    Ok((masked, session.set_cookie(state, settings)?))
}

/// The page shell's viewer block for a logged-in guardian: the username
/// and a masked CSRF token from the `_forum_session` (created when
/// absent, which sets the cookie).
pub(crate) fn viewer_state(
    state: &AppState,
    headers: &HeaderMap,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<crate::html::ViewerState, AppError> {
    let Some(user) = guardian.user() else {
        return Ok(crate::html::ViewerState::default());
    };
    let mut session = load_forum_session(state, headers);
    let stored = session.csrf_token();
    let masked = csrf::mask(&stored).ok_or(Unsupported("session csrf token not decodable"))?;
    let urls = crate::url::Urls {
        config: &state.config,
        settings,
    };
    // The header's avatar, at the size the Ember client asks for.
    let avatar_url = crate::avatar::avatar_template(
        &urls,
        user.id,
        &user.username,
        user.uploaded_avatar_id,
        None,
    )?
    .replace("{size}", "48");
    Ok(crate::html::ViewerState {
        viewer: Some(crate::html::Viewer {
            username: user.username.clone(),
            csrf_token: masked,
            avatar_url,
            trust_level: user.trust_level,
            name: user.name.clone(),
            first_visit: user.previous_visit_at.is_none(),
            previous_visit_at: user.previous_visit_at.map(|at| at.and_utc()),
            staff: user.admin || user.moderator,
            can_send_private_messages: guardian.can_send_private_messages(settings)?,
            can_delete_all_posts_and_topics: guardian
                .in_setting_groups(settings, "delete_all_posts_and_topics_allowed_groups")?,
            can_view_raw_email: guardian
                .in_setting_groups(settings, "view_raw_email_allowed_groups")?,
            can_tag_topics: guardian.can_tag_topics(settings)?,
            text_size_cookie: crate::session::current::cookie(headers, "text_size").map(|c| {
                form_urlencoded::parse(format!("v={c}").as_bytes())
                    .next()
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default()
            }),
        }),
        set_cookie: session.set_cookie(state, settings)?,
    })
}
/// `invalid_credentials`
fn invalid_credentials(state: &AppState) -> Response {
    json_response(json!({
        "error": state.i18n.t("login.incorrect_username_email_or_password")
            .unwrap_or("Incorrect username, email or password")
    }))
}

/// POST /session(.json)
pub async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Peer(peer): Peer,
    uri: axum::http::Uri,
    mode: Option<axum::Extension<crate::readonly::Mode>>,
    body: Bytes,
) -> Result<Response, AppError> {
    let form = parse_form(&headers, &body);
    if !csrf_ok(&state, &headers, &form, "/session", "POST") {
        return Ok(bad_csrf());
    }
    if !is_xhr_or_json(&headers, "/session") {
        return Ok(render_empty());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if let Some(forbidden) = check_local_login_allowed(&state, &settings)? {
        return Ok(forbidden);
    }
    // rate_limit_login: per IP, failed logins too.
    let ip = crate::remote_ip::remote_ip(&headers, peer)?;
    if let Err(refused) = crate::rate_limiter::perform_each(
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
    .await?
    {
        return Ok(refused.into_response(&state.i18n));
    }
    let params = crate::params::parse(uri.query(), &headers, &body);
    for required in ["login", "password"] {
        if crate::params::require(&params, required).is_none() {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(json!({"errors": [format!("param is missing or the value is empty or invalid: {required}")]})),
            )
                .into_response());
        }
    }
    // A JSON password that is a number, boolean, array or hash is never
    // compared, even when its string form is the password.
    let Some(Value::String(password)) = params.get("password") else {
        return Ok(invalid_credentials(&state));
    };
    if password.chars().count() > 200 {
        return Ok(invalid_credentials(&state));
    }

    // normalized_login_param + User.find_by_username_or_email
    let login = params
        .get("login")
        .and_then(crate::params::scalar)
        .unwrap_or_default();
    let login = login.strip_prefix('@').unwrap_or(&login);
    let login: String = login.trim().to_lowercase().chars().take(101).collect();
    let user: Option<SessionUser> = if login.contains('@') {
        sqlx::query_as(&format!(
            "SELECT {SESSION_USER_COLUMNS} FROM users \
             INNER JOIN user_emails ON user_emails.user_id = users.id \
             WHERE lower(user_emails.email) = $1 LIMIT 1"
        ))
        .bind(&login)
        .fetch_optional(&mut *conn)
        .await?
    } else {
        sqlx::query_as(&format!(
            "SELECT {SESSION_USER_COLUMNS} FROM users WHERE username_lower = $1"
        ))
        .bind(&login)
        .fetch_optional(&mut *conn)
        .await?
    };
    // `raise Discourse::ReadOnly if @staff_writes_only_mode && !user&.staff?`
    if mode.is_some_and(|m| m.0.staff_writes_only)
        && !user.as_ref().is_some_and(|u| u.admin || u.moderator)
    {
        return Err(crate::readonly::ReadOnly.into());
    }
    // rate_limit_second_factor!(user), with a token sent: per IP, and per
    // username when the login found one.
    if param(&form, "second_factor_token").is_some_and(|t| !t.trim().is_empty()) {
        let mut limiters = vec![RateLimiter::new(
            None,
            &format!("second-factor-min-{ip}"),
            6,
            60,
        )];
        if let Some(user) = &user {
            limiters.push(RateLimiter::new(
                None,
                &format!("second-factor-min-{}", user.username),
                6,
                60,
            ));
        }
        if let Err(refused) =
            crate::rate_limiter::perform_each(&state.pool, state.config.rate_limits, limiters)
                .await?
        {
            return Ok(refused.into_response(&state.i18n));
        }
    }
    let Some(user) = user else {
        return Ok(invalid_credentials(&state));
    };
    let Some(check) = token::confirm_password(&mut conn, user.id, password).await? else {
        return Ok(invalid_credentials(&state));
    };
    if !check.matches {
        return Ok(invalid_credentials(&state));
    }
    if settings.get("must_approve_users")?.truthy() && !user.admin {
        let approved: bool = sqlx::query_scalar("SELECT approved FROM users WHERE id = $1")
            .bind(user.id)
            .fetch_one(&mut *conn)
            .await?;
        if !approved {
            return Ok(json_response(json!({
                "error": state.i18n.t("login.not_approved")
                    .unwrap_or("Your account hasn't been approved yet. You will be notified by email when you are ready to log in.")
            })));
        }
    }
    // Invite.invalidate_for_email
    let email: Option<String> =
        sqlx::query_scalar("SELECT email FROM user_emails WHERE user_id = $1 AND \"primary\"")
            .bind(user.id)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(email) = &email {
        sqlx::query("UPDATE invites SET invalidated_at = now() WHERE lower(email) = lower($1) AND invalidated_at IS NULL")
            .bind(email)
            .execute(&mut *conn)
            .await?;
    }
    if check.expired {
        return Ok(json_response(
            json!({"error": "expired", "reason": "expired"}),
        ));
    }
    // login_error_check
    if user.suspended() {
        return Err(Unsupported("suspended users at login (staff reason sanitizing)").into());
    }
    if crate::accounts::ip_blocked(&mut conn, &ip).await? {
        let error = state
            .i18n
            .t_with(
                "login.not_allowed_from_ip_address",
                &[("username", &user.username)],
            )
            .unwrap_or_else(|| {
                format!(
                    "You can't log in as {} from that IP address.",
                    user.username
                )
            });
        return Ok(json_response(json!({"error": error})));
    }
    if crate::accounts::block_admin_login(&mut conn, &settings, user.admin, &ip).await? {
        let error = state
            .i18n
            .t("login.admin_not_allowed_from_ip_address")
            .unwrap_or("You can't log in as admin from that IP address.");
        return Ok(json_response(json!({"error": error})));
    }
    // authenticate_second_factor
    let enabled = crate::second_factor::Enabled::load(&mut conn, &settings, user.id).await?;
    let rp = crate::webauthn::RelyingParty::new(&state.config, &settings)?;
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let attempt = crate::second_factor::Attempt::new(&params, &state.config, &rp, &mut session);
    let used_2fa_method = match crate::second_factor::authenticate(
        &mut conn,
        &state.i18n,
        user.id,
        &enabled,
        attempt,
    )
    .await?
    {
        Ok(used) => used,
        Err(failure) => {
            let failure = if enabled.security_keys {
                let session_id = session.server_session_id();
                crate::second_factor::stage_failure(
                    &mut conn,
                    &session_id,
                    user.id,
                    &enabled,
                    failure,
                )
                .await?
            } else {
                failure
            };
            let cookie = session.set_cookie(&state, &settings)?;
            return super::accounts::with_session_cookie(json_response(failure), cookie);
        }
    };
    // confirmed_2fa_during_login: a second factor other than a backup code.
    let confirmed_2fa = used_2fa_method.is_some_and(|m| m != crate::second_factor::BACKUP_CODES);
    // user.active && user.email_confirmed?
    let email_confirmed = email_confirmed(&mut conn, user.id, email.as_deref()).await?;
    if !user.active || !email_confirmed {
        return not_activated(
            &state,
            &settings,
            &mut conn,
            &mut session,
            user.id,
            email.as_deref(),
        )
        .await;
    }
    complete_login(
        &state,
        &settings,
        conn,
        &headers,
        peer,
        &uri,
        user,
        param(&form, "timezone"),
        confirmed_2fa,
    )
    .await
}

/// `not_activated(user)`: the session told which account may have its
/// activation email sent again or changed.
pub(super) async fn not_activated(
    state: &AppState,
    settings: &SiteSettings,
    conn: &mut sqlx::PgConnection,
    session: &mut crate::session::forum::ForumSession,
    user_id: i32,
    email: Option<&str>,
) -> Result<Response, AppError> {
    session.map.insert(
        super::accounts::ACTIVATE_USER_KEY.into(),
        Scalar::Int(user_id.into()),
    );
    session.changed = true;
    // user.find_email: where the last signup email went, when that is an
    // address.
    let last_sent: Option<String> = sqlx::query_scalar(
        "SELECT to_address FROM email_logs WHERE user_id = $1 AND email_type = 'signup' \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let sent_to = last_sent
        .filter(|a| crate::accounts::valid_email(a))
        .or_else(|| email.map(str::to_string));
    let cookie = session.set_cookie(state, settings)?;
    super::accounts::with_session_cookie(
        json_response(json!({
            "error": state.i18n.t("login.not_activated")
                .unwrap_or("You can't log in yet. We sent an activation email to you. Please follow the instructions in the email to activate your account."),
            "reason": "not_activated",
            "sent_to_email": sent_to,
            "current_email": email,
        })),
        cookie,
    )
}

/// `user.email_confirmed?`: a confirmed token for the primary email, no
/// tokens at all, or the email DiscourseConnect vouched for.
pub(super) async fn email_confirmed(
    conn: &mut sqlx::PgConnection,
    user_id: i32,
    email: Option<&str>,
) -> Result<bool, sqlx::Error> {
    Ok(match email {
        Some(email) => {
            let confirmed: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM email_tokens WHERE user_id = $1 AND email = $2 AND confirmed)",
            )
            .bind(user_id)
            .bind(email)
            .fetch_one(&mut *conn)
            .await?;
            let any_tokens: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM email_tokens WHERE user_id = $1)")
                    .bind(user_id)
                    .fetch_one(&mut *conn)
                    .await?;
            let sso_email: Option<Option<String>> = sqlx::query_scalar(
                "SELECT external_email FROM single_sign_on_records WHERE user_id = $1",
            )
            .bind(user_id)
            .fetch_optional(&mut *conn)
            .await?;
            confirmed
                || !any_tokens
                || sso_email
                    .flatten()
                    .is_some_and(|e| e.to_lowercase() == email.to_lowercase())
        }
        None => false,
    })
}

/// `login(user, passkey_login:, second_factor_auth_result:)`: timezone,
/// log_on_user, then the DiscourseConnect provider request waiting on the
/// login or UserSerializer.
#[allow(clippy::too_many_arguments)]
pub(super) async fn complete_login(
    state: &AppState,
    settings: &SiteSettings,
    mut conn: sqlx::pool::PoolConnection<sqlx::Postgres>,
    headers: &HeaderMap,
    peer: Option<std::net::SocketAddr>,
    uri: &axum::http::Uri,
    mut user: SessionUser,
    timezone: Option<&str>,
    confirmed_2fa: bool,
) -> Result<Response, AppError> {
    crate::accounts::update_timezone_if_missing(&mut conn, user.id, timezone).await?;
    let ip = crate::remote_ip::remote_ip(headers, peer)?;
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let (token, unhashed) = token::generate(
        &mut conn,
        user.id,
        &state.keys.secret_key_base,
        user_agent.as_deref(),
        &ip,
        // log_on_user logs REQUEST_PATH, the path without the query.
        Some(uri.path()),
    )
    .await?;
    // Auth::SessionConfirmation.mark_fresh_login!: the new token trusted
    // for the security actions for five minutes.
    let mut forum = crate::session::forum::load_forum_session(state, headers);
    let forum_session_id = forum.server_session_id();
    crate::auth::session_confirmation::mark_fresh_login(
        &mut conn,
        headers,
        &forum_session_id,
        user.id,
        token.id,
        None,
    )
    .await?;
    let forum_cookie = forum.set_cookie(state, settings)?;
    if user.staged {
        sqlx::query("UPDATE users SET staged = false WHERE id = $1")
            .bind(user.id)
            .execute(&mut *conn)
            .await?;
        // unstage!'s user_unstaged, to discourse-narrative-bot.
        crate::plugins::narrative_bot::user_unstaged(&mut conn, settings, user.id).await?;
    }
    let grants = crate::roles::bootstrap_first_admin(
        &mut conn,
        &state.i18n,
        &state.config.globals,
        &state.site_setting_defs,
        user.id,
    )
    .await?;
    user.admin |= grants.admin;
    user.moderator |= grants.moderator;
    token::enforce_session_count_limit(
        &mut conn,
        user.id,
        settings.get("maximum_session_age")?.to_i(),
    )
    .await?;
    // user.logged_in: user_logged_in's web hooks.
    crate::web_hooks::enqueue_user_hooks(
        &mut conn,
        &crate::web_hooks::Payloads {
            settings,
            i18n: &state.i18n,
            config: &state.config,
        },
        "user_logged_in",
        user.id,
    )
    .await?;
    // ... and user_first_logged_in, to discourse-narrative-bot.
    crate::plugins::narrative_bot::user_logged_in(&mut conn, settings, user.id).await?;
    let cookie = current::auth_cookie(&state.keys, settings, &user, &unhashed)?;

    // `if payload = cookies.delete(:sso_payload)`: the DiscourseConnect
    // provider request the login page was shown for, answered now.
    if let Some(payload) = current::cookie(headers, "sso_payload") {
        let payload = form_urlencoded::parse(format!("v={payload}").as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        drop(conn);
        let base_path = state.config.globals.relative_url_root();
        let mut cookies = vec![
            cookie,
            format!(
                "sso_payload=; path={}; max-age=0; expires=Thu, 01 Jan 1970 00:00:00 GMT",
                if base_path.is_empty() { "/" } else { base_path }
            ),
        ];
        cookies.extend(forum_cookie);
        let mut response = super::discourse_connect::provider_after_login(
            state,
            settings,
            headers,
            uri,
            user.id,
            &payload,
            cookies,
            confirmed_2fa,
        )
        .await?;
        response.headers_mut().insert(
            "x-discourse-username",
            HeaderValue::from_str(&user.username)?,
        );
        return Ok(response);
    }

    // The body: UserSerializer for the user themselves, seen as them
    // (log_on_user has set current_user). The request carried no auth
    // cookie, so no token is the active one.
    let guardian = crate::guardian::Guardian::for_user(&mut conn, &user).await?;
    let urls = Urls {
        config: &state.config,
        settings,
    };
    let profile = crate::users::User::find_active(&mut conn, &user.username)
        .await?
        .ok_or(Unsupported(
            "logging in a user the profile loader cannot see",
        ))?;
    let doc = crate::users::Users {
        conn: &mut conn,
        settings,
        i18n: &state.i18n,
        guardian: &guardian,
        urls: &urls,
        base_path: state.config.globals.relative_url_root(),
        auth_token: None,
    }
    .show(&profile)
    .await?;
    let mut response = json_response(doc);
    response.headers_mut().insert(
        "x-discourse-username",
        HeaderValue::from_str(&user.username)?,
    );
    response
        .headers_mut()
        .append(header::SET_COOKIE, HeaderValue::from_str(&cookie)?);
    if let Some(forum_cookie) = forum_cookie {
        response
            .headers_mut()
            .append(header::SET_COOKIE, HeaderValue::from_str(&forum_cookie)?);
    }
    Ok(response)
}

#[derive(Deserialize, Default)]
pub struct EnterParams {
    redirect: Option<String>,
}

/// POST /login (static#enter): the hidden form the client submits after a
/// successful login; redirects to a path on this site.
pub async fn enter(
    State(state): State<AppState>,
    Query(query): Query<EnterParams>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AppError> {
    let form = parse_form(&headers, &body);
    let redirect = param(&form, "redirect")
        .map(str::to_string)
        .or(query.redirect)
        .unwrap_or_default();
    let base_path = state.config.globals.relative_url_root();
    // extract_redirect_param: a path on this host, not the login page.
    let safe = redirect.starts_with('/')
        && !redirect.starts_with("//")
        && !redirect.starts_with(&format!("{base_path}/login"))
        && !redirect.contains('.')
        && !redirect.contains(char::is_whitespace);
    let destination = if safe && !redirect.is_empty() {
        redirect
    } else {
        format!("{base_path}/")
    };
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost");
    Ok((
        StatusCode::FOUND,
        [(header::LOCATION, format!("http://{host}{destination}"))],
    )
        .into_response())
}

/// DELETE /session/{username}(.json)
pub async fn destroy(
    State(state): State<AppState>,
    Path(username): Path<String>,
    headers: HeaderMap,
    axum::Extension(incoming): axum::Extension<Incoming>,
    body: Bytes,
) -> Result<Response, AppError> {
    let form = parse_form(&headers, &body);
    let path = format!("/session/{username}");
    if !csrf_ok(&state, &headers, &form, &path, "DELETE") {
        return Ok(bad_csrf());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let base_path = state.config.globals.relative_url_root();
    let return_url = param(&form, "return_url")
        .filter(|u| local_return_url(u))
        .map(str::to_string);
    let mut redirect_url = return_url.or_else(|| settings.get("logout_redirect").ok()?.presence());
    if redirect_url.is_none() && settings.get("login_required")?.truthy() {
        let uses_sso = settings.get("enable_discourse_connect")?.truthy();
        let has_one_auth = !settings.get("enable_local_logins")?.truthy()
            && crate::auth::enabled(&settings)?.len() == 1;
        if uses_sso || has_one_auth {
            redirect_url = Some(format!("{base_path}/login-required"));
        }
    }
    let mut redirect_url = redirect_url.unwrap_or_else(|| format!("{base_path}/"));
    // before_session_destroy: openid-connect's RP-initiated logout.
    if let Some(session) = &incoming.session {
        let http = crate::auth::oauth2::Http {
            fetcher: crate::final_destination::Fetcher {
                settings: &settings,
                urls: Urls {
                    config: &state.config,
                    settings: &settings,
                },
            },
            user_agent: crate::schema::user_agent(),
        };
        if let Some(url) = crate::plugins::openid_connect::logout_redirect(
            &mut conn,
            &settings,
            &http,
            session.user.id,
        )
        .await?
        {
            redirect_url = url;
        }
    }
    log_off(
        &state,
        &mut conn,
        &settings,
        &headers,
        &incoming,
        &redirect_url,
    )
    .await
}

/// The rest of SessionController#destroy once the redirect url is known
/// (DiscourseConnect's provider logout passes its return url): the auth
/// token (or every token, log_out_strict) gone, user_logged_out's hooks,
/// then the redirect, or its url to an xhr request.
pub(super) async fn log_off(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    headers: &HeaderMap,
    incoming: &Incoming,
    redirect_url: &str,
) -> Result<Response, AppError> {
    if let Some(session) = &incoming.session {
        if settings.get("log_out_strict")?.truthy() {
            sqlx::query("DELETE FROM user_auth_tokens WHERE user_id = $1")
                .bind(session.user.id)
                .execute(&mut *conn)
                .await?;
        } else {
            sqlx::query("DELETE FROM user_auth_tokens WHERE id = $1")
                .bind(session.token.id)
                .execute(&mut *conn)
                .await?;
        }
        // user.logged_out, or the user_logged_out event: its web hooks.
        crate::web_hooks::enqueue_user_hooks(
            &mut *conn,
            &crate::web_hooks::Payloads {
                settings,
                i18n: &state.i18n,
                config: &state.config,
            },
            "user_logged_out",
            session.user.id,
        )
        .await?;
    }
    let xhr = headers
        .get("x-requested-with")
        .is_some_and(|v| v.as_bytes() == b"XMLHttpRequest");
    let mut response = if xhr {
        json_response(json!({"redirect_url": redirect_url}))
    } else {
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("localhost");
        // A trusted return url (another site's) is absolute.
        let location = if redirect_url.contains("://") {
            redirect_url.to_string()
        } else {
            format!("http://{host}{redirect_url}")
        };
        (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
    };
    if let Some(session) = &incoming.session {
        response.headers_mut().insert(
            "x-discourse-username",
            HeaderValue::from_str(&session.user.username)?,
        );
    }
    if incoming.had_token_cookie {
        let cookie = current::delete_auth_cookie(settings)?;
        response
            .headers_mut()
            .append(header::SET_COOKIE, HeaderValue::from_str(&cookie)?);
    }
    Ok(response)
}

/// GET /session/current(.json): anonymous is an empty 404.
pub async fn current(
    State(state): State<AppState>,
    axum::Extension(incoming): axum::Extension<Incoming>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    // The cookie's session, or an API key's user (no token, so never
    // authenticated with OAuth).
    let user = match (&incoming.session, incoming.guardian.user_id()) {
        (Some(session), _) => Some((
            session.user.clone(),
            session.token.authenticated_with_oauth.unwrap_or(false),
        )),
        (None, Some(id)) => SessionUser::load(&mut conn, id).await?.map(|u| (u, false)),
        (None, None) => None,
    };
    let Some((user, oauth)) = user else {
        return Ok((
            StatusCode::NOT_FOUND,
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache, no-store"),
            ],
            "",
        )
            .into_response());
    };
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let doc = crate::current_user::serialize(&mut conn, &state, &settings, &user, oauth).await?;
    let mut response = json_response(json!({"current_user": doc}));
    response.headers_mut().insert(
        "x-discourse-username",
        HeaderValue::from_str(&user.username)?,
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::local_return_url;

    #[test]
    fn return_urls_must_be_local_paths() {
        for ok in ["/", "/t/hello/1", "/latest?order=x#top", "/a%20b", "/a:b@c"] {
            assert!(local_return_url(ok), "{ok}");
        }
        for bad in [
            "/\\evil.com",
            "//evil.com",
            "///evil.com",
            "http://evil.com/",
            "evil.com",
            "/a b",
            "/%zz",
            "/caf\u{e9}",
            "",
        ] {
            assert!(!local_return_url(bad), "{bad}");
        }
    }
}
