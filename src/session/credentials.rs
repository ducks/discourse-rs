//! What a password change revokes, and the lock it shares with the requests
//! that issue a credential (User#with_credential_lock and
//! CurrentUser#with_revalidated_credential).

use axum::http::HeaderMap;
use sqlx::PgConnection;

use super::current::{TOKEN_COOKIE, cookie, find_auth_token};
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

/// `lock_credential_identity`: the row lock on the account, or on an
/// anonymous shadow's master. None when the master was deleted.
pub async fn lock_identity(
    conn: &mut PgConnection,
    user_id: i32,
) -> Result<Option<i32>, sqlx::Error> {
    let master: Option<i32> =
        sqlx::query_scalar("SELECT master_user_id FROM anonymous_users WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(&mut *conn)
            .await?;
    let identity: Option<i32> = sqlx::query_scalar("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(master.unwrap_or(user_id))
        .fetch_optional(&mut *conn)
        .await?;
    if master.is_some() && identity.is_none() {
        sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
            .bind(user_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(identity)
}

/// `with_revalidated_credential`, up to its block: the lock taken for the
/// rest of the transaction, and whether what authenticated the request is
/// still good. False is `Discourse::InvalidAccess`.
pub async fn revalidated(
    tx: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    headers: &HeaderMap,
    user_id: i32,
) -> Result<bool, AppError> {
    if lock_identity(tx, user_id).await? != Some(user_id) {
        return Ok(false);
    }
    if let Some(key) = headers
        .get(super::user_api_key::HEADER_USER_API_KEY)
        .and_then(|v| v.to_str().ok())
    {
        return Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM user_api_keys WHERE key_hash = $1 AND user_id = $2 \
                AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now()))",
        )
        .bind(super::user_api_key::hash_key(key))
        .bind(user_id)
        .fetch_one(tx)
        .await?);
    }
    // An admin's API key isn't tied to the member's password.
    if headers.contains_key(super::api_key::HEADER_API_KEY) {
        return Ok(true);
    }
    let max_age = settings.get("maximum_session_age")?.to_i();
    let Some(token) =
        cookie(headers, TOKEN_COOKIE).and_then(|raw| find_auth_token(&state.keys, raw, max_age))
    else {
        return Ok(false);
    };
    // An impersonation session may still issue them for the member.
    Ok(sqlx::query_scalar::<_, i32>(
        "SELECT id FROM user_auth_tokens WHERE (auth_token = $1 OR prev_auth_token = $1) \
           AND (user_id = $2 OR (impersonated_user_id = $2 AND impersonation_expires_at > now())) \
         LIMIT 1 FOR UPDATE",
    )
    .bind(super::token::hash_token(
        &token,
        &state.keys.secret_key_base,
    ))
    .bind(user_id)
    .fetch_optional(tx)
    .await?
    .is_some())
}

/// `revoked_connected_apps`
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RevokedApps {
    pub user_api_keys: u64,
    pub mcp_authorizations: u64,
}

impl RevokedApps {
    /// The change_password history entry's details: the counts above zero.
    pub fn details(&self) -> Option<String> {
        let lines: Vec<String> = [
            ("user_api_keys", self.user_api_keys),
            ("mcp_authorizations", self.mcp_authorizations),
        ]
        .iter()
        .filter(|(_, count)| *count > 0)
        .map(|(kind, count)| format!("revoked_{kind}: {count}"))
        .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

/// `with_password_change_revocation`, once the password is saved: the
/// sessions and push subscriptions of the account and its anonymous
/// shadows, the shadows' own keys, the unused email tokens, and when asked
/// the connected apps.
pub async fn revoke_after_password_change(
    tx: &mut PgConnection,
    user_id: i32,
    connected_apps: bool,
) -> Result<RevokedApps, AppError> {
    // A shadow shares the lock, but only its own credentials go.
    let owner = lock_identity(tx, user_id).await? == Some(user_id);
    let shadows: Vec<i32> = if owner {
        sqlx::query_scalar("SELECT user_id FROM anonymous_users WHERE master_user_id = $1")
            .bind(user_id)
            .fetch_all(&mut *tx)
            .await?
    } else {
        vec![user_id]
    };
    let mut family = shadows.clone();
    if owner {
        family.push(user_id);
    }
    sqlx::query("DELETE FROM user_auth_tokens WHERE user_id = ANY($1)")
        .bind(&family)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE user_api_keys SET revoked_at = now() WHERE user_id = ANY($1) AND revoked_at IS NULL",
    )
    .bind(&shadows)
    .execute(&mut *tx)
    .await?;
    let mut revoked = RevokedApps::default();
    if connected_apps {
        if owner {
            revoked.user_api_keys = sqlx::query(
                "UPDATE user_api_keys SET revoked_at = now() WHERE user_id = $1 \
                   AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())",
            )
            .bind(user_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        let grants: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM mcp_oauth_authorizations WHERE user_id = ANY($1) AND revoked_at IS NULL \
             ORDER BY id FOR UPDATE",
        )
        .bind(&family)
        .fetch_all(&mut *tx)
        .await?;
        for id in grants {
            crate::mcp::revoke(tx, id, Some(user_id), "password_reset").await?;
            revoked.mcp_authorizations += 1;
        }
    }
    sqlx::query("DELETE FROM push_subscriptions WHERE user_id = ANY($1)")
        .bind(&family)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE email_tokens SET expired = TRUE WHERE user_id = $1 AND NOT expired")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    Ok(revoked)
}
