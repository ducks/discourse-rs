//! Slow mode's rules: Topic::SetSlowMode, TopicSlowMode (the groups that
//! may reply while it is on, and its notice) and what a refused reply is
//! told.

use serde_json::json;
use sqlx::PgConnection;

use crate::groups::visible_groups_scope;
use crate::guardian::Guardian;
use crate::posting::Ctx;
use crate::pretty_text::{self, MarkdownOptions};
use crate::topic_guardian::TopicCtx;
use crate::topic_timer::{self, SetOptions, SetOutcome, When, types};
use crate::{AppError, Unsupported};

/// `TopicSlowMode::MAX_NOTICE_LENGTH`
const MAX_NOTICE_LENGTH: usize = 3000;
// UserHistory.actions
const TOPIC_SLOW_MODE_SET: i32 = 110;
const TOPIC_SLOW_MODE_REMOVED: i32 = 111;

/// The service's params.
#[derive(Default)]
pub struct Params<'a> {
    /// As sent: cast to an integer, None or blank for none.
    pub seconds: Option<&'a str>,
    pub enabled_until: Option<&'a str>,
    pub allowed_group_ids: Vec<i32>,
    pub notice: Option<&'a str>,
}

pub enum Outcome {
    Set {
        /// `allowed_groups`, by name.
        groups: Vec<(i32, String)>,
    },
    /// The failed contract's errors.
    Invalid(Vec<String>),
    /// `model :topic` or `policy :can_moderate_topic` failed.
    NotFound,
    Forbidden,
    /// `policy :can_edit_existing_rules`
    HiddenRules,
    /// `policy :allowed_groups_valid`
    UnknownGroups,
    /// `Discourse::InvalidParameters` out of the timer.
    InvalidTime,
}

/// `Topic::SetSlowMode.call`, in the caller's transaction, which is to be
/// rolled back on any outcome but `Set`.
pub async fn set(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    topic_id: i32,
    params: &Params<'_>,
) -> Result<Outcome, AppError> {
    let s = ctx.settings;
    let notice = params.notice.map(str::trim).filter(|n| !n.is_empty());
    let seconds = params
        .seconds
        .filter(|v| !crate::ruby::is_blank(v))
        .map(crate::ruby::to_i);
    let seconds = match validate(ctx, seconds, notice) {
        Ok(seconds) => seconds,
        Err(errors) => return Ok(Outcome::Invalid(errors)),
    };
    let enabled = seconds > 0;
    let Some(topic) = TopicCtx::load(&mut *conn, s, guardian, topic_id).await? else {
        return Ok(Outcome::NotFound);
    };
    if topic.trashed() {
        return Ok(Outcome::NotFound);
    }
    let secure = guardian.secure_category_ids(&mut *conn, s).await?;
    if !guardian.can_moderate(guardian.can_see_topic(s, &topic, true, &secure)?) {
        return Ok(Outcome::Forbidden);
    }
    let existing = allowed_group_ids(&mut *conn, topic_id).await?;
    if visible_groups(&mut *conn, guardian, &existing).await?.len() != existing.len() {
        return Ok(Outcome::HiddenRules);
    }
    let mut asked = params.allowed_group_ids.clone();
    asked.sort_unstable();
    asked.dedup();
    let groups = if enabled {
        visible_groups(&mut *conn, guardian, &asked).await?
    } else {
        Vec::new()
    };
    if enabled && groups.len() != asked.len() {
        return Ok(Outcome::UnknownGroups);
    }

    crate::jobs::topic_timers::set_slow_mode_seconds(&mut *conn, s, topic_id, seconds).await?;
    if enabled && (!groups.is_empty() || notice.is_some()) {
        let ids: Vec<i32> = groups.iter().map(|(id, _)| *id).collect();
        save_rules(&mut *conn, ctx, topic_id, &ids, notice).await?;
    } else if clear(&mut *conn, topic_id).await? {
        touch(&mut *conn, topic_id).await?;
    }

    // update_timer
    let until = params
        .enabled_until
        .filter(|t| enabled && !crate::ruby::is_blank(t));
    let by: Option<i32> = sqlx::query_scalar(
        "SELECT user_id FROM topic_timers WHERE timerable_id = $1 AND type = 'TopicTimer' \
           AND status_type = $2 AND deleted_at IS NULL ORDER BY id LIMIT 1",
    )
    .bind(topic_id)
    .bind(types::CLEAR_SLOW_MODE)
    .fetch_optional(&mut *conn)
    .await?;
    let timer = topic_timer::set_or_create_timer(
        &mut *conn,
        ctx,
        topic_id,
        types::CLEAR_SLOW_MODE,
        until.map_or(When::Blank, When::Text),
        &SetOptions {
            by_user: by.or(guardian.user_id()),
            ..Default::default()
        },
    )
    .await?;
    match timer {
        SetOutcome::InvalidParameters => return Ok(Outcome::InvalidTime),
        SetOutcome::Invalid(message) => {
            return Err(
                std::io::Error::other(format!("ActiveRecord::RecordInvalid: {message}")).into(),
            );
        }
        SetOutcome::Nothing | SetOutcome::Saved { .. } => {}
    }

    // StaffActionLogger#log_topic_slow_mode
    let mut details = Vec::new();
    if enabled {
        details.push(format!("interval: {seconds}"));
        details.push(format!("until: {}", until.unwrap_or_default()));
        if !groups.is_empty() {
            let names: Vec<&str> = groups.iter().map(|(_, name)| name.as_str()).collect();
            details.push(format!("allowed_groups: {}", names.join(", ")));
        }
        if let Some(notice) = notice {
            details.push(format!("notice: {notice}"));
        }
    }
    sqlx::query(
        "INSERT INTO user_histories (action, acting_user_id, topic_id, details, admin_only, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, FALSE, clock_timestamp(), clock_timestamp())",
    )
    .bind(if enabled { TOPIC_SLOW_MODE_SET } else { TOPIC_SLOW_MODE_REMOVED })
    .bind(guardian.user_id())
    .bind(topic_id)
    .bind(details.join("\n"))
    .execute(&mut *conn)
    .await?;
    publish_change(conn, ctx, topic_id).await?;
    Ok(Outcome::Set { groups })
}

/// The contract's validations: the seconds, or its errors.
fn validate(ctx: &Ctx<'_>, seconds: Option<i64>, notice: Option<&str>) -> Result<i32, Vec<String>> {
    let message = |key: &str| ctx.t(&format!("errors.messages.{key}"));
    let counted = |key: &str, count: usize| {
        let count = count.to_string();
        ctx.i18n
            .t_with(&format!("errors.messages.{key}"), &[("count", &count)])
            .unwrap_or_default()
    };
    let mut errors = Vec::new();
    match seconds {
        None => {
            errors.push(format!("Seconds {}", message("blank")));
            errors.push(format!("Seconds {}", message("not_a_number")));
        }
        Some(n) if n < 0 => {
            errors.push(format!(
                "Seconds {}",
                counted("greater_than_or_equal_to", 0)
            ));
        }
        Some(n) if n > 0 && notice.is_some_and(|t| t.chars().count() > MAX_NOTICE_LENGTH) => {
            let too_long = counted("too_long.other", MAX_NOTICE_LENGTH);
            errors.push(format!("Notice {too_long}"));
        }
        Some(_) => {}
    }
    match seconds.and_then(|n| i32::try_from(n).ok()) {
        Some(n) if errors.is_empty() => Ok(n),
        _ => Err(errors),
    }
}

/// `slow_mode.update!(allowed_group_ids:, notice:)`, the notice cooked
/// with it, and the topic touched when that changed anything.
async fn save_rules(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    topic_id: i32,
    group_ids: &[i32],
    notice: Option<&str>,
) -> Result<(), AppError> {
    let cooked = match notice {
        Some(notice) => {
            Some(pretty_text::cook(ctx.host, notice, &MarkdownOptions::default()).await?)
        }
        None => None,
    };
    let saved = sqlx::query(
        "INSERT INTO topic_slow_modes AS m \
           (topic_id, allowed_group_ids, notice, cooked_notice, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, clock_timestamp(), clock_timestamp()) \
         ON CONFLICT (topic_id) DO UPDATE SET allowed_group_ids = EXCLUDED.allowed_group_ids, \
           notice = EXCLUDED.notice, cooked_notice = EXCLUDED.cooked_notice, \
           updated_at = EXCLUDED.updated_at \
         WHERE (m.allowed_group_ids, m.notice) IS DISTINCT FROM \
               (EXCLUDED.allowed_group_ids, EXCLUDED.notice)",
    )
    .bind(topic_id)
    .bind(group_ids)
    .bind(notice)
    .bind(cooked)
    .execute(&mut *conn)
    .await?;
    if saved.rows_affected() > 0 {
        touch(conn, topic_id).await?;
    }
    Ok(())
}

async fn touch(conn: &mut PgConnection, topic_id: i32) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE topics SET updated_at = clock_timestamp() WHERE id = $1")
        .bind(topic_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// `clear_slow_mode_settings`, which Topic runs whenever its slow mode
/// ends: the topic's rules deleted, and whether it had any.
pub async fn clear(conn: &mut PgConnection, topic_id: i32) -> Result<bool, sqlx::Error> {
    let deleted = sqlx::query("DELETE FROM topic_slow_modes WHERE topic_id = $1")
        .bind(topic_id)
        .execute(conn)
        .await?;
    Ok(deleted.rows_affected() > 0)
}

/// `TopicSlowMode.remove_group!`
pub async fn remove_group(conn: &mut PgConnection, group_id: i32) -> Result<(), sqlx::Error> {
    let topics: Vec<i64> = sqlx::query_scalar(
        "UPDATE topic_slow_modes SET allowed_group_ids = array_remove(allowed_group_ids, $1), \
                                     updated_at = CURRENT_TIMESTAMP \
         WHERE $1 = ANY(allowed_group_ids) RETURNING topic_id",
    )
    .bind(group_id)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query("UPDATE topics SET updated_at = clock_timestamp() WHERE id = ANY($1)")
        .bind(&topics)
        .execute(conn)
        .await?;
    Ok(())
}

/// Tells who has the topic open to load it again.
pub async fn publish_change(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    topic_id: i32,
) -> Result<(), AppError> {
    let message = json!({ "reload_topic": true });
    crate::bus::publish_to_topic(ctx.bus, conn, topic_id, &message).await
}

/// `topic.topic_slow_mode&.allowed_group_ids`
async fn allowed_group_ids(
    conn: &mut PgConnection,
    topic_id: i32,
) -> Result<Vec<i32>, sqlx::Error> {
    let ids: Option<Vec<i32>> =
        sqlx::query_scalar("SELECT allowed_group_ids FROM topic_slow_modes WHERE topic_id = $1")
            .bind(topic_id)
            .fetch_optional(conn)
            .await?;
    Ok(ids.unwrap_or_default())
}

/// `Group.visible_groups(user).where(id: ids).order(:name)`
pub async fn visible_groups(
    conn: &mut PgConnection,
    guardian: &Guardian,
    ids: &[i32],
) -> Result<Vec<(i32, String)>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let visible = visible_groups_scope(guardian, "g", false, false);
    sqlx::query_as(&format!(
        "SELECT g.id, g.name::text FROM groups g WHERE g.id = ANY($1) AND {visible} ORDER BY g.name"
    ))
    .bind(ids)
    .fetch_all(conn)
    .await
}

/// `TopicSlowMode.restricted_error_message(topic, user)`
pub async fn restricted_message(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    topic_id: i32,
) -> Result<String, AppError> {
    let ids = allowed_group_ids(&mut *conn, topic_id).await?;
    let names: Vec<String> = visible_groups(&mut *conn, guardian, &ids)
        .await?
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    let connector = |key: &str| ctx.t(&format!("slow_mode.groups_list.{key}"));
    let groups = match names.as_slice() {
        [] => return Ok(ctx.t("slow_mode.restricted_certain_groups")),
        [one] => one.clone(),
        [one, other] => format!("{one}{}{other}", connector("two_words_connector")),
        [rest @ .., last] => format!(
            "{}{}{last}",
            rest.join(&connector("words_connector")),
            connector("last_word_connector")
        ),
    };
    Ok(ctx
        .i18n
        .t_with("slow_mode.restricted_groups", &[("groups", &groups)])
        .unwrap_or_default())
}

/// PostCreator#valid?'s wait, for a topic in slow mode: what the author is
/// told when their last post there is too recent.
pub async fn wait_message(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    topic_id: i32,
) -> Result<Option<String>, AppError> {
    // affected_by_slow_mode?
    let Some(user_id) = guardian
        .user_id()
        .filter(|id| *id > 0 && !guardian.is_staff())
    else {
        return Ok(None);
    };
    let left: Option<f64> = sqlx::query_scalar(
        "SELECT (EXTRACT(EPOCH FROM p.created_at - clock_timestamp()::timestamp) + t.slow_mode_seconds)::float8 \
         FROM posts p JOIN topics t ON t.id = p.topic_id \
         WHERE p.topic_id = $1 AND p.user_id = $2 AND p.deleted_at IS NULL \
         ORDER BY p.created_at DESC LIMIT 1",
    )
    .bind(topic_id)
    .bind(user_id)
    .fetch_optional(conn)
    .await?;
    Ok(left.filter(|left| *left > 0.0).map(|left| {
        let time = crate::rate_limiter::time_left(ctx.i18n, left.ceil() as i64);
        ctx.i18n
            .t_with("slow_mode_enabled", &[("time", &time)])
            .unwrap_or_default()
    }))
}

/// `allowed_group_ids` as the contract casts them.
pub fn group_ids(ids: &[String]) -> Result<Vec<i32>, AppError> {
    ids.iter()
        .filter(|id| !crate::ruby::is_blank(id))
        .map(|id| {
            i32::try_from(crate::ruby::to_i(id))
                .map_err(|_| Unsupported("a group id past an integer's range").into())
        })
        .collect()
}
