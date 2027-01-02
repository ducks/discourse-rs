//! `ServerSession` (lib/server_session.rb): short-lived per-browser values
//! (honeypots, password reset codes) under the `_forum_session` cookie's
//! server_session_id. Rails keeps them in Redis; here they are rows of
//! `discourse_rs.server_sessions` that read as absent once expired.

use serde_json::Value;
use sqlx::PgConnection;

/// `ServerSession.expiry`
pub const EXPIRY_SECONDS: i64 = 3600;

pub async fn get(
    conn: &mut PgConnection,
    session_id: &str,
    key: &str,
) -> Result<Option<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT value FROM discourse_rs.server_sessions WHERE key = $1 AND expires_at > clock_timestamp()",
    )
    .bind(format!("{session_id}{key}"))
    .fetch_optional(conn)
    .await
}

pub async fn set(
    conn: &mut PgConnection,
    session_id: &str,
    key: &str,
    value: &Value,
    expires_seconds: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO discourse_rs.server_sessions (key, value, expires_at) \
         VALUES ($1, $2, clock_timestamp() + make_interval(secs => $3)) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at",
    )
    .bind(format!("{session_id}{key}"))
    .bind(value)
    .bind(expires_seconds as f64)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn delete(
    conn: &mut PgConnection,
    session_id: &str,
    key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM discourse_rs.server_sessions WHERE key = $1")
        .bind(format!("{session_id}{key}"))
        .execute(conn)
        .await?;
    Ok(())
}

/// `compare_and_set`: the value read replaced, or with None removed, if it
/// is still the stored one; its expiry stays. Whether it was.
pub async fn compare_and_set(
    conn: &mut PgConnection,
    session_id: &str,
    key: &str,
    expected: &Value,
    replacement: Option<&Value>,
) -> Result<bool, sqlx::Error> {
    let key = format!("{session_id}{key}");
    let done = match replacement {
        Some(value) => {
            sqlx::query(
                "UPDATE discourse_rs.server_sessions SET value = $3 \
                 WHERE key = $1 AND value = $2 AND expires_at > clock_timestamp()",
            )
            .bind(key)
            .bind(expected)
            .bind(value)
            .execute(conn)
            .await?
        }
        None => {
            sqlx::query(
                "DELETE FROM discourse_rs.server_sessions \
                 WHERE key = $1 AND value = $2 AND expires_at > clock_timestamp()",
            )
            .bind(key)
            .bind(expected)
            .execute(conn)
            .await?
        }
    };
    Ok(done.rows_affected() == 1)
}
