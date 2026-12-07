//! Chat's part of Notification::Feed (ee3689b8566, 9bc23cb71a5):
//! `ChannelFetcher.allowed_channels`, the two notification visibility
//! rules plugin.rb registers and `MessageBookmarkable.visible_scope`, each
//! as SQL the Feed puts into its visibility condition on `notifications`.

use sqlx::PgConnection;

use crate::AppError;
use crate::guardian::Guardian;
use crate::notifications::feed::{data_id, exists};
use crate::site_settings::SiteSettings;

/// `chat_mention`, `chat_invitation`, `chat_watched_thread`: the types the
/// channel rule covers.
pub const CHANNEL_RULE_TYPES: &[i32] = &[29, 31, 40];
/// `chat_watched_thread`: the type the original message rule covers.
pub const THREAD_RULE_TYPES: &[i32] = &[40];

/// `ChannelFetcher.allowed_channels(guardian)` as a condition on
/// `chat_channels`, past Chat::Channel's default scope: the category
/// channels of a category the guardian may post in and see (the anonymous
/// visitor's, with anonymous public channel access, those of a category
/// they see) and the direct message channels they are in. None when the
/// guardian can't chat (`Chat::Channel.none`).
async fn allowed_channels(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<Option<String>, AppError> {
    if !super::can_chat(&mut *conn, settings, guardian).await? {
        return Ok(None);
    }
    // Category.secured(guardian)
    let secure = guardian.secure_category_ids(&mut *conn, settings).await?;
    let secured = if secure.is_empty() {
        "NOT categories.read_restricted".to_string()
    } else {
        let ids = secure
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        format!("(NOT categories.read_restricted OR categories.id IN ({ids}))")
    };
    // allowed_categories(guardian)
    let allowed =
        if guardian.is_anonymous() && super::anonymous_public_channel_access_allowed(settings)? {
            secured.clone()
        } else {
            super::categories_scoped_to(guardian, "1, 2")
        };
    let categories = exists(&format!(
        "SELECT 1 FROM categories WHERE {allowed} AND {secured} \
         AND (categories.id = chat_channels.chatable_id)"
    ));
    let user_id = guardian
        .user_id()
        .map_or_else(|| "NULL".to_string(), |id| id.to_string());
    let direct_messages = exists(&format!(
        "SELECT 1 FROM direct_message_users WHERE direct_message_users.user_id = {user_id} \
         AND (direct_message_users.direct_message_channel_id = chat_channels.chatable_id)"
    ));
    Ok(Some(format!(
        "((chat_channels.chatable_type = 'Category' AND {categories}) \
          OR (chat_channels.chatable_type = 'DirectMessage' AND {direct_messages}))"
    )))
}

/// The rule for chat_mention, chat_invitation and chat_watched_thread: the
/// channel the data names is one the guardian may access.
pub async fn channel_rule(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<String, AppError> {
    let Some(allowed) = allowed_channels(conn, settings, guardian).await? else {
        return Ok("FALSE".to_string());
    };
    Ok(exists(&format!(
        "SELECT 1 FROM chat_channels WHERE chat_channels.deleted_at IS NULL AND {allowed} \
         AND (chat_channels.id = {})",
        data_id("chat_channel_id")
    )))
}

/// The rule for chat_watched_thread: the thread's original message is
/// there, and not trashed unless the guardian is staff or moderates the
/// channel's category.
pub fn thread_rule(settings: &SiteSettings, guardian: &Guardian) -> Result<String, AppError> {
    let original = format!(
        "chat_messages.id = (SELECT original_message_id FROM chat_threads WHERE id = {})",
        data_id("chat_thread_id")
    );
    if guardian.is_staff() {
        return Ok(exists(&format!(
            "SELECT 1 FROM chat_messages WHERE ({original})"
        )));
    }
    // moderated_category_ids
    let moderated = match guardian.category_group_moderator_sql() {
        Some(ids) if guardian.category_group_moderation_allowed(settings)? => {
            format!("chat_channels.chatable_id IN ({ids})")
        }
        _ => "1=0".to_string(),
    };
    Ok(exists(&format!(
        "SELECT 1 FROM chat_messages WHERE (({original}) AND chat_messages.deleted_at IS NULL \
           OR ({original}) AND chat_messages.chat_channel_id IN \
             (SELECT chat_channels.id FROM chat_channels WHERE chat_channels.deleted_at IS NULL \
                AND chat_channels.chatable_type = 'Category' AND {moderated}))"
    )))
}

/// `MessageBookmarkable.visible_scope(guardian)` for the bookmark reminder
/// whose data names a chat message: the message, not trashed, is in a
/// channel the guardian may access.
pub async fn bookmark_rule(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<String, AppError> {
    let Some(allowed) = allowed_channels(conn, settings, guardian).await? else {
        return Ok("FALSE".to_string());
    };
    Ok(exists(&format!(
        "SELECT 1 FROM chat_messages INNER JOIN chat_channels \
           ON chat_channels.deleted_at IS NULL AND chat_channels.id = chat_messages.chat_channel_id \
         WHERE chat_messages.deleted_at IS NULL AND {allowed} \
           AND (chat_messages.id = {})",
        data_id("bookmarkable_id")
    )))
}
