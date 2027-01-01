//! The private messages an invite gives access to (InviteRedeemer's
//! private topic grants): given once the invitee is known to own the
//! address invited, and until then held back on the invite, for
//! `Invite.complete_private_topic_grants_for` to give.

use sqlx::PgConnection;

use super::invite_redeem::{RedeemArgs, create_invite_notification, primary_email};
use crate::guardian::Guardian;
use crate::invites::{self, Invite, emailed_status};
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

/// `invite.email_token_matches?(token)`
pub(super) fn email_token_matches(invite: &Invite, token: Option<&str>) -> bool {
    let present = |t: Option<&str>| t.is_some_and(|t| !crate::ruby::is_blank(t));
    invite.is_email_invite()
        && invite.emailed_status != Some(emailed_status::NOT_REQUIRED)
        && present(token)
        && present(invite.email_token.as_deref())
        && invite.email_token.as_deref() == token
}

/// `email_ownership_verified?`
pub(super) async fn email_ownership_verified(
    conn: &mut PgConnection,
    invite: &Invite,
    email: &str,
    args: &RedeemArgs,
    user_id: i32,
) -> Result<bool, AppError> {
    if args.email_verified || email_token_matches(invite, args.email_token.as_deref()) {
        return Ok(true);
    }
    owns_address(conn, user_id, email).await
}

/// The same with nothing else to go by: an active user whose address it
/// is. A provider's activation can leave another, unconfirmed address.
async fn owns_address(
    conn: &mut PgConnection,
    user_id: i32,
    email: &str,
) -> Result<bool, AppError> {
    let active = user_active(&mut *conn, user_id).await?;
    if !active || primary_email(&mut *conn, user_id).await?.to_lowercase() != email.to_lowercase() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM single_sign_on_records WHERE user_id = $1) \
             OR EXISTS (SELECT 1 FROM email_tokens WHERE user_id = $1 AND email = $2 AND confirmed)",
    )
    .bind(user_id)
    .bind(email)
    .fetch_one(conn)
    .await?)
}

async fn user_active(conn: &mut PgConnection, user_id: i32) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT active FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(conn)
        .await
}

/// The invite again, locked: `with_lock`, which fails at once when asked
/// not to wait.
async fn lock(
    conn: &mut PgConnection,
    invite_id: i32,
    wait: bool,
) -> Result<Option<Invite>, sqlx::Error> {
    let nowait = if wait { "" } else { " NOWAIT" };
    sqlx::query(&format!(
        "SELECT id FROM invites WHERE id = $1 FOR UPDATE{nowait}"
    ))
    .bind(invite_id)
    .execute(&mut *conn)
    .await?;
    Invite::find_with_deleted(conn, invite_id).await
}

/// `add_to_private_topics_if_invited` for an invitee who owns the address:
/// the messages this invite names, and those other invites to the address
/// name that can still be redeemed, for inviters who may still invite to
/// them.
pub(super) async fn add_to_private_topics_if_invited(
    conn: &mut PgConnection,
    state: &AppState,
    s: &SiteSettings,
    invite: &Invite,
    email: &str,
    args: &RedeemArgs,
    user_id: i32,
) -> Result<(), AppError> {
    let others = args.email_verified || user_active(&mut *conn, user_id).await?;
    let rows: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT ti.id, ti.invite_id FROM topic_invites ti \
         JOIN invites i ON i.id = ti.invite_id AND i.deleted_at IS NULL \
         JOIN topics t ON t.id = ti.topic_id AND t.deleted_at IS NULL \
         WHERE t.archetype = 'private_message' AND i.email = $1 ORDER BY ti.id",
    )
    .bind(invites::email_downcase(email))
    .fetch_all(&mut *conn)
    .await?;
    for (topic_invite, invite_id) in rows {
        if invite_id == invite.id {
            grant(
                &mut *conn,
                state,
                s,
                invite,
                user_id,
                &[topic_invite],
                false,
            )
            .await?;
        } else if others {
            // consume_private_topic_grant
            let Some(other) = lock(&mut *conn, invite_id, false).await? else {
                continue;
            };
            if other.redeemable(&mut *conn).await?
                && may_grant(&mut *conn, s, &other, topic_invite).await?
            {
                consume(
                    &mut *conn,
                    state,
                    s,
                    &other,
                    user_id,
                    &[topic_invite],
                    false,
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// `inviter.guardian.can_invite_to?(topic)` for a topic invite.
async fn may_grant(
    conn: &mut PgConnection,
    s: &SiteSettings,
    invite: &Invite,
    topic_invite: i32,
) -> Result<bool, AppError> {
    let topic_id: i32 = sqlx::query_scalar("SELECT topic_id FROM topic_invites WHERE id = $1")
        .bind(topic_invite)
        .fetch_one(&mut *conn)
        .await?;
    let Some(inviter) = SessionUser::load(&mut *conn, invite.invited_by_id).await? else {
        return Ok(false);
    };
    let guardian = Guardian::for_user(&mut *conn, &inviter).await?;
    Ok(
        match invites::topic_for(&mut *conn, s, &guardian, topic_id).await? {
            Some((topic, can_see)) => guardian.can_invite_to(s, &topic, can_see)?,
            None => false,
        },
    )
}

/// The user let into the messages of an invite's topic invites, as far as
/// its inviter still may, and told of each with `notify`.
async fn grant(
    conn: &mut PgConnection,
    state: &AppState,
    s: &SiteSettings,
    invite: &Invite,
    user_id: i32,
    topic_invites: &[i32],
    notify: bool,
) -> Result<(), AppError> {
    let rows: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT ti.id, ti.topic_id FROM topic_invites ti \
         JOIN topics t ON t.id = ti.topic_id AND t.deleted_at IS NULL \
         WHERE ti.id = ANY($1) AND t.archetype = 'private_message' ORDER BY ti.id",
    )
    .bind(topic_invites)
    .fetch_all(&mut *conn)
    .await?;
    for (topic_invite, topic_id) in rows {
        if !may_grant(&mut *conn, s, invite, topic_invite).await? {
            continue;
        }
        let added = sqlx::query(
            "INSERT INTO topic_allowed_users (topic_id, user_id, created_at, updated_at) \
             SELECT $1, $2, clock_timestamp(), clock_timestamp() \
             WHERE NOT EXISTS (SELECT 1 FROM topic_allowed_users WHERE topic_id = $1 AND user_id = $2)",
        )
        .bind(topic_id)
        .bind(user_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if added == 0 || !notify {
            continue;
        }
        // notify_private_topic_invitee: ignoring or muting the inviter
        // leaves the notification out.
        let (Some(user), Some(inviter)) = (
            SessionUser::load(&mut *conn, user_id).await?,
            SessionUser::load(&mut *conn, invite.invited_by_id).await?,
        ) else {
            continue;
        };
        let guardian = Guardian::for_user(&mut *conn, &user).await?;
        let seen = invites::topic_for(&mut *conn, s, &guardian, topic_id).await?;
        if matches!(seen, Some((_, true))) {
            create_invite_notification(&mut *conn, state, s, topic_id, user_id, &inviter).await?;
        }
    }
    Ok(())
}

/// `consume_private_topic_grants`: the access given and the topic invites
/// spent, and the invite with them when there is nothing more to it.
async fn consume(
    conn: &mut PgConnection,
    state: &AppState,
    s: &SiteSettings,
    invite: &Invite,
    user_id: i32,
    topic_invites: &[i32],
    notify: bool,
) -> Result<(), AppError> {
    if topic_invites.is_empty() {
        return Ok(());
    }
    grant(&mut *conn, state, s, invite, user_id, topic_invites, notify).await?;
    sqlx::query("DELETE FROM topic_invites WHERE id = ANY($1)")
        .bind(topic_invites)
        .execute(&mut *conn)
        .await?;
    let more: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM topic_invites WHERE invite_id = $1) \
             OR EXISTS (SELECT 1 FROM invited_groups ig JOIN groups g ON g.id = ig.group_id \
                        WHERE ig.invite_id = $1)",
    )
    .bind(invite.id)
    .fetch_one(&mut *conn)
    .await?;
    if more || invite.admin || invite.moderator {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO invited_users (invite_id, user_id, redeemed_at, created_at, updated_at) \
         VALUES ($1, $2, clock_timestamp(), clock_timestamp(), clock_timestamp())",
    )
    .bind(invite.id)
    .bind(user_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query("UPDATE invites SET redemption_count = redemption_count + 1 WHERE id = $1")
        .bind(invite.id)
        .execute(conn)
        .await?;
    Ok(())
}

/// `record_deferred_private_topic_grants`: whom the messages wait for,
/// kept on the other invites to the address and on this redemption.
pub(super) async fn defer_private_topic_grants(
    conn: &mut PgConnection,
    invite: &Invite,
    email: &str,
    user_id: i32,
    record_id: i64,
) -> Result<(), AppError> {
    let invite_ids: Vec<i32> = sqlx::query_scalar(
        "SELECT i.id FROM invites i WHERE i.deleted_at IS NULL AND i.email = $1 \
           AND EXISTS (SELECT 1 FROM topic_invites ti \
             JOIN topics t ON t.id = ti.topic_id AND t.deleted_at IS NULL \
             WHERE ti.invite_id = i.id AND t.archetype = 'private_message') ORDER BY i.id",
    )
    .bind(invites::email_downcase(email))
    .fetch_all(&mut *conn)
    .await?;
    for id in invite_ids.iter().copied().filter(|id| *id != invite.id) {
        let Some(other) = lock(&mut *conn, id, false).await? else {
            continue;
        };
        if !other.redeemable(&mut *conn).await? {
            continue;
        }
        sqlx::query(
            "UPDATE topic_invites SET deferred_recipient_id = $2 \
             WHERE invite_id = $1 AND deferred_recipient_id IS NULL AND topic_id IN \
               (SELECT id FROM topics WHERE archetype = 'private_message' AND deleted_at IS NULL)",
        )
        .bind(id)
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    }
    if invite.is_email_invite() && invite_ids.contains(&invite.id) {
        sqlx::query(
            "UPDATE invited_users SET private_topic_grants_pending = TRUE, \
                                      updated_at = clock_timestamp() WHERE id = $1",
        )
        .bind(record_id)
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// `Invite.complete_private_topic_grants_for(user, email_verified:,
/// except_invite:)`: what invites to the user's address held back.
pub(crate) async fn complete_private_topic_grants_for(
    conn: &mut PgConnection,
    state: &AppState,
    s: &SiteSettings,
    user_id: i32,
    email_verified: bool,
    except: Option<i32>,
) -> Result<(), AppError> {
    let email = primary_email(&mut *conn, user_id).await?;
    let ids: Vec<i32> = sqlx::query_scalar(
        "SELECT i.id FROM invites i \
         WHERE i.email = $1 AND i.deleted_at IS NULL AND i.id IS DISTINCT FROM $3 \
           AND (EXISTS (SELECT 1 FROM invited_users iu WHERE iu.invite_id = i.id \
                          AND iu.user_id = $2 AND iu.private_topic_grants_pending) \
             OR (i.redemption_count = 0 AND EXISTS \
                  (SELECT 1 FROM topic_invites ti WHERE ti.invite_id = i.id \
                     AND ti.deferred_recipient_id = $2))) \
         ORDER BY i.id",
    )
    .bind(invites::email_downcase(&email))
    .bind(user_id)
    .bind(except)
    .fetch_all(&mut *conn)
    .await?;
    for id in ids {
        // complete_private_topic_grants
        if !user_active(&mut *conn, user_id).await? {
            return Ok(());
        }
        let Some(invite) = lock(&mut *conn, id, true).await? else {
            continue;
        };
        if !invite.is_email_invite()
            || !invite.email_matches(&email)
            || invite.expired()
            || invite.deleted_at.is_some()
            || !(email_verified || owns_address(&mut *conn, user_id, &email).await?)
        {
            continue;
        }
        if !invite.redeemed(&mut *conn).await? {
            let held: Vec<i32> = sqlx::query_scalar(
                "SELECT id FROM topic_invites \
                 WHERE invite_id = $1 AND deferred_recipient_id = $2 ORDER BY id",
            )
            .bind(id)
            .bind(user_id)
            .fetch_all(&mut *conn)
            .await?;
            consume(&mut *conn, state, s, &invite, user_id, &held, true).await?;
            continue;
        }
        let record: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM invited_users WHERE invite_id = $1 AND user_id = $2 \
               AND private_topic_grants_pending FOR UPDATE",
        )
        .bind(id)
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(record) = record else {
            continue;
        };
        let all: Vec<i32> =
            sqlx::query_scalar("SELECT id FROM topic_invites WHERE invite_id = $1 ORDER BY id")
                .bind(id)
                .fetch_all(&mut *conn)
                .await?;
        grant(&mut *conn, state, s, &invite, user_id, &all, true).await?;
        // The marker goes with the grants, so that a retry cannot bring
        // back access taken away since.
        sqlx::query(
            "UPDATE invited_users SET private_topic_grants_pending = FALSE, \
                                      updated_at = clock_timestamp() WHERE id = $1",
        )
        .bind(record)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// `Invite.cancel_pending_private_topic_grants(topic, user)`: a user
/// removed from a message is not let back in by what was held back.
pub(crate) async fn cancel_pending_private_topic_grants(
    conn: &mut PgConnection,
    topic_id: i32,
    user_id: i32,
) -> Result<(), AppError> {
    let email = invites::email_downcase(&primary_email(&mut *conn, user_id).await?);
    let locked: Vec<i32> = sqlx::query_scalar(
        "SELECT i.id FROM invites i WHERE i.deleted_at IS NULL \
           AND i.id IN (SELECT invite_id FROM topic_invites WHERE topic_id = $1) \
           AND (i.email = $3 \
             OR i.id IN (SELECT invite_id FROM invited_users \
                         WHERE user_id = $2 AND private_topic_grants_pending) \
             OR i.id IN (SELECT invite_id FROM topic_invites \
                         WHERE topic_id = $1 AND deferred_recipient_id = $2)) \
         ORDER BY i.id FOR UPDATE",
    )
    .bind(topic_id)
    .bind(user_id)
    .bind(email)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM topic_invites WHERE topic_id = $1 AND invite_id = ANY($3) \
           AND (deferred_recipient_id = $2 \
             OR invite_id IN (SELECT invite_id FROM invited_users \
                              WHERE user_id = $2 AND private_topic_grants_pending))",
    )
    .bind(topic_id)
    .bind(user_id)
    .bind(locked)
    .execute(conn)
    .await?;
    Ok(())
}
