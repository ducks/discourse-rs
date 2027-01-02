//! `SecondFactor::AuthManager` (lib/second_factor/auth_manager.rb): an
//! action that needs the acting user's second factor stages a challenge
//! in the server session, the browser completes it at /session/2fa, and
//! the action is replayed with the challenge's nonce.
//!
//! A browser has one pending action. Only the login that started it can
//! verify it, and only the same action, scope and target can spend it,
//! once. Both steps compare the whole stored challenge, so an older request
//! can't undo a newer one.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::i18n::I18n;
use crate::session::current::Incoming;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported};

/// The server session key the challenge lives under.
const SESSION_KEY: &str = "second_factor_pending_action";
/// `MAX_CHALLENGE_AGE`
const MAX_CHALLENGE_AGE_SECONDS: i64 = 5 * 60;
/// `COMPLETION_GRACE_PERIOD`
const COMPLETION_GRACE_SECONDS: i64 = 60;

/// `SecondFactor::BadChallenge`: its translation key and status.
pub struct BadChallenge {
    pub key: &'static str,
    pub status: StatusCode,
}

impl BadChallenge {
    pub fn not_found() -> Self {
        Self {
            key: "second_factor_auth.challenge_not_found",
            status: StatusCode::NOT_FOUND,
        }
    }

    fn expired() -> Self {
        Self {
            key: "second_factor_auth.challenge_expired",
            status: StatusCode::UNAUTHORIZED,
        }
    }

    fn not_completed() -> Self {
        Self {
            key: "second_factor_auth.challenge_not_completed",
            status: StatusCode::UNAUTHORIZED,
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

/// `AuthManager.initiator(request, user)`: who is asking, and the browser
/// token they are logged in with (none for an API key).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Initiator {
    pub user_id: Option<i32>,
    pub token_id: Option<i32>,
}

impl Initiator {
    pub fn of(incoming: &Incoming) -> Self {
        Self {
            user_id: incoming.guardian.user_id(),
            token_id: incoming.session.as_ref().map(|s| s.token.id),
        }
    }

    fn json(self) -> Value {
        match self.user_id {
            Some(user_id) => json!({ "user_id": user_id, "token_id": self.token_id }),
            None => Value::Null,
        }
    }
}

impl axum::extract::FromRequestParts<AppState> for Initiator {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<Incoming>()
            .map(Initiator::of)
            .unwrap_or_default())
    }
}

/// The action's class name and its `challenge_scope`.
pub struct Action<'a> {
    pub name: &'a str,
    pub scope: Value,
}

/// `check_expiry!`
fn expired(challenge: &Map<String, Value>) -> bool {
    challenge
        .get("expires_at")
        .and_then(Value::as_i64)
        .is_none_or(|at| crate::clock::now().timestamp() >= at)
}

/// The user the challenge is for.
pub fn target(challenge: &Map<String, Value>) -> Result<i32, AppError> {
    Ok(challenge
        .get("target_user_id")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or(Unsupported("a second factor challenge without its user"))?)
}

pub fn successful(challenge: &Map<String, Value>) -> bool {
    challenge.get("successful") == Some(&Value::Bool(true))
}

/// `AuthManager.find_second_factor_challenge`
pub async fn find(
    conn: &mut PgConnection,
    session_id: &str,
    nonce: &str,
    initiator: Initiator,
) -> Result<Result<Map<String, Value>, BadChallenge>, AppError> {
    let Some(Value::Object(challenge)) =
        crate::session::server::get(conn, session_id, SESSION_KEY).await?
    else {
        return Ok(Err(BadChallenge::not_found()));
    };
    if challenge.get("nonce").and_then(Value::as_str) != Some(nonce)
        || challenge.get("initiator") != Some(&initiator.json())
    {
        return Ok(Err(BadChallenge::not_found()));
    }
    if let Some(user_id) = initiator.user_id
        && target(&challenge)? != user_id
    {
        return Ok(Err(BadChallenge::not_found()));
    }
    if expired(&challenge) {
        return Ok(Err(BadChallenge::expired()));
    }
    Ok(Ok(challenge))
}

/// `AuthManager.mark_challenge_successful!`: refused when the challenge has
/// expired or another has taken its place since it was read.
pub async fn mark_successful(
    conn: &mut PgConnection,
    session_id: &str,
    challenge: &Map<String, Value>,
    method: i64,
) -> Result<Result<(), BadChallenge>, AppError> {
    if expired(challenge) {
        return Ok(Err(BadChallenge::expired()));
    }
    let expires_at = challenge.get("expires_at").and_then(Value::as_i64);
    let mut verified = challenge.clone();
    verified.insert("successful".into(), json!(true));
    verified.insert(
        "expires_at".into(),
        json!(expires_at.unwrap_or(0) + COMPLETION_GRACE_SECONDS),
    );
    verified.insert("used_2fa_method".into(), json!(method));
    let marked = crate::session::server::compare_and_set(
        conn,
        session_id,
        SESSION_KEY,
        &Value::Object(challenge.clone()),
        Some(&Value::Object(verified)),
    )
    .await?;
    Ok(if marked {
        Ok(())
    } else {
        Err(BadChallenge::not_found())
    })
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

/// What `second_factor_auth_required!` hands `start!`.
pub struct Required<'a> {
    pub callback_method: &'a str,
    pub callback_path: &'a str,
    pub callback_params: Value,
    pub target_user_id: i32,
    pub description: Option<String>,
    pub redirect_url: Option<String>,
}

/// `start!`: the challenge staged, taking the place of any other; its nonce.
pub async fn start(
    conn: &mut PgConnection,
    session_id: &str,
    initiator: Initiator,
    action: Action<'_>,
    required: Required<'_>,
) -> Result<String, sqlx::Error> {
    stage(
        conn,
        session_id,
        initiator,
        action,
        required,
        &DEFAULT_ALLOWED_METHODS,
    )
    .await
}

async fn stage(
    conn: &mut PgConnection,
    session_id: &str,
    initiator: Initiator,
    action: Action<'_>,
    required: Required<'_>,
    allowed: &[i64],
) -> Result<String, sqlx::Error> {
    let nonce = new_nonce();
    let mut challenge = Map::new();
    challenge.insert("nonce".into(), json!(nonce));
    challenge.insert("action".into(), json!(action.name));
    challenge.insert("scope".into(), action.scope);
    challenge.insert("callback_params".into(), required.callback_params);
    challenge.insert("callback_method".into(), json!(required.callback_method));
    challenge.insert("callback_path".into(), json!(required.callback_path));
    challenge.insert("allowed_methods".into(), json!(allowed));
    challenge.insert(
        "expires_at".into(),
        json!(crate::clock::now().timestamp() + MAX_CHALLENGE_AGE_SECONDS),
    );
    challenge.insert("target_user_id".into(), json!(required.target_user_id));
    challenge.insert("initiator".into(), initiator.json());
    if let Some(description) = required.description {
        challenge.insert("description".into(), json!(description));
    }
    if let Some(url) = required.redirect_url.filter(|u| !u.trim().is_empty()) {
        challenge.insert("redirect_url".into(), json!(url));
    }
    crate::session::server::set(
        conn,
        session_id,
        SESSION_KEY,
        &Value::Object(challenge),
        MAX_CHALLENGE_AGE_SECONDS + COMPLETION_GRACE_SECONDS,
    )
    .await?;
    Ok(nonce)
}

/// `run!` with a nonce, through `complete!`: the verified challenge of this
/// action, scope and target, spent; its callback params. Only the request
/// that takes it out of the session gets them.
pub async fn complete(
    conn: &mut PgConnection,
    session_id: &str,
    nonce: &str,
    initiator: Initiator,
    action: Action<'_>,
    target_user_id: i32,
) -> Result<Result<Map<String, Value>, BadChallenge>, AppError> {
    let challenge = match find(&mut *conn, session_id, nonce, initiator).await? {
        Ok(c) => c,
        Err(bad) => return Ok(Err(bad)),
    };
    if target(&challenge)? != target_user_id {
        return Ok(Err(BadChallenge::not_found()));
    }
    spend(conn, session_id, challenge, action).await
}

async fn spend(
    conn: &mut PgConnection,
    session_id: &str,
    challenge: Map<String, Value>,
    action: Action<'_>,
) -> Result<Result<Map<String, Value>, BadChallenge>, AppError> {
    if challenge.get("action").and_then(Value::as_str) != Some(action.name)
        || challenge.get("scope") != Some(&action.scope)
    {
        return Ok(Err(BadChallenge::not_found()));
    }
    if !successful(&challenge) {
        return Ok(Err(BadChallenge::not_completed()));
    }
    let params = match challenge.get("callback_params") {
        Some(Value::Object(p)) => p.clone(),
        _ => Map::new(),
    };
    let taken = crate::session::server::compare_and_set(
        conn,
        session_id,
        SESSION_KEY,
        &Value::Object(challenge),
        None,
    )
    .await?;
    Ok(if taken {
        Ok(params)
    } else {
        Err(BadChallenge::not_found())
    })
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
#[allow(clippy::too_many_arguments)]
pub async fn initiate_login(
    conn: &mut PgConnection,
    session_id: &str,
    initiator: Initiator,
    flow: &str,
    callback_path: &str,
    payload: Value,
    target_user_id: i32,
    description: Option<String>,
) -> Result<String, sqlx::Error> {
    let mut allowed = DEFAULT_ALLOWED_METHODS.to_vec();
    allowed.push(crate::second_factor::BACKUP_CODES);
    stage(
        conn,
        session_id,
        initiator,
        Action {
            name: LOGIN_ACTION,
            scope: json!(flow),
        },
        Required {
            callback_method: "POST",
            callback_path,
            callback_params: payload,
            target_user_id,
            description: description.filter(|d| !d.trim().is_empty()),
            redirect_url: None,
        },
        &allowed,
    )
    .await
}

/// `complete_login_second_factor!(flow:)` once the nonce is in hand: the
/// completed Login challenge of this flow, taken out of the session, as
/// its target and payload.
pub async fn complete_login(
    conn: &mut PgConnection,
    session_id: &str,
    nonce: &str,
    flow: &str,
    initiator: Initiator,
) -> Result<Result<(i32, Map<String, Value>), BadChallenge>, AppError> {
    let challenge = match find(&mut *conn, session_id, nonce, initiator).await? {
        Ok(c) => c,
        Err(bad) => return Ok(Err(bad)),
    };
    let user_id = target(&challenge)?;
    let action = Action {
        name: LOGIN_ACTION,
        scope: json!(flow),
    };
    Ok(spend(conn, session_id, challenge, action)
        .await?
        .map(|payload| (user_id, payload)))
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
fn new_nonce() -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    (0..32)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect()
}
