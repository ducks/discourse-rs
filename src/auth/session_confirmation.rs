//! `Auth::SessionConfirmation` (lib/auth/session_confirmation.rb): what
//! makes a browser session trusted for the security actions. A login
//! younger than five minutes, a confirmation (password, passkey, emailed
//! code, or a fresh round trip through a connected login provider), each
//! tied to the browser's auth token in the server session.

use axum::http::HeaderMap;
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::session::current::Incoming;
use crate::session::server;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

pub const FRESH_LOGIN_SESSION_KEY: &str = "fresh-login-session";
/// `FRESH_LOGIN_LIFETIME`
pub const FRESH_LOGIN_LIFETIME: i64 = 5 * 60;
pub const CONFIRMED_SESSION_KEY: &str = "confirmed-session";
pub const EMAIL_CODE_SESSION_KEY: &str = "confirm-session-email-code";
pub const EXTERNAL_CONFIRM_KEY: &str = "confirm-session-external";
/// `EXTERNAL_CONFIRM_LIFETIME`
pub const EXTERNAL_CONFIRM_LIFETIME: i64 = 5 * 60;

const EMAIL_CODE_PURPOSE: i32 = crate::accounts::code_purposes::SESSION_CONFIRMATION;
/// `EmailLoginCode::CODE_LENGTH`
const CODE_LENGTH: usize = 6;
/// `EmailLoginCode::MAX_ATTEMPTS`
const MAX_ATTEMPTS: i32 = 5;
/// `EmailLoginCode::VALID_FOR`
pub const CODE_VALID_FOR: i64 = 10 * 60;

/// The request's current user as the confirmation checks see it.
#[derive(Debug, Clone)]
pub struct Current {
    pub user_id: i32,
    /// `current_user.anonymous?`: an anonymous mode shadow.
    pub anonymous: bool,
    pub impersonating: bool,
    /// `is_api? || is_user_api?`: an API key, not the cookie, made the
    /// request.
    pub api: bool,
    /// `browser_token(request, current_user)`'s id.
    pub token_id: Option<i32>,
}

impl Current {
    /// None for an anonymous request.
    pub async fn load(
        conn: &mut PgConnection,
        settings: &SiteSettings,
        incoming: &Incoming,
        headers: &HeaderMap,
    ) -> Result<Option<Current>, AppError> {
        let Some(user) = incoming.guardian.user() else {
            return Ok(None);
        };
        let anonymous = settings.get("allow_anonymous_mode")?.truthy()
            && user.trust_level >= 1
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM anonymous_users WHERE user_id = $1)",
            )
            .bind(user.id)
            .fetch_one(&mut *conn)
            .await?;
        let impersonating = user.is_impersonating();
        // A cookie session is the only kind with a token; an API key's
        // request has none.
        let api = incoming.session.is_none();
        let token_id = incoming
            .session
            .as_ref()
            .filter(|_| !anonymous && !impersonating && !shared_session(headers))
            .filter(|s| s.token.user_id == user.id)
            .map(|s| s.token.id);
        Ok(Some(Current {
            user_id: user.id,
            anonymous,
            impersonating,
            api,
            token_id,
        }))
    }

    /// `anonymous? || is_impersonating || is_api? || is_user_api?`
    pub fn refused(&self) -> bool {
        self.anonymous || self.impersonating || self.api
    }
}

/// `HTTP_X_SHARED_SESSION_KEY`: a request from a shared session, which
/// never stands for the browser's own.
fn shared_session(headers: &HeaderMap) -> bool {
    headers
        .get("x-shared-session-key")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| !crate::ruby::is_blank(v))
}

/// Whether a login on this request is a browser's: `browser_token`
/// right after log_on_user, whose token is the new one (not an API key's
/// request or a shared session's).
pub fn login_is_browser(headers: &HeaderMap) -> bool {
    !shared_session(headers)
        && !headers.contains_key(crate::session::api_key::HEADER_API_KEY)
        && !headers.contains_key(crate::session::user_api_key::HEADER_USER_API_KEY)
}

/// `mark_fresh_login!(request, user, expires_at:)` for the token a login
/// just made: trusted until `expires_at` (five minutes from now unless
/// given).
pub async fn mark_fresh_login(
    conn: &mut PgConnection,
    headers: &HeaderMap,
    session_id: &str,
    user_id: i32,
    token_id: i32,
    expires_at: Option<i64>,
) -> Result<(), sqlx::Error> {
    let now = crate::clock::now().timestamp();
    let expires_at = expires_at.unwrap_or(now + FRESH_LOGIN_LIFETIME);
    let ttl = expires_at - now;
    if ttl <= 0 || !login_is_browser(headers) {
        return Ok(());
    }
    server::set(
        conn,
        session_id,
        FRESH_LOGIN_SESSION_KEY,
        &json!([user_id, token_id, expires_at]),
        ttl,
    )
    .await
}

/// `fresh_login?(request, user)`
pub async fn fresh_login(
    conn: &mut PgConnection,
    session_id: &str,
    current: &Current,
) -> Result<bool, sqlx::Error> {
    let Some(token_id) = current.token_id else {
        return Ok(false);
    };
    let stored = server::get(conn, session_id, FRESH_LOGIN_SESSION_KEY).await?;
    let Some(Value::Array(stored)) = stored else {
        return Ok(false);
    };
    Ok(
        stored.first().and_then(Value::as_i64) == Some(i64::from(current.user_id))
            && stored.get(1).and_then(Value::as_i64) == Some(i64::from(token_id))
            && stored
                .get(2)
                .and_then(Value::as_i64)
                .is_some_and(|at| at > crate::clock::now().timestamp()),
    )
}

/// `mark_confirmed!(request, user, local:)`: false without a browser token.
pub async fn mark_confirmed(
    conn: &mut PgConnection,
    session_id: &str,
    current: &Current,
    local: bool,
) -> Result<bool, sqlx::Error> {
    let Some(token_id) = current.token_id else {
        return Ok(false);
    };
    server::set(
        conn,
        session_id,
        CONFIRMED_SESSION_KEY,
        &json!([current.user_id, token_id, local]),
        server::EXPIRY_SECONDS,
    )
    .await?;
    Ok(true)
}

/// `confirmed?(request, user, local_logins_available:)`: a local
/// confirmation stops counting once local logins are off.
pub async fn confirmed(
    conn: &mut PgConnection,
    session_id: &str,
    current: &Current,
    local_logins_available: bool,
) -> Result<bool, sqlx::Error> {
    let Some(token_id) = current.token_id else {
        return Ok(false);
    };
    let Some(Value::Array(stored)) = server::get(conn, session_id, CONFIRMED_SESSION_KEY).await?
    else {
        return Ok(false);
    };
    if stored.first().and_then(Value::as_i64) != Some(i64::from(current.user_id))
        || stored.get(1).and_then(Value::as_i64) != Some(i64::from(token_id))
    {
        return Ok(false);
    }
    let local = stored.get(2).and_then(Value::as_bool).unwrap_or(false);
    Ok(!(local && !local_logins_available))
}

/// The primary address, as `user.email` has it.
pub async fn primary_email(
    conn: &mut PgConnection,
    user_id: i32,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT email FROM user_emails WHERE user_id = $1 AND \"primary\"")
        .bind(user_id)
        .fetch_optional(conn)
        .await
}

/// `issue_email_code!(request, user)`: a session confirmation code for
/// the user's address, remembered for this browser's token and mailed by
/// send_session_confirmation_code. None without a browser token.
pub async fn issue_email_code(
    conn: &mut PgConnection,
    state: &AppState,
    session_id: &str,
    current: &Current,
) -> Result<Option<i64>, AppError> {
    let Some(token_id) = current.token_id else {
        return Ok(None);
    };
    let email = primary_email(&mut *conn, current.user_id)
        .await?
        .unwrap_or_default();
    let (id, code) = crate::accounts::generate_login_code(
        &mut *conn,
        &email,
        EMAIL_CODE_PURPOSE,
        &state.keys.secret_key_base,
    )
    .await?;
    server::set(
        &mut *conn,
        session_id,
        EMAIL_CODE_SESSION_KEY,
        &json!({ "login_code_id": id, "user_id": current.user_id, "token_id": token_id }),
        CODE_VALID_FOR,
    )
    .await?;
    crate::jobs::enqueue(
        &mut *conn,
        "send_session_confirmation_code",
        json!({
            "user_id": current.user_id,
            "to_address": email.to_lowercase(),
            "code": code,
        }),
    )
    .await?;
    Ok(Some(id))
}

/// `verify_email_code!(request, user, code, mark_confirmed:)`: the code
/// this browser was sent, still active, for the user's address. A wrong
/// guess burns an attempt (the last one forgets the code); a right one
/// consumes it.
pub async fn verify_email_code(
    conn: &mut PgConnection,
    state: &AppState,
    session_id: &str,
    current: &Current,
    submitted: &str,
    mark: bool,
) -> Result<bool, AppError> {
    let Some(token_id) = current.token_id else {
        return Ok(false);
    };
    let code = submitted.trim();
    if code.len() != CODE_LENGTH || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(false);
    }
    let Some(Value::Object(stored)) = server::get(conn, session_id, EMAIL_CODE_SESSION_KEY).await?
    else {
        return Ok(false);
    };
    if stored.get("user_id").and_then(Value::as_i64) != Some(i64::from(current.user_id))
        || stored.get("token_id").and_then(Value::as_i64) != Some(i64::from(token_id))
    {
        return Ok(false);
    }
    // EmailLoginCode.session_confirmation.active.find_by(id:)
    let found: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT id, email, code_hash FROM email_login_codes WHERE id = $1 AND purpose = $2 \
         AND consumed_at IS NULL AND expires_at > clock_timestamp() AND attempts < $3",
    )
    .bind(stored.get("login_code_id").and_then(Value::as_i64))
    .bind(EMAIL_CODE_PURPOSE)
    .bind(MAX_ATTEMPTS)
    .fetch_optional(&mut *conn)
    .await?;
    let email = primary_email(&mut *conn, current.user_id)
        .await?
        .unwrap_or_default();
    let Some((id, _, code_hash)) =
        found.filter(|(_, e, _)| e.to_lowercase() == email.to_lowercase())
    else {
        server::delete(conn, session_id, EMAIL_CODE_SESSION_KEY).await?;
        return Ok(false);
    };
    // EmailLoginCode#verify: an attempt burned up front, given back on
    // success.
    let attempts: Option<i32> = sqlx::query_scalar(
        "UPDATE email_login_codes SET attempts = attempts + 1 WHERE id = $1 AND attempts < $2 \
         RETURNING attempts",
    )
    .bind(id)
    .bind(MAX_ATTEMPTS)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(attempts) = attempts else {
        return Ok(false);
    };
    let matches = crate::accounts::hash_login_code(code, &state.keys.secret_key_base) == code_hash;
    if !matches {
        if attempts >= MAX_ATTEMPTS {
            server::delete(conn, session_id, EMAIL_CODE_SESSION_KEY).await?;
        }
        return Ok(false);
    }
    sqlx::query("UPDATE email_login_codes SET attempts = 0 WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    // consume!
    let consumed = sqlx::query(
        "UPDATE email_login_codes SET consumed_at = clock_timestamp() \
         WHERE id = $1 AND consumed_at IS NULL",
    )
    .bind(id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    server::delete(conn, session_id, EMAIL_CODE_SESSION_KEY).await?;
    if consumed != 1 {
        return Ok(false);
    }
    if !mark {
        return Ok(true);
    }
    Ok(mark_confirmed(conn, session_id, current, true).await?)
}

/// `start_external_confirmation!(request, user, provider:)`: the login
/// provider's next callback for this browser confirms the session
/// instead of logging in.
pub async fn start_external_confirmation(
    conn: &mut PgConnection,
    session_id: &str,
    current: &Current,
    provider: &str,
) -> Result<bool, sqlx::Error> {
    if crate::ruby::is_blank(provider) {
        return Ok(false);
    }
    let Some(token_id) = current.token_id else {
        return Ok(false);
    };
    server::set(
        conn,
        session_id,
        EXTERNAL_CONFIRM_KEY,
        &json!({ "user_id": current.user_id, "token_id": token_id, "provider": provider }),
        EXTERNAL_CONFIRM_LIFETIME,
    )
    .await?;
    Ok(true)
}

/// What `start_external_confirmation!` kept.
#[derive(Debug, Clone)]
pub struct ExternalConfirmation {
    pub user_id: Option<i64>,
    pub token_id: Option<i64>,
    pub provider: Option<String>,
}

/// `consume_external_confirmation!(request)`
pub async fn consume_external_confirmation(
    conn: &mut PgConnection,
    session_id: &str,
) -> Result<Option<ExternalConfirmation>, sqlx::Error> {
    let Some(Value::Object(data)) = server::get(conn, session_id, EXTERNAL_CONFIRM_KEY).await?
    else {
        return Ok(None);
    };
    server::delete(conn, session_id, EXTERNAL_CONFIRM_KEY).await?;
    Ok(Some(ExternalConfirmation {
        user_id: data.get("user_id").and_then(Value::as_i64),
        token_id: data.get("token_id").and_then(Value::as_i64),
        provider: data
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_string),
    }))
}

/// `clear_external_confirmation!(request)`
pub async fn clear_external_confirmation(
    conn: &mut PgConnection,
    session_id: &str,
) -> Result<(), sqlx::Error> {
    server::delete(conn, session_id, EXTERNAL_CONFIRM_KEY).await
}

/// `connected_external_providers(user)`: the enabled providers (none
/// with a custom url here) the user has an account with, by name.
pub async fn connected_external_providers(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    current: Option<&Current>,
) -> Result<Vec<&'static str>, AppError> {
    let Some(current) = current.filter(|c| !c.anonymous) else {
        return Ok(Vec::new());
    };
    if settings.get("enable_discourse_connect")?.truthy() {
        return Ok(Vec::new());
    }
    let connected: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT provider_name FROM user_associated_accounts WHERE user_id = $1",
    )
    .bind(current.user_id)
    .fetch_all(conn)
    .await?;
    Ok(crate::auth::enabled(settings)?
        .into_iter()
        .filter(|p| connected.iter().any(|c| c == p.name))
        .map(|p| p.name)
        .collect())
}

/// `ActiveModel::Type::Boolean.new.cast(value)`: blank is nil, and the
/// false spellings are false.
pub fn cast_boolean(value: &str) -> bool {
    !value.is_empty() && !matches!(value, "0" | "f" | "F" | "false" | "FALSE" | "off" | "OFF")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn booleans_cast_as_active_model_does() {
        for yes in ["true", "1", "t", "on", "yes", "TRUE", "Off", "False"] {
            assert!(cast_boolean(yes), "{yes}");
        }
        for no in ["", "0", "f", "F", "false", "off", "FALSE", "OFF"] {
            assert!(!cast_boolean(no), "{no}");
        }
    }

    #[test]
    fn a_login_with_a_key_or_shared_session_is_not_a_browser_login() {
        let mut headers = HeaderMap::new();
        assert!(login_is_browser(&headers));
        headers.insert("x-shared-session-key", "abc".parse().unwrap());
        assert!(!login_is_browser(&headers));
        let mut headers = HeaderMap::new();
        headers.insert("api-key", "k".parse().unwrap());
        assert!(!login_is_browser(&headers));
        let mut headers = HeaderMap::new();
        headers.insert("user-api-key", "k".parse().unwrap());
        assert!(!login_is_browser(&headers));
    }
}
