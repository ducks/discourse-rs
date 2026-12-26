//! `BotAdminConfirmation` (lib/bot_admin_confirmation.rb): making a bot
//! an admin waits for the asking admin's second factor, or for a link
//! emailed to them. The latest request replaces the ones before it. Its
//! token and payload are Redis keys in Rails; here rows of
//! `discourse_rs.cached_values`.

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

use super::{Attributes, Bot, Intent, Manager, Refusal, Role, deadline, grants_of, iso8601_6};
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported};

pub const EMAIL_JOB: &str = "bot_admin_confirmation_email";
/// `MAX_AGE`
const EMAIL_TTL_SECONDS: i64 = 3 * 3600;
/// `MAX_CHALLENGE_AGE + COMPLETION_GRACE_PERIOD`
const TWO_FACTOR_TTL_SECONDS: i64 = 6 * 60;
const GENERATION_NAMESPACE: &str = "bot_admin_confirmation_generations";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Email,
    TwoFactor,
}

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Method::Email => "email",
            Method::TwoFactor => "two_factor",
        }
    }
}

/// A request to make a bot admin, waiting to be confirmed.
#[derive(Debug, Clone)]
pub struct Confirmation {
    pub token: String,
    method: Method,
    pub intent: Intent,
    pub actor_id: i32,
    expires_at: DateTime<Utc>,
    generation: Option<String>,
}

fn token_key(token: &str) -> String {
    format!("bot-admin-confirmation-token:{token}")
}

fn latest_key(bot_id: i32) -> String {
    format!("bot-admin-confirmation:{bot_id}")
}

async fn setex(
    conn: &mut PgConnection,
    key: &str,
    ttl: i64,
    value: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO discourse_rs.cached_values (key, value, expires_at) \
         VALUES ($1, $2, clock_timestamp() + make_interval(secs => $3)) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at",
    )
    .bind(key)
    .bind(value)
    .bind(ttl as f64)
    .execute(conn)
    .await?;
    Ok(())
}

async fn get(conn: &mut PgConnection, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT value FROM discourse_rs.cached_values \
         WHERE key = $1 AND expires_at > clock_timestamp()",
    )
    .bind(key)
    .fetch_optional(conn)
    .await
}

/// The actor's primary address with its row's version, locked or not:
/// the emailed link stops working once either changes.
async fn primary_email(
    conn: &mut PgConnection,
    user_id: i32,
    lock: bool,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let row: Option<(i32, String, String)> = sqlx::query_as(&format!(
        "SELECT id, updated_at::text, email FROM user_emails WHERE user_id = $1 AND \"primary\" LIMIT 1 {}",
        if lock { "FOR UPDATE" } else { "" }
    ))
    .bind(user_id)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(id, version, email)| {
        let credential = format!(
            "{:x}",
            Sha256::digest(format!("user_emails/{id}-{version}:{email}").as_bytes())
        );
        (email, credential)
    }))
}

async fn generation(conn: &mut PgConnection, bot_id: i32) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM plugin_store_rows WHERE plugin_name = $1 AND key = $2")
        .bind(GENERATION_NAMESPACE)
        .bind(bot_id.to_string())
        .fetch_optional(conn)
        .await
        .map(Option::flatten)
}

/// `publish!`: the intent and its token, replacing the bot's earlier
/// requests, with the email when that confirms it. In a transaction.
pub async fn publish(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    bot: &Bot,
    actor: (i32, bool),
    attributes: &Attributes,
    method: Method,
) -> Result<Result<(Intent, String), Refusal>, AppError> {
    let intent = match Intent::prepare(
        &mut *conn,
        state,
        settings,
        bot.id,
        Role::Admin,
        actor,
        attributes,
    )
    .await?
    {
        Ok(intent) => intent,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let token = crate::accounts::random_hex();
    let ttl = match method {
        Method::Email => EMAIL_TTL_SECONDS,
        Method::TwoFactor => TWO_FACTOR_TTL_SECONDS,
    };
    let mut expires_at = crate::clock::now() + chrono::Duration::seconds(ttl);
    let mut payload = Map::new();
    payload.insert("intent".into(), Value::Object(intent.to_json()));
    payload.insert("method".into(), json!(method.name()));
    payload.insert("actor_id".into(), json!(actor.0));
    payload.insert(
        "generation".into(),
        json!(generation(&mut *conn, bot.id).await?),
    );
    let mut to_address = None;
    if method == Method::Email {
        if let Some(end) = intent.expires_at.as_deref().and_then(super::parse_deadline) {
            expires_at = expires_at.min(end);
        }
        let Some((email, credential)) = primary_email(&mut *conn, actor.0, true).await? else {
            return Ok(Err(Refusal::NotFound));
        };
        payload.insert("email_credential".into(), json!(credential));
        to_address = Some(email);
    }
    payload.insert("expires_at".into(), json!(iso8601_6(expires_at)));
    let payload = Value::Object(payload).to_string();
    setex(&mut *conn, &token_key(&token), ttl, &payload).await?;
    setex(&mut *conn, &latest_key(bot.id), ttl, &token).await?;
    if let Some(to_address) = to_address {
        crate::jobs::enqueue(
            &mut *conn,
            EMAIL_JOB,
            json!({
                "to_address": to_address,
                "username": bot.username,
                "token": token,
                "timeframe": intent.timeframe,
                "expires_at": intent.expires_at,
            }),
        )
        .await?;
    }
    Ok(Ok((intent, token)))
}

/// `read_payload`
async fn read_payload(
    conn: &mut PgConnection,
    token: &str,
    lock_email: bool,
) -> Result<Option<Confirmation>, AppError> {
    let Some(payload) = get(&mut *conn, &token_key(token)).await? else {
        return Ok(None);
    };
    let bad = || Unsupported("an unreadable bot admin confirmation");
    let data: Value = serde_json::from_str(&payload).map_err(|_| bad())?;
    let expires_at = data["expires_at"]
        .as_str()
        .and_then(super::parse_deadline)
        .ok_or_else(bad)?;
    if expires_at <= crate::clock::now() {
        return Ok(None);
    }
    let actor_id = data["actor_id"]
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(bad)?;
    let method = if data["method"] == "email" {
        let current = primary_email(&mut *conn, actor_id, lock_email).await?;
        if current.map(|(_, c)| c).as_deref() != data["email_credential"].as_str() {
            return Ok(None);
        }
        Method::Email
    } else {
        Method::TwoFactor
    };
    Ok(Some(Confirmation {
        token: token.to_string(),
        method,
        intent: Intent::from_json(data["intent"].as_object().ok_or_else(bad)?)?,
        actor_id,
        expires_at,
        generation: data["generation"].as_str().map(str::to_string),
    }))
}

/// `latest_payload`: the bot's newest request, unless invalidated since.
async fn latest(
    conn: &mut PgConnection,
    bot_id: i32,
    lock_email: bool,
) -> Result<Option<Confirmation>, AppError> {
    let Some(token) = get(&mut *conn, &latest_key(bot_id)).await? else {
        return Ok(None);
    };
    let Some(c) = read_payload(&mut *conn, &token, lock_email).await? else {
        return Ok(None);
    };
    let current = c.intent.bot_id == bot_id && c.generation == generation(conn, bot_id).await?;
    Ok(current.then_some(c))
}

/// `ensure_latest!`
pub(super) async fn is_latest(
    conn: &mut PgConnection,
    bot_id: i32,
    token: &str,
    method: Method,
) -> Result<bool, AppError> {
    Ok(latest(conn, bot_id, true)
        .await?
        .is_some_and(|c| c.token == token && c.method == method))
}

/// `find!`: the emailed request of this token with its bot, None once it
/// expired or was replaced.
pub async fn find(
    conn: &mut PgConnection,
    token: &str,
) -> Result<Option<(Confirmation, Bot)>, AppError> {
    let Some(c) = read_payload(&mut *conn, token, false).await? else {
        return Ok(None);
    };
    if c.method != Method::Email {
        return Ok(None);
    }
    let Some(bot) = Bot::find(&mut *conn, c.intent.bot_id).await? else {
        return Ok(None);
    };
    let newest = latest(&mut *conn, bot.id, false).await?;
    Ok(newest
        .is_some_and(|l| l.token == c.token)
        .then_some((c, bot)))
}

/// `invalidate!(bot_id, destination:)`: only while the bot's newest
/// request returns to this plugin page.
pub async fn invalidate_at(
    conn: &mut PgConnection,
    bot_id: i32,
    name: &str,
    resource_id: i64,
) -> Result<(), AppError> {
    let newest = latest(&mut *conn, bot_id, false).await?;
    if newest.is_some_and(|c| c.at_destination(name, resource_id)) {
        invalidate(conn, bot_id).await?;
    }
    Ok(())
}

/// `invalidate!`: under the bot's lock, the requests made so far no
/// longer count.
pub async fn invalidate(conn: &mut PgConnection, bot_id: i32) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO plugin_store_rows (plugin_name, key, type_name, value) VALUES ($1, $2, 'String', $3) \
         ON CONFLICT (plugin_name, key) DO UPDATE SET type_name = EXCLUDED.type_name, value = EXCLUDED.value",
    )
    .bind(GENERATION_NAMESPACE)
    .bind(bot_id.to_string())
    .bind(crate::accounts::random_hex())
    .execute(conn)
    .await?;
    Ok(())
}

/// `pending`: the bot's newest request while it can still be confirmed.
pub async fn pending(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    bot: &Bot,
) -> Result<Option<Confirmation>, AppError> {
    let Some(c) = latest(&mut *conn, bot.id, false).await? else {
        return Ok(None);
    };
    if c.ensure_current(conn, settings, bot).await?.is_err() || c.role_deadline().is_err() {
        return Ok(None);
    }
    Ok(Some(c))
}

/// `pending_for`: what the bot's page says of an emailed request.
pub async fn pending_for(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    bot: &Bot,
) -> Result<Option<Value>, AppError> {
    match pending(&mut *conn, settings, bot).await? {
        Some(c) => c.email_summary(conn).await,
        None => Ok(None),
    }
}

impl Confirmation {
    /// `email_summary`
    pub async fn email_summary(&self, conn: &mut PgConnection) -> Result<Option<Value>, AppError> {
        if self.method != Method::Email {
            return Ok(None);
        }
        let requested_by: Option<String> =
            sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
                .bind(self.actor_id)
                .fetch_optional(conn)
                .await?;
        Ok(requested_by.map(|username| {
            json!({
                "requested_by": username,
                "timeframe": self.intent.timeframe,
                "expires_at": crate::topic_list::time_json(self.expires_at.naive_utc()),
                "role_expires_at": self.intent.expires_at,
            })
        }))
    }

    /// `two_factor?`
    pub fn two_factor(&self) -> bool {
        self.method == Method::TwoFactor
    }

    /// `at_destination?`
    pub fn at_destination(&self, name: &str, resource_id: i64) -> bool {
        self.intent.return_to.as_deref() == Some(name) && self.intent.return_id == Some(resource_id)
    }

    /// `role_deadline`
    pub fn role_deadline(&self) -> Result<Option<DateTime<Utc>>, Refusal> {
        deadline(
            Some(&self.intent.timeframe),
            self.intent.expires_at.as_deref(),
            crate::clock::now(),
        )
    }

    /// `ensure_intent_current!`
    pub async fn ensure_current(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
        bot: &Bot,
    ) -> Result<Result<(), Refusal>, AppError> {
        let manager = Manager::load(&mut *conn, settings, self.actor_id, true, false).await?;
        let Some(manager) = manager.filter(Manager::can_manage) else {
            return Ok(Err(Refusal::InvalidAccess));
        };
        let grants = grants_of(conn, bot.id).await?;
        let current = match self.intent.expected_grant_id {
            Some(id) => {
                grants.iter().any(|g| g.role() == Role::Admin && g.id == id)
                    && manager.can_change(bot, Role::Admin, &grants)
            }
            None => manager.can_grant(bot, Role::Admin, &grants),
        };
        Ok(if current {
            Ok(())
        } else {
            Err(Refusal::Expired)
        })
    }
}
