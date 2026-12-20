//! `SecondFactor::AuthManager` (lib/second_factor/auth_manager.rb): an
//! action that needs the acting user's second factor stages a challenge
//! in the server session, the browser completes it at /session/2fa, and
//! the action is replayed with the challenge's nonce.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::i18n::I18n;
use crate::site_settings::SiteSettings;
use crate::{AppError, Unsupported};

/// The server session key the challenge lives under.
pub const CHALLENGE_KEY: &str = "current_second_factor_auth_challenge";
/// `MAX_CHALLENGE_AGE`
const MAX_CHALLENGE_AGE_SECONDS: i64 = 5 * 60;

/// `SecondFactor::BadChallenge`: its translation key and status.
pub struct BadChallenge {
    pub key: &'static str,
    pub status: StatusCode,
}

impl BadChallenge {
    fn not_found() -> Self {
        Self {
            key: "second_factor_auth.challenge_not_found",
            status: StatusCode::NOT_FOUND,
        }
    }

    pub fn message(&self, i18n: &I18n) -> String {
        i18n.t(self.key).unwrap_or(self.key).to_string()
    }

    /// The `rescue_from SecondFactor::BadChallenge` response.
    pub fn response(&self, i18n: &I18n) -> Response {
        (self.status, Json(json!({ "error": self.message(i18n) }))).into_response()
    }
}

/// `AuthManager.find_second_factor_challenge(nonce:, server_session:,
/// target_user:)`
pub async fn find(
    conn: &mut PgConnection,
    session_id: &str,
    nonce: &str,
    target_user_id: Option<i32>,
) -> Result<Result<Map<String, Value>, BadChallenge>, AppError> {
    let stored = crate::session::server::get(conn, session_id, CHALLENGE_KEY).await?;
    // Stored as JSON text, as Rails keeps it.
    let challenge = match stored {
        Some(Value::String(text)) if !text.trim().is_empty() => {
            serde_json::from_str::<Value>(&text)
                .map_err(|_| Unsupported("an unreadable second factor challenge"))?
        }
        _ => return Ok(Err(BadChallenge::not_found())),
    };
    let Value::Object(challenge) = challenge else {
        return Err(Unsupported("an unreadable second factor challenge").into());
    };
    if challenge.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return Ok(Err(BadChallenge::not_found()));
    }
    if let Some(target) = target_user_id
        && challenge.get("target_user_id").and_then(Value::as_i64) != Some(i64::from(target))
    {
        return Ok(Err(BadChallenge::not_found()));
    }
    let generated_at = challenge
        .get("generated_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if generated_at < crate::clock::now().timestamp() - MAX_CHALLENGE_AGE_SECONDS {
        return Ok(Err(BadChallenge {
            key: "second_factor_auth.challenge_expired",
            status: StatusCode::UNAUTHORIZED,
        }));
    }
    Ok(Ok(challenge))
}

/// `server_session[CHALLENGE_KEY] = challenge.to_json`
pub async fn store(
    conn: &mut PgConnection,
    session_id: &str,
    challenge: &Map<String, Value>,
) -> Result<(), sqlx::Error> {
    let text = Value::Object(challenge.clone()).to_string();
    crate::session::server::set(
        conn,
        session_id,
        CHALLENGE_KEY,
        &Value::String(text),
        crate::session::server::EXPIRY_SECONDS,
    )
    .await
}

pub async fn delete(conn: &mut PgConnection, session_id: &str) -> Result<(), sqlx::Error> {
    crate::session::server::delete(conn, session_id, CHALLENGE_KEY).await
}

/// `UserSecondFactor.methods` the default AuthManager allows: TOTP,
/// security keys and passkeys (backup codes only when an action allows
/// them).
pub const DEFAULT_ALLOWED_METHODS: [i64; 3] = [
    crate::second_factor::TOTP,
    crate::second_factor::SECURITY_KEY,
    crate::second_factor::PASSKEY,
];

/// `valid_second_factor_method_for_user?(method)`
pub async fn valid_method_for_user(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    user_id: i32,
    method: i64,
) -> Result<bool, AppError> {
    let enabled = crate::second_factor::Enabled::load(&mut *conn, settings, user_id).await?;
    Ok(enabled.valid_method(method))
}

/// What `second_factor_auth_required!` hands `initiate_second_factor_auth`.
pub struct Required<'a> {
    pub callback_method: &'a str,
    pub callback_path: &'a str,
    pub callback_params: Value,
    pub target_user_id: i32,
    pub description: Option<String>,
    pub redirect_url: Option<String>,
}

/// `initiate_second_factor_auth`: the challenge staged with the default
/// allowed methods; its nonce.
pub async fn initiate(
    conn: &mut PgConnection,
    session_id: &str,
    required: Required<'_>,
) -> Result<String, sqlx::Error> {
    let nonce = new_nonce();
    let mut challenge = Map::new();
    challenge.insert("nonce".into(), json!(nonce));
    challenge.insert("callback_method".into(), json!(required.callback_method));
    challenge.insert("callback_path".into(), json!(required.callback_path));
    challenge.insert("callback_params".into(), required.callback_params);
    challenge.insert("allowed_methods".into(), json!(DEFAULT_ALLOWED_METHODS));
    challenge.insert(
        "generated_at".into(),
        json!(crate::clock::now().timestamp()),
    );
    challenge.insert("target_user_id".into(), json!(required.target_user_id));
    if let Some(description) = required.description {
        challenge.insert("description".into(), json!(description));
    }
    if let Some(url) = required.redirect_url.filter(|u| !u.is_empty()) {
        challenge.insert("redirect_url".into(), json!(url));
    }
    store(conn, session_id, &challenge).await?;
    Ok(nonce)
}

/// `start!` for an action with a `challenge_scope`: the challenge staged
/// with the action's class name and scope, which `complete_action`
/// checks; its nonce.
pub async fn initiate_action(
    conn: &mut PgConnection,
    session_id: &str,
    required: Required<'_>,
    action: &str,
    scope: &str,
) -> Result<String, sqlx::Error> {
    let nonce = initiate(&mut *conn, session_id, required).await?;
    let stored = crate::session::server::get(&mut *conn, session_id, CHALLENGE_KEY).await?;
    if let Some(Value::String(text)) = stored
        && let Ok(Value::Object(mut challenge)) = serde_json::from_str::<Value>(&text)
    {
        challenge.insert("action".into(), json!(action));
        challenge.insert("scope".into(), json!(scope));
        store(&mut *conn, session_id, &challenge).await?;
    }
    Ok(nonce)
}

/// `run!` with a nonce, through `complete!`: the challenge of this
/// action and scope for the current user, completed, taken out of the
/// session; its callback params.
pub async fn complete_action(
    conn: &mut PgConnection,
    session_id: &str,
    nonce: &str,
    current_user_id: i32,
    action: &str,
    scope: &str,
) -> Result<Result<Map<String, Value>, BadChallenge>, AppError> {
    let challenge = match find(&mut *conn, session_id, nonce, Some(current_user_id)).await? {
        Ok(c) => c,
        Err(bad) => return Ok(Err(bad)),
    };
    if challenge.get("action").and_then(Value::as_str) != Some(action)
        || challenge.get("scope").and_then(Value::as_str) != Some(scope)
    {
        return Ok(Err(BadChallenge::not_found()));
    }
    if challenge.get("successful") != Some(&Value::Bool(true)) {
        return Ok(Err(BadChallenge {
            key: "second_factor_auth.challenge_not_completed",
            status: StatusCode::UNAUTHORIZED,
        }));
    }
    delete(&mut *conn, session_id).await?;
    Ok(Ok(match challenge.get("callback_params") {
        Some(Value::Object(p)) => p.clone(),
        _ => Map::new(),
    }))
}

/// Whether the user has a second factor the default AuthManager allows
/// (else `no_second_factors_enabled!`).
pub async fn any_method(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    user_id: i32,
) -> Result<bool, AppError> {
    let mut any = false;
    for method in DEFAULT_ALLOWED_METHODS {
        any |= valid_method_for_user(&mut *conn, settings, user_id, method).await?;
    }
    Ok(any)
}

/// `SecondFactor::Actions::Login`'s class name, kept as the challenge's
/// action.
const LOGIN_ACTION: &str = "SecondFactor::Actions::Login";

/// `start_login_second_factor!(flow:, target_user:, callback_path:,
/// description:)` for a target who requires a second factor and is the
/// current user: a Login action's challenge (backup codes allowed, the
/// flow as its scope) carrying `payload` for the continuation; its nonce.
pub async fn initiate_login(
    conn: &mut PgConnection,
    session_id: &str,
    flow: &str,
    callback_path: &str,
    payload: Value,
    target_user_id: i32,
    description: Option<String>,
) -> Result<String, sqlx::Error> {
    let nonce = new_nonce();
    let mut allowed = DEFAULT_ALLOWED_METHODS.to_vec();
    allowed.push(crate::second_factor::BACKUP_CODES);
    let mut challenge = Map::new();
    challenge.insert("nonce".into(), json!(nonce));
    challenge.insert("action".into(), json!(LOGIN_ACTION));
    challenge.insert("scope".into(), json!(flow));
    challenge.insert("callback_method".into(), json!("POST"));
    challenge.insert("callback_path".into(), json!(callback_path));
    challenge.insert("callback_params".into(), payload);
    challenge.insert("allowed_methods".into(), json!(allowed));
    challenge.insert(
        "generated_at".into(),
        json!(crate::clock::now().timestamp()),
    );
    challenge.insert("target_user_id".into(), json!(target_user_id));
    if let Some(description) = description.filter(|d| !d.trim().is_empty()) {
        challenge.insert("description".into(), json!(description));
    }
    store(conn, session_id, &challenge).await?;
    Ok(nonce)
}

/// `complete_login_second_factor!(flow:)` once the nonce is in hand: the
/// completed Login challenge of this flow, taken out of the session, as
/// its target and payload.
pub async fn complete_login(
    conn: &mut PgConnection,
    session_id: &str,
    nonce: &str,
    flow: &str,
    current_user_id: Option<i32>,
) -> Result<Result<(i32, Map<String, Value>), BadChallenge>, AppError> {
    let challenge = match find(&mut *conn, session_id, nonce, current_user_id).await? {
        Ok(c) => c,
        Err(bad) => return Ok(Err(bad)),
    };
    if challenge.get("action").and_then(Value::as_str) != Some(LOGIN_ACTION)
        || challenge.get("scope").and_then(Value::as_str) != Some(flow)
    {
        return Ok(Err(BadChallenge::not_found()));
    }
    if challenge.get("successful") != Some(&Value::Bool(true)) {
        return Ok(Err(BadChallenge {
            key: "second_factor_auth.challenge_not_completed",
            status: StatusCode::UNAUTHORIZED,
        }));
    }
    delete(&mut *conn, session_id).await?;
    let target = challenge
        .get("target_user_id")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or(Unsupported("a second factor challenge without its user"))?;
    let payload = match challenge.get("callback_params") {
        Some(Value::Object(p)) => p.clone(),
        _ => Map::new(),
    };
    Ok(Ok((target, payload)))
}

/// `SecondFactorRequired`'s response: the nonce to an xhr request, else
/// a redirect to the 2FA page.
pub fn required_response(xhr: bool, base_path: &str, nonce: &str) -> Response {
    if xhr {
        (
            StatusCode::FORBIDDEN,
            Json(json!({ "second_factor_challenge_nonce": nonce })),
        )
            .into_response()
    } else {
        (
            StatusCode::FOUND,
            [(
                axum::http::header::LOCATION,
                format!("{base_path}/session/2fa?nonce={nonce}"),
            )],
        )
            .into_response()
    }
}

/// `SecureRandom.alphanumeric(32)`
pub fn new_nonce() -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    (0..32)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect()
}
