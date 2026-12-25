//! `DiscourseAi::AiBot::UserFlair` (lib/ai_bot/user_flair.rb): the
//! automatic "AI users" group whose flair marks the accounts AI speaks as.
//! Only its after_commit half: `sync_all!` is a fixture's, run on deploys.

use sqlx::PgConnection;

use super::t;
use crate::group_manager as manager;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported};

const GROUP_NAME: &str = "discourse_ai_users";
const FLAIR_ICON: &str = "discourse-ai";
/// `Group.visibility_levels[:staff]`
const STAFF: i32 = 3;

/// `sync_user_ids!` for accounts agents were just given, once that is
/// committed: each joins the group and wears its flair.
pub async fn add_agent_users(
    state: &AppState,
    settings: &SiteSettings,
    user_ids: &[i32],
) -> Result<(), AppError> {
    if user_ids.is_empty() {
        return Ok(());
    }
    let host = crate::pretty_text::Host::from_state(state);
    let promotion = crate::promotion::Ctx {
        settings,
        i18n: &state.i18n,
        host: &host,
        config: &state.config,
    };
    let cx = manager::Cx {
        state,
        promotion: &promotion,
    };
    let mut tx = state.pool.begin().await?;
    for user_id in user_ids {
        let group_id = ensure_group(&mut tx, state, settings, &host).await?;
        let group = manager::find(&mut tx, group_id)
            .await?
            .ok_or(Unsupported("the AI users group gone while in use"))?;
        manager::add_many(&mut tx, &cx, &group, &[*user_id], true).await?;
        sqlx::query(
            "UPDATE users SET flair_group_id = $2, updated_at = now() \
             WHERE id = $1 AND flair_group_id IS DISTINCT FROM $2",
        )
        .bind(user_id)
        .bind(group_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// `ensure_group!`: the group made, or put back as it should be.
async fn ensure_group(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    host: &crate::pretty_text::Host,
) -> Result<i32, AppError> {
    let full_name = t(&state.i18n, "discourse_ai.ai_bot.ai_users", &[]);
    let found: Option<(i32, Option<String>)> =
        sqlx::query_as("SELECT id, bio_raw FROM groups WHERE name = $1")
            .bind(GROUP_NAME)
            .fetch_optional(&mut *conn)
            .await?;
    let bio = match &found {
        Some((_, Some(bio))) if !crate::ruby::is_blank(bio) => None,
        _ => Some(t(&state.i18n, "discourse_ai.ai_bot.ai_users_bio", &[])),
    };
    let cooked = match &bio {
        Some(bio) => Some(
            crate::pretty_text::cook(host, bio, &crate::pretty_text::MarkdownOptions::default())
                .await?,
        ),
        None => None,
    };
    let (id, event) = match found {
        Some((id, _)) => {
            let changed = sqlx::query(
                "UPDATE groups SET automatic = TRUE, flair_icon = $2, full_name = $3, \
                     mentionable_level = 0, messageable_level = 0, visibility_level = $4, \
                     members_visibility_level = $4, bio_raw = COALESCE($5, bio_raw), \
                     bio_cooked = COALESCE($6, bio_cooked), updated_at = now() \
                 WHERE id = $1 AND ($5 IS NOT NULL OR (automatic, flair_icon, full_name, \
                     mentionable_level, messageable_level, visibility_level, \
                     members_visibility_level) \
                     IS DISTINCT FROM (TRUE, $2::varchar, $3::varchar, 0, 0, $4, $4))",
            )
            .bind(id)
            .bind(FLAIR_ICON)
            .bind(&full_name)
            .bind(STAFF)
            .bind(&bio)
            .bind(&cooked)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if changed == 0 {
                return Ok(id);
            }
            (id, "group_updated")
        }
        None => {
            let id = sqlx::query_scalar(
                "INSERT INTO groups (name, automatic, flair_icon, full_name, mentionable_level, \
                     messageable_level, visibility_level, members_visibility_level, bio_raw, \
                     bio_cooked, created_at, updated_at) \
                 VALUES ($1, TRUE, $2, $3, 0, 0, $4, $4, $5, $6, now(), now()) RETURNING id",
            )
            .bind(GROUP_NAME)
            .bind(FLAIR_ICON)
            .bind(&full_name)
            .bind(STAFF)
            .bind(&bio)
            .bind(&cooked)
            .fetch_one(&mut *conn)
            .await?;
            (id, "group_created")
        }
    };
    crate::web_hooks::enqueue_group_hooks(
        conn,
        &crate::web_hooks::Payloads {
            settings,
            i18n: &state.i18n,
            config: &state.config,
        },
        event,
        id,
    )
    .await?;
    Ok(id)
}
