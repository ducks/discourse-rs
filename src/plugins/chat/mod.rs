//! chat: Discourse's chat plugin, a channel per category (CategoryChannel)
//! or per set of users (DirectMessageChannel), on its own tables
//! (`chat_channels`, `user_chat_channel_memberships`, `chat_messages`...).
//!
//! This module holds what the rest of the app asks of it: whether the
//! plugin is on, the guardian's chat checks, the channels a viewer may see
//! (ChannelFetcher.generate_allowed_channel_ids_sql), and the keys it adds
//! to users, the current user and their options.

pub mod actions_view;
pub mod admin_view;
pub mod archive;
pub mod auto_join;
pub mod bookmarks;
pub mod channel_create;
pub mod channel_menus;
pub mod channel_settings;
pub mod channels;
pub mod chatables;
pub(crate) mod collapser;
pub mod cook;
pub mod create;
pub mod direct_messages;
pub mod dm_create;
pub mod dm_groups;
pub mod drawer;
pub mod flags;
pub mod homepage;
pub mod incoming_webhooks;
pub mod info;
pub mod interact;
pub mod list_bypass;
pub mod membership;
pub mod mentions;
pub mod messages;
pub mod modify;
pub mod mover;
pub mod new_message;
pub mod notification_visibility;
pub mod notify;
pub mod page;
pub mod pins;
pub mod presence;
pub mod processor;
pub mod publisher;
pub mod review;
pub mod scheduled;
pub mod search;
pub mod search_view;
pub mod site_integration;
pub mod summary_email;
pub mod thread_view;
pub mod threads;
pub mod transcript;
pub mod view;
pub mod web_hooks;

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::guardian::{Guardian, auto_groups};
use crate::site_settings::{SettingError, SiteSettings};
use crate::{AppError, Unsupported};

/// `enabled_site_setting :chat_enabled`
pub fn enabled(settings: &SiteSettings) -> Result<bool, SettingError> {
    Ok(settings.get("chat_enabled")?.truthy())
}

/// `Chat.anonymous_public_channel_access_allowed?`: public channels on and
/// anonymous users among chat_allowed_groups, which lets anonymous
/// visitors read the public channels.
pub fn anonymous_public_channel_access_allowed(
    settings: &SiteSettings,
) -> Result<bool, SettingError> {
    Ok(settings.get("enable_public_channels")?.truthy()
        && settings
            .group_ids("chat_allowed_groups")?
            .contains(&auto_groups::ANONYMOUS_USERS))
}

/// `Chat.message_bus_allowed_group_ids`: chat_allowed_groups without
/// anonymous users, everyone and logged in users as trust level 0.
pub fn message_bus_allowed_group_ids(settings: &SiteSettings) -> Result<Vec<i32>, SettingError> {
    let mut ids: Vec<i32> = Vec::new();
    for id in settings.group_ids("chat_allowed_groups")? {
        if id == auto_groups::ANONYMOUS_USERS {
            continue;
        }
        let id = if id == auto_groups::EVERYONE || id == auto_groups::LOGGED_IN_USERS {
            auto_groups::TRUST_LEVEL_0
        } else {
            id
        } as i32;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// `Guardian#can_chat?`: members of chat_allowed_groups, and bots. A
/// user in anonymous mode chats as their master account; not ported.
pub async fn can_chat(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<bool, AppError> {
    let Some(user_id) = guardian.user_id() else {
        return Ok(false);
    };
    if user_id <= 0 {
        return Ok(true);
    }
    let shadow: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM anonymous_users WHERE user_id = $1)")
            .bind(user_id)
            .fetch_one(&mut *conn)
            .await?;
    if shadow {
        return Err(Unsupported("chat in anonymous mode").into());
    }
    Ok(guardian.in_setting_groups(settings, "chat_allowed_groups")?)
}

/// `Guardian#can_direct_message?`
pub fn can_direct_message(
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<bool, SettingError> {
    guardian.in_setting_groups(settings, "direct_message_enabled_groups")
}

/// `Category.scoped_to_permissions(guardian, permissions)` as a condition
/// on `categories`, the ids written in.
pub(crate) fn categories_scoped_to(guardian: &Guardian, permissions: &str) -> String {
    match guardian.user() {
        _ if guardian.is_admin() => "TRUE".to_string(),
        None => "1 = 0".to_string(),
        Some(user) => format!(
            "(({staged} AND LENGTH(COALESCE(categories.email_in, '')) > 0 AND categories.email_in_allow_strangers) \
              OR (NOT categories.read_restricted AND categories.id NOT IN (SELECT category_id FROM category_groups)) \
              OR categories.id IN (SELECT category_id FROM category_groups \
                 WHERE permission_type IN ({permissions}) \
                   AND (group_id IN (0, 5) OR group_id IN (SELECT group_id FROM group_users WHERE user_id = {id}))))",
            staged = user.staged,
            id = user.id,
        ),
    }
}

/// `ChannelFetcher.generate_allowed_channel_ids_sql`: the ids of the
/// category channels whose category the viewer may post in, and (unless
/// excluded) the direct message channels they are in (those through
/// Chat::Channel, so not trashed; the category channels come through a
/// join, trashed or not). An anonymous viewer, while
/// `Chat.anonymous_public_channel_access_allowed?`, gets those of
/// `Category.secured`: the categories that aren't read restricted.
pub fn allowed_channel_ids_sql(
    settings: &SiteSettings,
    guardian: &Guardian,
    exclude_dm_channels: bool,
) -> Result<String, AppError> {
    let categories =
        if guardian.is_anonymous() && anonymous_public_channel_access_allowed(settings)? {
            "NOT categories.read_restricted".to_string()
        } else {
            // POST_CREATION_PERMISSIONS: full (1) and create_post (2).
            categories_scoped_to(guardian, "1, 2")
        };
    let mut sql = format!(
        "SELECT chat_channels.id FROM categories \
         INNER JOIN chat_channels ON chat_channels.chatable_id = categories.id \
           AND chat_channels.chatable_type = 'Category' \
         WHERE {categories}"
    );
    if let (false, Some(user_id)) = (exclude_dm_channels, guardian.user_id()) {
        sql.push_str(&format!(
            " UNION SELECT chat_channels.id FROM chat_channels \
               INNER JOIN direct_message_channels ON direct_message_channels.id = chat_channels.chatable_id \
                 AND chat_channels.chatable_type = 'DirectMessage' \
               INNER JOIN direct_message_users \
                 ON direct_message_users.direct_message_channel_id = direct_message_channels.id \
               WHERE chat_channels.deleted_at IS NULL AND direct_message_users.user_id = {user_id}"
        ));
    }
    Ok(sql)
}

/// `has_joinable_public_channels`: an open public channel the viewer may
/// join and doesn't follow (ChannelFetcher.secured_public_channel_search).
pub async fn has_joinable_public_channels(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<bool, AppError> {
    if !settings.get("enable_public_channels")?.truthy() {
        return Ok(false);
    }
    let allowed = allowed_channel_ids_sql(settings, guardian, true)?;
    let user_id = guardian.user_id().unwrap_or(0);
    // Chat::Channel.public_channel_chatable_types: Category; status open (0).
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM chat_channels \
         LEFT JOIN categories ON categories.id = chat_channels.chatable_id \
           AND chat_channels.chatable_type = 'Category' \
         WHERE chat_channels.deleted_at IS NULL AND chat_channels.chatable_type = 'Category' \
           AND chat_channels.id IN ({allowed}) AND chat_channels.status = 0 \
           AND chat_channels.id NOT IN (SELECT chat_channel_id FROM user_chat_channel_memberships uccm \
             WHERE uccm.chat_channel_id = chat_channels.id AND following IS TRUE AND user_id = $1))"
    );
    Ok(sqlx::query_scalar(&sql)
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await?)
}

/// The chat columns of user_options.
#[derive(sqlx::FromRow)]
pub(crate) struct ChatOptions {
    pub(crate) chat_enabled: bool,
    pub(crate) chat_sound: Option<String>,
    pub(crate) ignore_channel_wide_mention: Option<bool>,
    pub(crate) show_thread_title_prompts: bool,
    pub(crate) chat_announce_new_messages: bool,
    pub(crate) chat_channel_list_filter: i32,
    pub(crate) chat_channel_list_sort: i32,
    pub(crate) chat_channel_list_sort_starred: i32,
    pub(crate) chat_channel_list_sort_dms: i32,
    pub(crate) chat_channel_list_filter_starred: i32,
    pub(crate) chat_channel_list_filter_dms: i32,
    pub(crate) chat_new_message_sound: bool,
    pub(crate) chat_email_frequency: i32,
    pub(crate) chat_header_indicator_preference: i32,
    pub(crate) chat_separate_sidebar_mode: i32,
    pub(crate) send_shortcut: i32,
    pub(crate) chat_quick_reaction_type: i32,
    pub(crate) chat_quick_reactions_custom: Option<String>,
    pub(crate) dismissed_channel_retention_reminder: Option<bool>,
    pub(crate) dismissed_dm_retention_reminder: Option<bool>,
}

pub(crate) async fn options(
    conn: &mut PgConnection,
    user_id: i32,
) -> Result<Option<ChatOptions>, sqlx::Error> {
    sqlx::query_as(
        "SELECT chat_enabled, chat_sound, ignore_channel_wide_mention, show_thread_title_prompts, \
                chat_announce_new_messages, chat_channel_list_filter, chat_channel_list_sort, \
                chat_channel_list_sort_starred, chat_channel_list_sort_dms, chat_channel_list_filter_starred, \
                chat_channel_list_filter_dms, chat_new_message_sound, chat_email_frequency, \
                chat_header_indicator_preference, chat_separate_sidebar_mode, send_shortcut, \
                chat_quick_reaction_type, chat_quick_reactions_custom, dismissed_channel_retention_reminder, \
                dismissed_dm_retention_reminder \
         FROM user_options WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(conn)
    .await
}

/// The enums of Chat::UserOptionExtension (and core's send_shortcut), by
/// stored value.
fn enum_name(names: &[&'static str], value: i32) -> Value {
    names
        .get(usize::try_from(value).unwrap_or(usize::MAX))
        .map(|n| json!(n))
        .unwrap_or(Value::Null)
}
pub(crate) const LIST_FILTERS: [&str; 4] = ["all", "active", "unread", "mentions"];
pub(crate) const LIST_SORTS: [&str; 3] = ["alphabetical", "recent_activity", "priority"];
const EMAIL_FREQUENCIES: [&str; 2] = ["never", "when_away"];
pub(crate) const HEADER_INDICATORS: [&str; 4] =
    ["all_new", "dm_and_mentions", "never", "only_mentions"];
pub(crate) const SIDEBAR_MODES: [&str; 4] = ["default", "never", "always", "fullscreen"];
pub(crate) const SEND_SHORTCUTS: [&str; 2] = ["enter", "meta_enter"];
const QUICK_REACTION_TYPES: [&str; 2] = ["frequent", "custom"];

/// The keys chat adds to UserOptionSerializer, in their order.
pub async fn user_option_keys(
    conn: &mut PgConnection,
    user_id: i32,
    out: &mut Map<String, Value>,
) -> Result<(), AppError> {
    let Some(o) = options(conn, user_id).await? else {
        return Ok(());
    };
    out.insert("chat_enabled".into(), json!(o.chat_enabled));
    if let Some(sound) = o.chat_sound.filter(|s| !s.trim().is_empty()) {
        out.insert("chat_sound".into(), json!(sound));
    }
    out.insert(
        "ignore_channel_wide_mention".into(),
        json!(o.ignore_channel_wide_mention),
    );
    out.insert(
        "show_thread_title_prompts".into(),
        json!(o.show_thread_title_prompts),
    );
    out.insert(
        "chat_announce_new_messages".into(),
        json!(o.chat_announce_new_messages),
    );
    for (key, value, names) in [
        (
            "chat_channel_list_filter",
            o.chat_channel_list_filter,
            &LIST_FILTERS[..],
        ),
        (
            "chat_channel_list_sort",
            o.chat_channel_list_sort,
            &LIST_SORTS[..],
        ),
        (
            "chat_channel_list_sort_starred",
            o.chat_channel_list_sort_starred,
            &LIST_SORTS[..],
        ),
        (
            "chat_channel_list_sort_dms",
            o.chat_channel_list_sort_dms,
            &LIST_SORTS[..],
        ),
        (
            "chat_channel_list_filter_starred",
            o.chat_channel_list_filter_starred,
            &LIST_FILTERS[..],
        ),
        (
            "chat_channel_list_filter_dms",
            o.chat_channel_list_filter_dms,
            &LIST_FILTERS[..],
        ),
    ] {
        out.insert(key.into(), enum_name(names, value));
    }
    out.insert(
        "chat_new_message_sound".into(),
        json!(o.chat_new_message_sound),
    );
    out.insert(
        "chat_email_frequency".into(),
        enum_name(&EMAIL_FREQUENCIES, o.chat_email_frequency),
    );
    out.insert(
        "chat_header_indicator_preference".into(),
        enum_name(&HEADER_INDICATORS, o.chat_header_indicator_preference),
    );
    out.insert(
        "chat_separate_sidebar_mode".into(),
        enum_name(&SIDEBAR_MODES, o.chat_separate_sidebar_mode),
    );
    out.insert(
        "chat_send_shortcut".into(),
        enum_name(&SEND_SHORTCUTS, o.send_shortcut),
    );
    out.insert(
        "chat_quick_reaction_type".into(),
        enum_name(&QUICK_REACTION_TYPES, o.chat_quick_reaction_type),
    );
    out.insert(
        "chat_quick_reactions_custom".into(),
        json!(o.chat_quick_reactions_custom),
    );
    Ok(())
}

/// The keys chat adds to CurrentUserOptionSerializer, in their order.
pub async fn current_user_option_keys(
    conn: &mut PgConnection,
    user_id: i32,
    out: &mut Map<String, Value>,
) -> Result<(), AppError> {
    let Some(o) = options(conn, user_id).await? else {
        return Ok(());
    };
    out.insert(
        "show_thread_title_prompts".into(),
        json!(o.show_thread_title_prompts),
    );
    for (key, value, names) in [
        (
            "chat_channel_list_filter",
            o.chat_channel_list_filter,
            &LIST_FILTERS[..],
        ),
        (
            "chat_channel_list_sort",
            o.chat_channel_list_sort,
            &LIST_SORTS[..],
        ),
        (
            "chat_channel_list_sort_starred",
            o.chat_channel_list_sort_starred,
            &LIST_SORTS[..],
        ),
        (
            "chat_channel_list_sort_dms",
            o.chat_channel_list_sort_dms,
            &LIST_SORTS[..],
        ),
        (
            "chat_channel_list_filter_starred",
            o.chat_channel_list_filter_starred,
            &LIST_FILTERS[..],
        ),
        (
            "chat_channel_list_filter_dms",
            o.chat_channel_list_filter_dms,
            &LIST_FILTERS[..],
        ),
    ] {
        out.insert(key.into(), enum_name(names, value));
    }
    out.insert(
        "chat_announce_new_messages".into(),
        json!(o.chat_announce_new_messages),
    );
    out.insert(
        "chat_new_message_sound".into(),
        json!(o.chat_new_message_sound),
    );
    out.insert(
        "chat_header_indicator_preference".into(),
        enum_name(&HEADER_INDICATORS, o.chat_header_indicator_preference),
    );
    out.insert(
        "chat_separate_sidebar_mode".into(),
        enum_name(&SIDEBAR_MODES, o.chat_separate_sidebar_mode),
    );
    out.insert(
        "chat_send_shortcut".into(),
        enum_name(&SEND_SHORTCUTS, o.send_shortcut),
    );
    out.insert(
        "chat_quick_reaction_type".into(),
        enum_name(&QUICK_REACTION_TYPES, o.chat_quick_reaction_type),
    );
    out.insert(
        "chat_quick_reactions_custom".into(),
        json!(o.chat_quick_reactions_custom),
    );
    Ok(())
}

/// The keys chat adds to CurrentUserSerializer, in their order.
pub async fn current_user_keys(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    out: &mut Map<String, Value>,
) -> Result<(), AppError> {
    let Some(user) = guardian.user() else {
        return Ok(());
    };
    let user_id = user.id;
    let staff = user.admin || user.moderator;
    let o = options(&mut *conn, user_id).await?;
    let can_chat = enabled(settings)? && can_chat(&mut *conn, settings, guardian).await?;
    let has_chat_enabled = can_chat && o.as_ref().is_some_and(|o| o.chat_enabled);
    if can_chat {
        out.insert("can_chat".into(), json!(true));
    }
    if has_chat_enabled && can_direct_message(settings, guardian)? {
        out.insert("can_direct_message".into(), json!(true));
    }
    if has_chat_enabled {
        out.insert("has_chat_enabled".into(), json!(true));
        if let Some(sound) = o
            .as_ref()
            .and_then(|o| o.chat_sound.clone())
            .filter(|s| !s.is_empty())
        {
            out.insert("chat_sound".into(), json!(sound));
        }
        if staff
            && !o
                .as_ref()
                .and_then(|o| o.dismissed_channel_retention_reminder)
                .unwrap_or(false)
            && settings.get("chat_channel_retention_days")?.to_i() != 0
        {
            out.insert("needs_channel_retention_reminder".into(), json!(true));
        }
        if !o
            .as_ref()
            .and_then(|o| o.dismissed_dm_retention_reminder)
            .unwrap_or(false)
            && settings.get("chat_dm_retention_days")?.to_i() != 0
        {
            out.insert("needs_dm_retention_reminder".into(), json!(true));
        }
    }
    out.insert(
        "has_joinable_public_channels".into(),
        json!(has_joinable_public_channels(&mut *conn, settings, guardian).await?),
    );
    if has_chat_enabled {
        let drafts: Vec<(i64, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT chat_channel_id::bigint, data, thread_id::bigint FROM chat_drafts \
             WHERE user_id = $1 ORDER BY updated_at DESC LIMIT 20",
        )
        .bind(user_id)
        .fetch_all(&mut *conn)
        .await?;
        out.insert(
            "chat_drafts".into(),
            json!(
                drafts
                    .into_iter()
                    .map(|(channel_id, data, thread_id)| json!({
                        "channel_id": channel_id,
                        "data": data,
                        "thread_id": thread_id,
                    }))
                    .collect::<Vec<_>>()
            ),
        );
    }
    Ok(())
}

/// `can_chat_user` on UserCardSerializer and HiddenProfileSerializer:
/// whether the viewer may start a direct message with the user.
pub async fn can_chat_user(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    target_id: i32,
) -> Result<bool, AppError> {
    if !enabled(settings)? {
        return Ok(false);
    }
    let Some(viewer_id) = guardian.user_id() else {
        return Ok(false);
    };
    let enabled_for = |id: i32| {
        sqlx::query_scalar::<_, Option<bool>>(
            "SELECT chat_enabled FROM user_options WHERE user_id = $1",
        )
        .bind(id)
    };
    let viewer_on = enabled_for(viewer_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten()
        .unwrap_or(false);
    let target_on = enabled_for(target_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten()
        .unwrap_or(false);
    if !viewer_on || !target_on {
        return Ok(false);
    }
    if !can_direct_message(settings, guardian)? {
        return Ok(false);
    }
    // Guardian.new(object).can_chat?
    let Some(target) = crate::session::current::SessionUser::load(&mut *conn, target_id).await?
    else {
        return Ok(false);
    };
    let target_guardian = Guardian::for_user(&mut *conn, &target).await?;
    if !can_chat(&mut *conn, settings, &target_guardian).await? {
        return Ok(false);
    }
    // recipient_allows_direct_messages?
    if guardian.is_staff() {
        return Ok(true);
    }
    let (allows, suspended): (bool, bool) = sqlx::query_as(
        "SELECT COALESCE(uo.allow_private_messages, TRUE), \
                COALESCE(u.suspended_till > now(), FALSE) \
         FROM users u LEFT JOIN user_options uo ON uo.user_id = u.id WHERE u.id = $1",
    )
    .bind(target_id)
    .fetch_one(&mut *conn)
    .await?;
    if !allows || suspended {
        return Ok(false);
    }
    let screener = crate::user_comm_screener::UserCommScreener::new(
        &mut *conn,
        crate::user_comm_screener::Actor {
            id: viewer_id,
            staff: false,
        },
        &[target_id],
    )
    .await?;
    Ok(!screener.disallowing_pms_from_actor(target_id)?)
}

/// The chat service's `userCanDirectMessage`: `userCanChat` (the plugin
/// on, and has_chat_enabled) and `can_direct_message`.
pub async fn user_can_direct_message(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<bool, AppError> {
    let Some(user_id) = guardian.user_id() else {
        return Ok(false);
    };
    if !enabled(settings)? || !can_chat(&mut *conn, settings, guardian).await? {
        return Ok(false);
    }
    let chat_enabled = options(&mut *conn, user_id)
        .await?
        .is_some_and(|o| o.chat_enabled);
    Ok(chat_enabled && can_direct_message(settings, guardian)?)
}

/// Chat's `register_upload_in_use`: an upload a live message or a draft
/// names (by sha1 or its base62 form), or a message's hotlinked media.
pub async fn upload_in_use(
    conn: &mut PgConnection,
    upload_id: i32,
    sha1: &str,
) -> Result<bool, AppError> {
    let base62 = crate::pretty_text::helpers::base62_sha1(sha1).unwrap_or_default();
    let like = |s: &str| {
        format!(
            "%{}%",
            s.replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        )
    };
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM chat_messages WHERE deleted_at IS NULL \
                          AND (message LIKE $1 OR message LIKE $2)) \
             OR EXISTS (SELECT 1 FROM chat_drafts WHERE data LIKE $1 OR data LIKE $2) \
             OR EXISTS (SELECT 1 FROM chat_message_hotlinked_media WHERE upload_id = $3)",
    )
    .bind(like(sha1))
    .bind(like(&base62))
    .bind(upload_id)
    .fetch_one(conn)
    .await?)
}
