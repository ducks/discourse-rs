//! Roleable's moderation grant, as the first admin's first login makes it
//! (`DefaultCurrentUserProvider#bootstrap_first_admin`), and
//! `Group.refresh_automatic_group!` for the staff groups.
//!
//! Refused: a pending ReviewableUser for the user (auto_approve_user would
//! perform it), category or tag notification defaults on the moderators or
//! staff group, and staff groups Rails would create, rename or relevel.

use serde_json::json;
use sqlx::{Acquire, PgConnection};

use crate::config::GlobalSettings;
use crate::i18n::I18n;
use crate::{AppError, Unsupported};

/// `UserHistory.actions[:grant_moderation]`
pub const GRANT_MODERATION: i32 = 34;
/// `Group::AUTO_GROUPS`: the staff groups, with who belongs in each.
const STAFF_GROUPS: [(i32, &str, Option<&str>); 3] = [
    (1, "admins", Some("admin")),
    (2, "moderators", Some("moderator")),
    (3, "staff", Some("(admin OR moderator)")),
];
/// `Group::AUTO_GROUPS` in key order, with who belongs (None: everyone,
/// anonymous_users and logged_in_users keep no members).
const AUTOMATIC_GROUPS: [(i32, &str, Option<&str>); 11] = [
    (0, "everyone", None),
    (1, "admins", Some("admin")),
    (2, "moderators", Some("moderator")),
    (3, "staff", Some("(admin OR moderator)")),
    (4, "anonymous_users", None),
    (5, "logged_in_users", None),
    (10, "trust_level_0", Some("trust_level >= 0")),
    (11, "trust_level_1", Some("trust_level >= 1")),
    (12, "trust_level_2", Some("trust_level >= 2")),
    (13, "trust_level_3", Some("trust_level >= 3")),
    (14, "trust_level_4", Some("trust_level >= 4")),
];
/// `Group::AUTO_GROUPS[name]`
pub fn automatic_group_id(name: &str) -> Option<i32> {
    AUTOMATIC_GROUPS.iter().find(|g| g.1 == name).map(|g| g.0)
}

/// `Group::AUTO_GROUP_IDS`: every automatic group.
const AUTO_GROUP_IDS: &str = "0,1,2,3,4,5,10,11,12,13,14";

/// `Rails.configuration.developer_emails`: DISCOURSE_DEVELOPER_EMAILS,
/// downcased and stripped.
pub fn developer_emails(globals: &GlobalSettings) -> Vec<String> {
    globals
        .get("developer_emails")
        .map(|list| {
            list.split(',')
                .map(|e| e.to_lowercase().trim().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// UserPasswordValidator's `is_developer?(email)`: the email is one of
/// DISCOURSE_DEVELOPER_EMAILS.
pub fn is_developer(globals: &GlobalSettings, email: &str) -> bool {
    let email = email.trim().to_lowercase();
    developer_emails(globals).contains(&email)
}

/// `make_developer_admin(user)`, from log_on_user: an active user whose
/// email is a developer's becomes an admin (how the account registered on
/// the finish installation page gets its role once activated), unless the
/// admin IP allowlist leaves the address out. True when it granted.
async fn make_developer_admin(
    conn: &mut PgConnection,
    i18n: &I18n,
    globals: &GlobalSettings,
    settings: &crate::site_settings::SiteSettings,
    user_id: i32,
    ip: &str,
) -> Result<bool, AppError> {
    let developers = developer_emails(globals);
    if developers.is_empty() {
        return Ok(false);
    }
    let row: Option<(bool, bool, Option<String>)> = sqlx::query_as(
        "SELECT active, admin, (SELECT email FROM user_emails WHERE user_id = u.id AND \"primary\") \
         FROM users u WHERE id = $1",
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((true, false, Some(email))) = row else {
        return Ok(false);
    };
    if !developers.contains(&email)
        || crate::accounts::block_admin_login(&mut *conn, settings, globals, user_id, ip).await?
    {
        return Ok(false);
    }
    // user.admin = true; user.save, then
    // Group.refresh_automatic_groups!(:staff, :admins).
    sqlx::query("UPDATE users SET admin = TRUE, updated_at = clock_timestamp() WHERE id = $1")
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    crate::setup::clear_global_notice_if_needed(conn, user_id).await?;
    refresh_staff_groups(conn, i18n).await?;
    Ok(true)
}

/// What log_on_user's role upkeep granted.
#[derive(Debug, Default, Clone, Copy)]
pub struct LogOnGrants {
    pub admin: bool,
    pub moderator: bool,
}

/// log_on_user's `make_developer_admin(user)` then
/// `bootstrap_first_admin(user)`: the site's only admin, logging in for
/// the first time, is made a moderator too, logged as the system user's
/// grant.
pub async fn bootstrap_first_admin(
    conn: &mut PgConnection,
    i18n: &I18n,
    globals: &GlobalSettings,
    defs: &crate::site_settings::Definitions,
    settings: &crate::site_settings::SiteSettings,
    user_id: i32,
    ip: &str,
) -> Result<LogOnGrants, AppError> {
    let mut grants = LogOnGrants {
        admin: make_developer_admin(conn, i18n, globals, settings, user_id, ip).await?,
        moderator: false,
    };
    let (admin, moderator, never_seen): (bool, bool, bool) =
        sqlx::query_as("SELECT admin, moderator, last_seen_at IS NULL FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&mut *conn)
            .await?;
    if !admin || moderator || !never_seen {
        return Ok(grants);
    }
    // is_singular_admin?: no other human admin.
    let singular: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM users WHERE admin AND id > 0 AND id <> $1)",
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    if !singular {
        return Ok(grants);
    }
    grant_moderation(conn, i18n, user_id).await?;
    sqlx::query(
        "INSERT INTO user_histories (action, acting_user_id, target_user_id, admin_only, created_at, updated_at) \
         VALUES ($1, -1, $2, TRUE, clock_timestamp(), clock_timestamp())",
    )
    .bind(GRANT_MODERATION)
    .bind(user_id)
    .execute(&mut *conn)
    .await?;
    // DiscoursePluginRegistry.first_admin_bootstrap, for the enabled plugins.
    let settings = crate::site_settings::SiteSettings::load(conn, defs, globals).await?;
    crate::plugins::first_admin_bootstrapped(conn, defs, &settings, user_id).await?;
    grants.moderator = true;
    Ok(grants)
}

/// `grant_moderation!` for a user who is not a moderator yet.
pub async fn grant_moderation(
    conn: &mut PgConnection,
    i18n: &I18n,
    user_id: i32,
) -> Result<(), AppError> {
    grant(conn, i18n, user_id, Permission::Moderator).await
}

/// `grant_moderation!` / `grant_admin!` for a user without the role:
/// set_permission, auto_approve_user, the staff welcome message and the
/// group notification defaults.
pub async fn grant(
    conn: &mut PgConnection,
    i18n: &I18n,
    user_id: i32,
    permission: Permission,
) -> Result<(), AppError> {
    let (column, role, groups) = match permission {
        Permission::Admin => ("admin", "admin", "1, 3"),
        Permission::Moderator => ("moderator", "moderator", "2, 3"),
    };
    // set_permission: save_and_refresh_staff_groups!, in a transaction.
    let mut tx = conn.begin().await?;
    sqlx::query(&format!(
        "UPDATE users SET {column} = TRUE, updated_at = clock_timestamp() WHERE id = $1"
    ))
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    // save!'s after_save clear_global_notice_if_needed
    crate::setup::clear_global_notice_if_needed(&mut tx, user_id).await?;
    refresh_staff_groups(&mut tx, i18n).await?;
    tx.commit().await?;

    // auto_approve_user
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM reviewables WHERE type = 'ReviewableUser' \
         AND target_type = 'User' AND target_id = $1 AND status = 0)",
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    if pending {
        return Err(Unsupported("approving a pending user on granting a staff role").into());
    }
    // ReviewableUser.set_approved_fields!, by the system user, then save!.
    sqlx::query(
        "UPDATE users SET approved = TRUE, approved_by_id = COALESCE(approved_by_id, -1), \
                          approved_at = COALESCE(approved_at, clock_timestamp()), \
                          updated_at = clock_timestamp() \
         WHERE id = $1 AND (NOT approved OR approved_by_id IS NULL OR approved_at IS NULL)",
    )
    .bind(user_id)
    .execute(&mut *conn)
    .await?;

    // `if human?`: a bot gets neither the welcome nor the defaults.
    if user_id <= 0 {
        return Ok(());
    }

    // enqueue_staff_welcome_message(role): none for the singular admin
    // (no other human admin).
    let singular: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM users WHERE admin AND id > 0 AND id <> $1)",
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    if !singular {
        crate::jobs::enqueue(
            &mut *conn,
            "send_system_message",
            json!({
                "user_id": user_id,
                "message_type": "welcome_staff",
                "message_options": { "role": role },
            }),
        )
        .await?;
    }

    // set_default_notification_levels(:admins / :moderators), and :staff.
    let defaults: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM group_category_notification_defaults WHERE group_id IN ({groups})) \
             OR EXISTS (SELECT 1 FROM group_tag_notification_defaults WHERE group_id IN ({groups}))"
    ))
    .fetch_one(&mut *conn)
    .await?;
    if defaults {
        return Err(Unsupported("staff group category or tag notification defaults").into());
    }
    Ok(())
}

/// `Group.refresh_automatic_groups!(:admins, :moderators, :staff)`.
pub async fn refresh_staff_groups(conn: &mut PgConnection, i18n: &I18n) -> Result<(), AppError> {
    refresh_groups(conn, i18n, &STAFF_GROUPS).await
}

/// `Group.refresh_automatic_groups!`: every automatic group.
pub async fn refresh_automatic_groups(
    conn: &mut PgConnection,
    i18n: &I18n,
) -> Result<(), AppError> {
    refresh_groups(conn, i18n, &AUTOMATIC_GROUPS).await
}

/// What refresh_automatic_group! would change about the groups' own rows
/// (created when missing, renamed from the locale, made logged-on only,
/// moderators messageable by everyone), which is refused.
async fn check_groups(
    conn: &mut PgConnection,
    i18n: &I18n,
    groups: &[(i32, &str, Option<&str>)],
) -> Result<(), AppError> {
    #[derive(sqlx::FromRow)]
    struct GroupRow {
        name: String,
        full_name: Option<String>,
        visibility_level: i32,
        messageable_level: i32,
    }
    for (group_id, name, _) in groups {
        let group: Option<GroupRow> = sqlx::query_as(
            "SELECT name, full_name, visibility_level, messageable_level FROM groups WHERE id = $1",
        )
        .bind(group_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(group) = group else {
            return Err(Unsupported("creating a missing automatic group").into());
        };
        let default_name = i18n.t(&format!("groups.default_names.{name}"));
        let default_full_name = i18n.t(&format!("groups.default_full_names.{name}"));
        if default_name != Some(group.name.as_str())
            || default_full_name != group.full_name.as_deref()
            // everyone, anonymous_users and logged_in_users are made
            // logged-on only; the others only when public.
            || (matches!(group_id, 0 | 4 | 5) && group.visibility_level != 1)
            || group.visibility_level == 0
            || (*group_id == 2 && group.messageable_level != 99)
        {
            return Err(Unsupported("renaming or releveling an automatic group").into());
        }
    }
    Ok(())
}

/// The automatic groups' own rows, as refresh_automatic_groups! leaves
/// them; refused otherwise.
pub async fn check_automatic_groups(conn: &mut PgConnection, i18n: &I18n) -> Result<(), AppError> {
    check_groups(conn, i18n, &AUTOMATIC_GROUPS).await
}

/// `Group.reset_groups_user_count!(only_group_ids)`: the tally of human
/// members (any member of a non-automatic group).
pub async fn reset_groups_user_count(
    conn: &mut PgConnection,
    only: Option<i32>,
) -> Result<(), AppError> {
    sqlx::query(&format!(
        "WITH tally AS ( \
           SELECT g.id AS group_id, COUNT(gu.user_id) AS users FROM groups g \
           LEFT JOIN group_users gu ON gu.group_id = g.id \
             AND (gu.user_id > 0 OR (g.automatic AND g.id NOT IN ({AUTO_GROUP_IDS}))) \
           WHERE ($1::int IS NULL OR g.id = $1) GROUP BY g.id) \
         UPDATE groups SET user_count = tally.users FROM tally \
         WHERE id = tally.group_id AND user_count <> tally.users"
    ))
    .bind(only)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Each group (that keeps members) loses the users who no longer belong
/// and gains those who do, with publish_group_membership_updates for each
/// change, and its user count reset.
async fn refresh_groups(
    conn: &mut PgConnection,
    i18n: &I18n,
    groups: &[(i32, &str, Option<&str>)],
) -> Result<(), AppError> {
    check_groups(&mut *conn, i18n, groups).await?;
    for (group_id, _, member) in groups {
        let (group_id, Some(member)) = (*group_id, member) else {
            continue;
        };
        let title: Option<String> = sqlx::query_scalar("SELECT title FROM groups WHERE id = $1")
            .bind(group_id)
            .fetch_one(&mut *conn)
            .await?;
        // remove_users_from_automatic_group
        let removed: Vec<i32> = sqlx::query_scalar(&format!(
            "DELETE FROM group_users USING (SELECT id FROM users WHERE NOT {member} OR staged) x \
             WHERE group_id = $1 AND user_id = x.id RETURNING group_users.user_id"
        ))
        .bind(group_id)
        .fetch_all(&mut *conn)
        .await?;
        if !removed.is_empty() {
            sqlx::query(
                "UPDATE users SET flair_group_id = NULL WHERE id = ANY($1) AND flair_group_id = $2",
            )
            .bind(&removed)
            .bind(group_id)
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "UPDATE users SET primary_group_id = NULL WHERE id = ANY($1) AND primary_group_id = $2",
            )
            .bind(&removed)
            .bind(group_id)
            .execute(&mut *conn)
            .await?;
            if let Some(title) = title.filter(|t| !t.is_empty()) {
                sqlx::query("UPDATE users SET title = NULL WHERE id = ANY($1) AND title = $2")
                    .bind(&removed)
                    .bind(title)
                    .execute(&mut *conn)
                    .await?;
            }
            crate::jobs::enqueue(
                &mut *conn,
                "publish_group_membership_updates",
                json!({ "user_ids": removed, "group_id": group_id, "type": "remove" }),
            )
            .await?;
        }

        let added: Vec<i32> = sqlx::query_scalar(&format!(
            "INSERT INTO group_users (group_id, user_id, created_at, updated_at) \
             SELECT $1, x.id, clock_timestamp(), clock_timestamp() FROM group_users \
             RIGHT JOIN (SELECT id FROM users WHERE {member} AND NOT staged) x \
               ON x.id = user_id AND group_id = $1 \
             WHERE user_id IS NULL RETURNING group_users.user_id"
        ))
        .bind(group_id)
        .fetch_all(&mut *conn)
        .await?;
        if !added.is_empty() {
            crate::jobs::enqueue(
                &mut *conn,
                "publish_group_membership_updates",
                json!({ "user_ids": added, "group_id": group_id, "type": "add" }),
            )
            .await?;
        }

        reset_groups_user_count(&mut *conn, Some(group_id)).await?;
    }
    Ok(())
}

/// `revoke_moderation!` / `revoke_admin!`: set_permission to false, the
/// staff groups refreshed in the same transaction.
pub async fn revoke(
    conn: &mut PgConnection,
    i18n: &I18n,
    user_id: i32,
    permission: Permission,
) -> Result<(), AppError> {
    let column = match permission {
        Permission::Admin => "admin",
        Permission::Moderator => "moderator",
    };
    let mut tx = conn.begin().await?;
    sqlx::query(&format!(
        "UPDATE users SET {column} = FALSE, updated_at = clock_timestamp() WHERE id = $1 AND {column}"
    ))
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    refresh_staff_groups(&mut tx, i18n).await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Clone, Copy)]
pub enum Permission {
    Admin,
    Moderator,
}

/// StaffActionLogger's grant and revoke logs (`log_grant_moderation`,
/// `log_revoke_moderation`, `log_revoke_admin`).
pub async fn log(
    conn: &mut PgConnection,
    acting_user_id: i32,
    target_user_id: i32,
    action: i32,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO user_histories (action, acting_user_id, target_user_id, admin_only, created_at, updated_at) \
         VALUES ($1, $2, $3, TRUE, clock_timestamp(), clock_timestamp())",
    )
    .bind(action)
    .bind(acting_user_id)
    .bind(target_user_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// UserHistory.actions
pub const REVOKE_ADMIN: i32 = 33;
pub const REVOKE_MODERATION: i32 = 35;
pub const LOG_GRANT_MODERATION: i32 = GRANT_MODERATION;
pub const GRANT_ADMIN: i32 = 32;
