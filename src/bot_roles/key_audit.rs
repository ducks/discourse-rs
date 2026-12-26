//! `BotRoleGrant::KeyAudit`: the API keys a bot created while it was
//! admin, logged when the role ends.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgConnection;

use super::{Grant, iso8601_6};
use crate::AppError;
use crate::i18n::I18n;

const LIMIT: i64 = 20;
const MARKER: &str = "bot-role-key-audit:";

/// `KeyAudit.read`: the audit in a revoke_admin log's new value.
pub fn read(action: i32, new_value: Option<&str>) -> Option<Value> {
    if action != crate::roles::REVOKE_ADMIN {
        return None;
    }
    serde_json::from_str::<Value>(new_value?.strip_prefix(MARKER)?)
        .ok()
        .filter(Value::is_object)
}

/// `KeyAudit.last_for`
pub async fn last_for(conn: &mut PgConnection, bot_id: i32) -> Result<Option<Value>, AppError> {
    let value: Option<String> = sqlx::query_scalar(
        "SELECT new_value FROM user_histories WHERE action = $1 AND target_user_id = $2 \
           AND new_value LIKE $3 ORDER BY id DESC LIMIT 1",
    )
    .bind(crate::roles::REVOKE_ADMIN)
    .bind(bot_id)
    .bind(format!("{MARKER}%"))
    .fetch_optional(conn)
    .await?;
    Ok(read(crate::roles::REVOKE_ADMIN, value.as_deref()))
}

const KEYS: &str = "FROM api_keys WHERE created_by_id = $1 AND created_at BETWEEN $2 AND $3";

/// `KeyAudit#summary`
pub async fn summary(
    conn: &mut PgConnection,
    grant: &Grant,
    through: DateTime<Utc>,
) -> Result<Value, AppError> {
    let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) {KEYS}"))
        .bind(grant.user_id)
        .bind(grant.created_at)
        .bind(through.naive_utc())
        .fetch_one(conn)
        .await?;
    Ok(json!({
        "count": count,
        "created_by_id": grant.user_id,
        "created_from": iso8601_6(grant.created_at.and_utc()),
        "created_through": iso8601_6(through),
    }))
}

/// `KeyAudit#context` and `#log_value`
pub async fn on_close(
    conn: &mut PgConnection,
    i18n: &I18n,
    grant: &Grant,
    through: DateTime<Utc>,
) -> Result<(String, String), AppError> {
    let summary = summary(&mut *conn, grant, through).await?;
    let count = summary["count"].as_i64().unwrap_or(0);
    let value = format!("{MARKER}{summary}");
    let t = |key: &str| i18n.t(key).unwrap_or(key).to_string();
    if count == 0 {
        return Ok((t("bot_roles.audit.no_keys"), value));
    }
    type Key = (
        i32,
        Option<String>,
        Option<chrono::NaiveDateTime>,
        Option<chrono::NaiveDateTime>,
    );
    let keys: Vec<Key> = sqlx::query_as(&format!(
        "SELECT id, description, revoked_at, expires_at {KEYS} ORDER BY id LIMIT {LIMIT}"
    ))
    .bind(grant.user_id)
    .bind(grant.created_at)
    .bind(through.naive_utc())
    .fetch_all(conn)
    .await?;
    let mut lines = vec![
        i18n.t_count(
            "bot_roles.audit.keys",
            count,
            &[("count", &count.to_string())],
        )
        .unwrap_or_default(),
    ];
    for (id, description, revoked_at, expires_at) in keys {
        let status = if revoked_at.is_some() {
            "revoked"
        } else if expires_at.is_some_and(|t| t <= through.naive_utc()) {
            "expired"
        } else {
            "active"
        };
        lines.push(
            i18n.t_with(
                "bot_roles.audit.key",
                &[
                    ("id", &id.to_string()),
                    ("description", &truncate(&description.unwrap_or_default())),
                    ("status", &t(&format!("bot_roles.audit.{status}"))),
                ],
            )
            .unwrap_or_default(),
        );
    }
    Ok((lines.join("\n"), value))
}

/// `truncate(150)`
fn truncate(s: &str) -> String {
    if s.chars().count() <= 150 {
        return s.to_string();
    }
    s.chars().take(147).chain("...".chars()).collect()
}
