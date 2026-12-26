//! Admin API keys: the `Api-Key` header half of
//! Auth::DefaultCurrentUserProvider (`lookup_api_user`) and
//! ApiKey#request_allowed?.
//!
//! The key's own user, or for an all-users key the one `Api-Username` or
//! `Api-User-Id` names, from an address its allowlist admits (its own
//! entries, and the site default when it includes it: crate::api_key_ips)
//! and before it expires. Granular scopes are matched as ApiKeyScope does
//! (crate::api_key_scopes, against Rails' route table). User API keys
//! are crate::session::user_api_key; keys in query parameters and
//! external ids are not ported. The admin API rate limit is the session
//! layer's.

use axum::http::{HeaderMap, Method};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

use super::current::{SESSION_USER_COLUMNS, SessionUser};
use crate::AppError;

pub const HEADER_API_KEY: &str = "api-key";

/// What the key resolved to.
pub enum Resolved {
    /// The user the request acts as.
    User(SessionUser),
    /// `invalid_api_credentials`: an unknown or revoked key, an address or
    /// scope it does not allow, or no user.
    Invalid,
    /// The user is suspended or inactive (`Discourse::InvalidAccess`).
    Refused,
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
}

/// `ApiKey#request_allowed?` past the address check: GET session#scopes
/// and about#index always; else no scopes, or one that permits the
/// request.
async fn scopes_permit(
    conn: &mut PgConnection,
    scopes: &[(String, String, Option<String>)],
    request: &crate::api_key_scopes::Request<'_>,
    settings: &crate::site_settings::SiteSettings,
) -> Result<bool, AppError> {
    // No scopes allow everything (the route table needn't be read).
    if scopes.is_empty() {
        return Ok(true);
    }
    let fullpath = match request.query {
        Some(q) if !q.is_empty() => format!("{}?{q}", request.path),
        _ => request.path.to_string(),
    };
    let on = crate::api_key_scopes::Constraints {
        blog_enabled: settings.get("blog_enabled")?.truthy(),
        // Unknown with permalink_normalizations, which are not ported.
        permalink: if settings.get("permalink_normalizations")?.is_blank() {
            let found = crate::permalinks::find_by_url(conn, settings, &fullpath).await?;
            Some(found.is_some())
        } else {
            None
        },
    };
    if *request.method == Method::GET
        && crate::api_key_scopes::recognize(request.method, request.path, on)
            .ok()
            .flatten()
            .is_some_and(|(action, _)| action == "session#scopes" || action == "about#index")
    {
        return Ok(true);
    }
    for (resource, action, allowed) in scopes {
        // `permits?` is false without a mapping (a disabled plugin's).
        let Some(mapping) = crate::api_key_scopes::enabled_mapping(resource, action, settings)?
        else {
            continue;
        };
        let allowed: Option<serde_json::Map<String, serde_json::Value>> = allowed
            .as_deref()
            .and_then(|a| serde_json::from_str(a).ok());
        if crate::api_key_scopes::matches(mapping, allowed.as_ref(), request, on)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// UsersController#full_access_api_key?: the request's `Api-Key` is an
/// active key without granular scopes.
pub async fn full_access(conn: &mut PgConnection, headers: &HeaderMap) -> Result<bool, AppError> {
    let Some(key) = header(headers, HEADER_API_KEY) else {
        return Ok(false);
    };
    let hash = format!("{:x}", Sha256::digest(key.as_bytes()));
    let unscoped: Option<bool> = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM api_key_scopes s WHERE s.api_key_id = k.id) \
         FROM api_keys k WHERE k.revoked_at IS NULL \
           AND (k.expires_at IS NULL OR k.expires_at > now()) AND k.key_hash = $1 ORDER BY k.id LIMIT 1",
    )
    .bind(&hash)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(unscoped == Some(true))
}

/// `ApiKey.warn_invalid_default`: at most once every five minutes
/// (`INVALID_DEFAULT_WARNING_INTERVAL`) per process.
fn warn_invalid_default() {
    use std::sync::atomic::{AtomicI64, Ordering};
    static WARNED_AT: AtomicI64 = AtomicI64::new(i64::MIN);
    let now = crate::clock::now().timestamp();
    let last = WARNED_AT.load(Ordering::Relaxed);
    if last != i64::MIN && last > now - 300 {
        return;
    }
    if WARNED_AT
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        tracing::warn!(
            "ApiKey: api_key_default_allowed_ips contains no valid entries, so it contributes \
             no addresses to keys that include it"
        );
    }
}

/// `lookup_api_user`, then the suspended and inactive check.
pub async fn resolve(
    state: &crate::AppState,
    conn: &mut PgConnection,
    headers: &HeaderMap,
    ip: &str,
    request: &crate::api_key_scopes::Request<'_>,
) -> Result<Resolved, AppError> {
    let Some(key) = header(headers, HEADER_API_KEY) else {
        return Ok(Resolved::Invalid);
    };
    let hash = format!("{:x}", Sha256::digest(key.as_bytes()));
    // ApiKey.active: neither revoked nor expired (157bde306cf).
    // id, user_id, allowed_ips, allowed_ips_include_default
    type Found = (i32, Option<i32>, Option<Vec<String>>, bool);
    let found: Option<Found> = sqlx::query_as(
        "SELECT id, user_id, allowed_ips::text[], allowed_ips_include_default \
         FROM api_keys WHERE revoked_at IS NULL \
           AND (expires_at IS NULL OR expires_at > now()) AND key_hash = $1 ORDER BY id LIMIT 1",
    )
    .bind(&hash)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((key_id, key_user_id, allowed_ips, include_default)) = found else {
        return Ok(Resolved::Invalid);
    };
    let settings = crate::site_settings::SiteSettings::load(
        &mut *conn,
        &state.site_setting_defs,
        &state.config.globals,
    )
    .await?;
    // ip_allowed? (b5847f48434): the key's own entries, plus the site
    // default when it includes it, before the scopes.
    let default = crate::api_key_ips::DefaultAllowed::load(&settings)?;
    if default.invalid && include_default {
        warn_invalid_default();
    }
    let ips = crate::api_key_ips::from_column(allowed_ips.as_deref());
    if !crate::api_key_ips::ip_allowed(&ips, include_default, &default, ip) {
        return Ok(Resolved::Invalid);
    }
    let scopes: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT resource, action, allowed_parameters::text FROM api_key_scopes \
         WHERE api_key_id = $1 ORDER BY id",
    )
    .bind(key_id)
    .fetch_all(&mut *conn)
    .await?;
    if !scopes_permit(&mut *conn, &scopes, request, &settings).await? {
        return Ok(Resolved::Invalid);
    }
    let username = header(headers, "api-username");
    let select = format!("SELECT {SESSION_USER_COLUMNS} FROM users");
    let user: Option<SessionUser> = match key_user_id {
        Some(id) => {
            let user: Option<SessionUser> = sqlx::query_as(&format!("{select} WHERE id = $1"))
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
            user.filter(|u| username.is_none_or(|n| u.username.to_lowercase() == n.to_lowercase()))
        }
        None => match (username, header(headers, "api-user-id")) {
            (Some(name), _) => {
                sqlx::query_as(&format!("{select} WHERE username_lower = $1"))
                    .bind(name.to_lowercase())
                    .fetch_optional(&mut *conn)
                    .await?
            }
            (None, Some(id)) => {
                sqlx::query_as(&format!("{select} WHERE id = $1"))
                    .bind(crate::ruby::to_i(id) as i32)
                    .fetch_optional(&mut *conn)
                    .await?
            }
            (None, None) => match header(headers, "api-user-external-id") {
                // SingleSignOnRecord.find_by(external_id:).user
                Some(external_id) => {
                    sqlx::query_as(&format!(
                        "{select} WHERE id = (SELECT user_id FROM single_sign_on_records \
                         WHERE external_id = $1 LIMIT 1)"
                    ))
                    .bind(external_id)
                    .fetch_optional(&mut *conn)
                    .await?
                }
                None => None,
            },
        },
    };
    let Some(user) = user else {
        return Ok(Resolved::Invalid);
    };
    // update_last_used!: at most once a minute.
    sqlx::query(
        "UPDATE api_keys SET last_used_at = clock_timestamp() \
         WHERE id = $1 AND (last_used_at IS NULL OR last_used_at <= clock_timestamp() - interval '1 minute')",
    )
    .bind(key_id)
    .execute(&mut *conn)
    .await?;
    if user.suspended() || !user.active {
        return Ok(Resolved::Refused);
    }
    Ok(Resolved::User(user))
}
