//! Discourse's bundled plugins, ported as Rust in the binary (PLUGINS.md,
//! decision 6), each on when its enabled setting is. Third-party plugins
//! are a separate, sandboxed runtime (the Luau spike, branch
//! spike/plugin-runtime) over the same phases.
//!
//! A plugin changes what core computes only at the lifecycle phases of
//! core's pipelines (PLUGINS.md, "Rewriting core values"), never by
//! reaching into core's internals. The topic list's, with the serializer
//! (topic_list.rs) running them in order:
//!
//! - after load (`TopicListSerializer::prefetch`): what the plugins need
//!   for the page, users to load as well among it;
//! - before serialize: each topic's poster inputs (`PosterInputs`),
//!   rewritten before the posters are built from them;
//! - after serialize: the keys plugins add to each topic.
//!
//! Core's events (DiscourseEvent) reach the plugins listening through the
//! functions here, called where Rails triggers them.

pub mod affiliate;
pub mod ai;
pub mod apple;
pub mod assign;
pub mod auth_providers;
pub mod cakeday;
pub mod captcha;
pub mod chat;
pub mod checklist;
pub mod documentation;
pub mod footnote;
pub mod gamification;
pub mod graphviz;
pub mod lazy_videos;
pub mod live;
pub mod local_dates;
pub mod login_with_amazon;
pub mod lti;
pub mod math;
pub mod microsoft_auth;
pub mod narrative_bot;
pub mod oauth2_basic;
pub mod openid_connect;
pub mod policy;
pub mod poll;
pub mod post_voting;
pub mod presence;
pub mod reactions;
pub mod solved;
pub mod styleguide;
pub mod templates;
pub mod topic_voting;
pub mod user_notes;
pub mod workflows;

use std::collections::HashMap;

use crate::site_settings::{SettingError, SiteSettings};

#[derive(Debug)]
pub enum PluginError {
    Db(sqlx::Error),
    Setting(SettingError),
    Unsupported(crate::Unsupported),
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PluginError::Db(e) => write!(f, "plugin: {e}"),
            PluginError::Setting(e) => e.fmt(f),
            PluginError::Unsupported(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for PluginError {}

impl From<sqlx::Error> for PluginError {
    fn from(e: sqlx::Error) -> Self {
        PluginError::Db(e)
    }
}

impl From<SettingError> for PluginError {
    fn from(e: SettingError) -> Self {
        PluginError::Setting(e)
    }
}

impl From<crate::avatar::AvatarError> for PluginError {
    fn from(e: crate::avatar::AvatarError) -> Self {
        use crate::avatar::AvatarError;
        use crate::url::UrlError;
        match e {
            AvatarError::Setting(e) | AvatarError::Url(UrlError::Setting(e)) => {
                PluginError::Setting(e)
            }
            AvatarError::Unsupported(e) => PluginError::Unsupported(e),
        }
    }
}

impl From<crate::guardian::GuardianError> for PluginError {
    fn from(e: crate::guardian::GuardianError) -> Self {
        match e {
            crate::guardian::GuardianError::Db(e) => PluginError::Db(e),
            crate::guardian::GuardianError::Setting(e) => PluginError::Setting(e),
            crate::guardian::GuardianError::Unsupported(e) => PluginError::Unsupported(e),
        }
    }
}

/// A topic's poster inputs (TopicPostersSummary's `user_ids`,
/// `descriptions_by_id` and `last_poster_is_topic_creator?`), the values
/// plugins rewrite before core builds the posters.
/// Serialized for third-party plugins (src/plugin_wasm.rs) as their
/// before serialize payload.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PosterInputs {
    pub user_ids: Vec<Option<i32>>,
    pub descriptions: HashMap<i32, Vec<String>>,
    pub last_poster_stays: bool,
}

/// The topic list's after-load data, every plugin's, for one page.
#[derive(Debug, Default)]
pub struct TopicListData {
    pub solved: Option<solved::TopicListData>,
    pub topic_voting: Option<topic_voting::TopicListData>,
    pub assign: Option<assign::keys::ListData>,
}

impl TopicListData {
    /// Users the plugins ask to be loaded with the page
    /// (`topic_list_preload_user_ids`).
    pub fn user_ids(&self) -> Vec<i32> {
        let mut ids = Vec::new();
        if let Some(solved) = &self.solved {
            ids.extend(solved.answerers.values().flatten());
        }
        ids
    }
}

/// After load: each enabled plugin's data for the page. `replaced` are
/// the bundled plugins a third-party one (src/plugin_wasm.rs) took over.
pub async fn topic_list_after_load(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    topic_ids: &[i32],
    user_id: Option<i32>,
    replaced: &[String],
) -> Result<TopicListData, PluginError> {
    let mut data = TopicListData::default();
    let solved = solved::enabled(settings)? && !replaced.iter().any(|p| p == "discourse-solved");
    if !topic_ids.is_empty() && solved {
        data.solved = Some(solved::TopicListData::load(conn, topic_ids).await?);
    }
    if !topic_ids.is_empty() && topic_voting::enabled(settings)? {
        data.topic_voting =
            Some(topic_voting::TopicListData::load(conn, topic_ids, user_id).await?);
    }
    Ok(data)
}

/// Before serialize: a topic's poster inputs, rewritten by each plugin.
pub fn topic_list_before_serialize(
    data: &TopicListData,
    i18n: &crate::i18n::I18n,
    topic_id: i32,
    last_post_user_id: i32,
    inputs: &mut PosterInputs,
) {
    if let Some(solved) = &data.solved {
        solved.rewrite_posters(i18n, topic_id, last_post_user_id, inputs);
    }
}

/// A plugin's scope on the posts a topic view streams
/// (`TopicView.apply_custom_default_scope`): a condition over `posts`,
/// and an order replacing `sort_order`.
#[derive(Debug, Clone)]
pub struct PostScope {
    pub condition: &'static str,
    pub order: Option<PostOrder>,
}

/// A topic view's post order and its reverse (ActiveRecord's
/// `reverse_order`).
#[derive(Debug, Clone)]
pub struct PostOrder {
    pub asc: &'static str,
    pub desc: &'static str,
}

/// The topic view's before query phase: the scope a plugin puts on the
/// topic's posts, given the view's `filter`. None when the view loads
/// posts by id, which the plugins' scopes leave alone.
pub async fn topic_view_post_scope(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    topic: &crate::topic_guardian::TopicCtx,
    filter: Option<&str>,
    by_post_ids: bool,
) -> Result<Option<PostScope>, PluginError> {
    if by_post_ids {
        return Ok(None);
    }
    if post_voting::is_post_voting(
        conn,
        settings,
        topic.id,
        &topic.archetype,
        topic.subtype.as_deref(),
    )
    .await?
    {
        return Ok(Some(post_voting::topic_view_scope(
            filter == Some(post_voting::ACTIVITY_FILTER),
        )));
    }
    Ok(None)
}

/// DiscourseEvent `:topic_status_updated` (TopicStatusUpdater, when the
/// status changed), to the enabled plugins listening.
pub async fn topic_status_updated(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    topic_id: i32,
    status: &str,
    enabled: bool,
) -> Result<(), PluginError> {
    if topic_voting::enabled(settings)? {
        topic_voting::lifecycle::topic_status_updated(conn, topic_id, status, enabled).await?;
    }
    // documentation: a listed or unlisted topic's auto-indexed links.
    if status == "visible" {
        let category_id: Option<i32> =
            sqlx::query_scalar("SELECT category_id FROM topics WHERE id = $1")
                .bind(topic_id)
                .fetch_optional(&mut *conn)
                .await?
                .flatten();
        let result = if enabled {
            documentation::auto_index::topic_added(
                conn,
                settings,
                i64::from(topic_id),
                category_id.map(i64::from),
            )
            .await
        } else {
            documentation::auto_index::topic_removed(conn, settings, i64::from(topic_id)).await
        };
        result?;
    }
    Ok(())
}

/// DiscourseEvent `:post_edited` from a revision whose topic diff has
/// `category_id`.
pub async fn topic_category_revised(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    topic_id: i32,
) -> Result<(), PluginError> {
    if topic_voting::enabled(settings)? {
        topic_voting::lifecycle::topic_category_changed(conn, topic_id).await?;
    }
    Ok(())
}

/// DiscourseEvent `:post_edited`, to the documentation plugin: whether the
/// post's cooked changed, and the topic diff's category_id change.
pub async fn post_edited(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    topic_id: i32,
    post_number: i32,
    cooked_changed: bool,
    topic_diff: &[(&str, [serde_json::Value; 2])],
) -> Result<(), crate::AppError> {
    let category_change = topic_diff
        .iter()
        .find(|(k, _)| *k == "category_id")
        .map(|(_, [old, new])| (old.as_i64(), new.as_i64()));
    documentation::refresh::post_edited(
        conn,
        settings,
        i64::from(topic_id),
        post_number,
        cooked_changed,
        category_change,
    )
    .await
}

/// DiscourseEvent `:topic_trashed` (Topic#trash! on a topic not yet
/// trashed).
pub async fn topic_trashed(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    topic_id: i32,
    closed: bool,
    archived: bool,
) -> Result<(), PluginError> {
    if topic_voting::enabled(settings)? {
        topic_voting::lifecycle::topic_trashed(conn, topic_id, closed, archived).await?;
    }
    Ok(())
}

/// ComposerMessagesFinder's checks the plugins add (`add_to_class(
/// :composer_messages_finder, :check_*)`), after core's and in the order
/// the plugins load; each checks its own enabled setting, as Rails runs
/// every `check_` method. discourse-solved's check_topic_is_solved.
pub async fn composer_messages(
    conn: &mut sqlx::PgConnection,
    finder: &crate::composer::messages::Finder<'_>,
) -> Result<Option<serde_json::Value>, crate::AppError> {
    solved::composer_message::check_topic_is_solved(conn, finder).await
}

/// UserWarning's after_commit on create (the plugins' model callbacks):
/// discourse-user-notes' note of the warning. Nothing in the port creates
/// official warnings yet (src/flags.rs refuses them); this is where that
/// write calls once it does.
pub async fn user_warning_created(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    urls: &crate::url::Urls<'_>,
    i18n: &crate::i18n::I18n,
    warning: &user_notes::UserWarning,
) -> Result<(), crate::AppError> {
    user_notes::user_warning_created(conn, settings, urls, i18n, warning).await
}

/// Whether the unported Boards::TopicSync (`sync_topic`, `remove_topic`, run
/// on the topic events while boards_enabled) has a board to write to.
/// Boards went stable in Discourse 7d003898b28, so the plugin is on by
/// default; with no board its sync writes nothing.
pub async fn boards_to_sync(conn: &mut sqlx::PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM discourse_kanban_boards)")
        .fetch_one(conn)
        .await
}

/// UserDestroyer, before the user row goes: the rows the plugins'
/// associations on User take with it (`has_many ..., dependent:`). Rails
/// declares those when a plugin loads, so they apply whether or not the
/// plugin is enabled. Refused for the unported plugins that hold rows of
/// the user (their user_destroyed handlers and associations).
pub async fn user_destroying(
    conn: &mut sqlx::PgConnection,
    user_id: i32,
) -> Result<(), PluginError> {
    // (table, column, plugin)
    const UNPORTED: [(&str, &str, &str); 8] = [
        ("ai_api_audit_logs", "user_id", "discourse-ai"),
        ("ai_agents", "user_id", "discourse-ai"),
        (
            "discourse_post_event_invitees",
            "user_id",
            "discourse-events",
        ),
        ("discourse_post_event_hosts", "user_id", "discourse-events"),
        ("live_rooms", "creator_id", "live"),
        ("live_room_memberships", "user_id", "live"),
        ("live_co_presences", "user_id_1", "live"),
        ("live_co_presences", "user_id_2", "live"),
    ];
    for (table, column, _) in UNPORTED {
        let any: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS (SELECT 1 FROM {table} WHERE {column} = $1)"
        ))
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await?;
        if any {
            return Err(PluginError::Unsupported(crate::Unsupported(
                "deleting a user with data of unported plugins (discourse-ai, events, live)",
            )));
        }
    }
    chat::membership::user_destroying(conn, user_id).await?;
    topic_voting::lifecycle::user_destroying(conn, user_id).await?;
    poll::user_destroying(conn, user_id).await?;
    solved::shared_issue::user_destroying(conn, user_id).await?;
    gamification::user_destroying(conn, user_id).await?;
    Ok(())
}

/// UserDestroyer with `delete_posts`: the enabled plugins'
/// `user_destroyer_on_content_deletion_callbacks`. Chat's deletes the
/// user's messages in a job, post-voting's their comments and votes;
/// discourse-ai's is refused when it would act.
pub async fn user_content_deleting(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    user_id: i32,
) -> Result<(), PluginError> {
    let ai_logs: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_api_audit_logs l WHERE \
           l.post_id IN (SELECT id FROM posts WHERE user_id = $1) OR \
           l.topic_id IN (SELECT id FROM topics WHERE user_id = $1))",
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    if ai_logs {
        return Err(PluginError::Unsupported(crate::Unsupported(
            "deleting a user's discourse-ai logs",
        )));
    }
    crate::jobs::enqueue(
        conn,
        chat::membership::DELETE_USER_MESSAGES_JOB,
        serde_json::json!({ "user_id": user_id }),
    )
    .await?;
    if post_voting::enabled(settings)? {
        post_voting::lifecycle::user_content_deleting(conn, user_id).await?;
    }
    Ok(())
}

/// The bundled plugins (their plugin.rb names) the port has started, in
/// src/plugins or the markdown crate. Started is not done: a plugin is
/// done only when it has all of the reference plugin's features (ROADMAP
/// item 210). Enabling a plugin not listed here is refused
/// (crate::site_setting_update), unless the reference has it on by
/// default.
pub const STARTED: &[&str] = &[
    "chat",
    "checklist",
    "discourse-affiliate",
    "discourse-ai",
    "discourse-apple-auth",
    "discourse-assign",
    "discourse-cakeday",
    "discourse-captcha",
    "discourse-details",
    "discourse-gamification",
    "discourse-graphviz",
    "discourse-lazy-videos",
    "discourse-local-dates",
    "discourse-login-with-amazon",
    "discourse-narrative-bot",
    "discourse-lti",
    "discourse-math",
    "discourse-microsoft-auth",
    "discourse-oauth2-basic",
    "discourse-openid-connect",
    "discourse-policy",
    "discourse-post-voting",
    "discourse-presence",
    "discourse-reactions",
    "discourse-solved",
    "discourse-templates",
    "discourse-topic-voting",
    "discourse-user-notes",
    "documentation",
    "footnote",
    "poll",
    "spoiler-alert",
    "styleguide",
];

/// UsersController#create's plugin before actions, after the honeypot:
/// discourse-captcha's `check_captcha`. The locale key of the refusal
/// (`fail_with`), if one refuses.
pub async fn users_create_refusal(
    conn: &mut sqlx::PgConnection,
    state: &crate::AppState,
    settings: &SiteSettings,
    session_id: &str,
) -> Result<Option<&'static str>, crate::AppError> {
    captcha::verification_error(conn, state, settings, session_id).await
}

/// `DiscoursePluginRegistry.problem_checks`: the enabled plugins' checks,
/// which ProblemCheck.checks lists before core's.
pub fn problem_checks(
    settings: &SiteSettings,
) -> Result<Vec<&'static crate::problem_checks::Check>, crate::AppError> {
    let mut out = Vec::new();
    if ai::enabled(settings)? {
        out.extend(ai::problem_checks::PROBLEM_CHECKS.iter());
    }
    if captcha::enabled(settings)? {
        out.extend(captcha::PROBLEM_CHECKS.iter());
    }
    Ok(out)
}

/// A plugin problem check's `call`: whether it finds a problem; none for
/// an identifier no plugin registers.
pub fn problem_check(
    settings: &SiteSettings,
    identifier: &str,
) -> Result<Option<bool>, crate::AppError> {
    if captcha::PROBLEM_CHECKS
        .iter()
        .any(|c| c.identifier == identifier)
    {
        return Ok(Some(captcha::problem_check(settings, identifier)?));
    }
    Ok(None)
}

/// A plugin problem check's `targets`, for those with targets of their
/// own; none otherwise.
pub async fn problem_check_targets(
    conn: &mut sqlx::PgConnection,
    env: &crate::problem_checks::Env<'_>,
    identifier: &str,
) -> Result<Option<Vec<String>>, crate::AppError> {
    ai::problem_checks::targets(conn, env, identifier).await
}

/// A plugin problem check's `call` that reads the database: the problem's
/// details, if any; none for an identifier these checks do not know.
pub async fn problem_check_call(
    conn: &mut sqlx::PgConnection,
    env: &crate::problem_checks::Env<'_>,
    identifier: &str,
    target: &str,
) -> Result<Option<Option<crate::problem_checks::Problem>>, crate::AppError> {
    ai::problem_checks::call(conn, env, identifier, target).await
}

/// `first_admin_bootstrap` callbacks, after the site's first admin is
/// granted moderation: chat spares them its channel retention reminder.
pub async fn first_admin_bootstrapped(
    conn: &mut sqlx::PgConnection,
    defs: &crate::site_settings::Definitions,
    settings: &SiteSettings,
    user_id: i32,
) -> Result<(), crate::AppError> {
    if defs.plugin_enabled("chat", settings) {
        sqlx::query(
            "UPDATE user_options SET dismissed_channel_retention_reminder = TRUE WHERE user_id = $1",
        )
        .bind(user_id)
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// DiscourseEvent `:site_setting_changed`, after a setting's new value is
/// saved: the handlers of the plugins the port implements, each while
/// its plugin is enabled (`plugin.on`). Chat's chat_allowed_groups job
/// and the like sync on discourse_reactions_excluded_from_like are on
/// list settings, which the update refuses.
pub async fn site_setting_changed(
    conn: &mut sqlx::PgConnection,
    defs: &crate::site_settings::Definitions,
    settings: &SiteSettings,
    name: &str,
    old: &crate::site_settings::Value,
    new: &crate::site_settings::Value,
) -> Result<(), crate::AppError> {
    if defs.plugin_enabled("chat", settings) {
        // Chat::RETENTION_SETTINGS_TO_USER_OPTION_FIELDS: a new non-zero
        // retention re-shows the dismissed retention reminders.
        let field = match name {
            "chat_channel_retention_days" => Some("dismissed_channel_retention_reminder"),
            "chat_dm_retention_days" => Some("dismissed_dm_retention_reminder"),
            _ => None,
        };
        if let Some(field) = field
            && old != new
            && new.to_s() != "0"
        {
            sqlx::query(&format!(
                "UPDATE user_options SET {field} = FALSE WHERE {field} = TRUE"
            ))
            .execute(&mut *conn)
            .await?;
        }
    }
    // discourse-reactions: the like sync debounced to five minutes from
    // now, while it is enabled.
    if matches!(
        name,
        "discourse_reactions_excluded_from_like" | "discourse_reactions_like_sync_enabled"
    ) && reactions::enabled(settings)?
    {
        let sync_enabled = if name == "discourse_reactions_like_sync_enabled" {
            new.truthy()
        } else {
            settings
                .get("discourse_reactions_like_sync_enabled")?
                .truthy()
        };
        if sync_enabled {
            // Jobs.cancel_scheduled_job: the delayed ones.
            sqlx::query(
                "DELETE FROM discourse_rs.jobs WHERE name = $1 AND failed_at IS NULL \
                 AND locked_until IS NULL AND (delayed OR at_time)",
            )
            .bind(reactions::like_sync::JOB)
            .execute(&mut *conn)
            .await?;
            let at = crate::clock::now().naive_utc() + chrono::Duration::minutes(5);
            crate::jobs::enqueue_at(
                &mut *conn,
                at,
                reactions::like_sync::JOB,
                serde_json::json!({}),
            )
            .await?;
        }
    }
    // discourse-gamification: positions ranked anew.
    if name == "score_ranking_strategy" && gamification::enabled(settings)? {
        crate::jobs::enqueue(
            conn,
            gamification::jobs::REGENERATE_LEADERBOARD_POSITIONS,
            serde_json::json!({}),
        )
        .await?;
    }
    ai::site_setting_changed(defs, settings, name, new)?;
    Ok(())
}

/// DiscourseEvent `:user_added_to_group` (GroupManager#add, each user
/// added): chat's AutoJoinChannels for the user.
pub async fn user_added_to_group(
    conn: &mut sqlx::PgConnection,
    state: &crate::AppState,
    settings: &SiteSettings,
    user_id: i32,
) -> Result<(), crate::AppError> {
    if chat::enabled(settings)? {
        chat::auto_join::user(conn, &state.bus, state, settings, user_id).await?;
    }
    Ok(())
}

/// DiscourseEvent `:user_removed_from_group` (GroupManager#remove, each
/// user removed): chat's AutoLeaveChannels for the user.
pub async fn user_removed_from_group(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    user_id: i32,
) -> Result<(), crate::AppError> {
    if chat::enabled(settings)? {
        chat::scheduled::auto_leave_channels(
            conn,
            settings,
            "user_removed_from_group",
            Some(user_id),
        )
        .await?;
    }
    Ok(())
}

/// DiscourseEvent `:group_destroyed`: chat's AutoLeaveChannels for
/// everyone (its group_id narrows nothing).
pub async fn group_destroyed(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
) -> Result<(), crate::AppError> {
    if chat::enabled(settings)? {
        chat::scheduled::auto_leave_channels(conn, settings, "group_destroyed", None).await?;
    }
    Ok(())
}

/// The admin dashboard's plugin sections (`register_admin_dashboard_section`,
/// a filtered register: only enabled plugins'), in registration order:
/// each one whose `enabled` holds. Only discourse-solved's "support"
/// section among the bundled plugins the port runs.
pub async fn admin_dashboard_section_ids(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
) -> Result<Vec<&'static str>, crate::AppError> {
    let mut ids = Vec::new();
    if solved::dashboard::available(conn, settings).await? {
        ids.push(solved::dashboard::SECTION_ID);
    }
    Ok(ids)
}

/// A plugin section's loader (`section[:loader].call(start_date:,
/// end_date:, current_user:)`); None for an id no plugin registers.
pub async fn admin_dashboard_section(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    guardian: &crate::guardian::Guardian,
    id: &str,
    start: Option<&str>,
    end: Option<&str>,
) -> Result<Option<serde_json::Value>, crate::AppError> {
    if id != solved::dashboard::SECTION_ID || !solved::enabled(settings)? {
        return Ok(None);
    }
    let ids = solved::dashboard::stored_category_ids(conn).await?;
    solved::dashboard::build(conn, settings, guardian, start, end, &ids)
        .await
        .map(Some)
}

/// A plugin section's setting (`plugin_setting_definition`, then its
/// class's `validate` over the permitted params): None when the section
/// is unavailable or has no such setting, else the value to store or the
/// InvalidParameters key.
pub async fn admin_dashboard_section_setting(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    section_id: &str,
    key: &str,
    params: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<Result<serde_json::Value, &'static str>>, crate::AppError> {
    if section_id != solved::dashboard::SECTION_ID
        || !admin_dashboard_section_ids(conn, settings)
            .await?
            .contains(&section_id)
        || key != "categories"
    {
        return Ok(None);
    }
    solved::dashboard::validate_categories(conn, params)
        .await
        .map(Some)
}

/// A plugin section's component (`registerAdminDashboardSection`), drawn
/// from its data: None when no plugin registers one for the id (the
/// dashboard then draws nothing for it).
pub fn admin_dashboard_section_html(
    dashboard: &crate::admin::dashboard_view::Dashboard<'_>,
    id: &str,
    data: &serde_json::Value,
    error: bool,
) -> Result<Option<String>, crate::AppError> {
    // The initializer registers it while solved_enabled; the server sends
    // the section only then.
    if id != solved::dashboard::SECTION_ID {
        return Ok(None);
    }
    solved::dashboard_view::section(dashboard, data, error).map(Some)
}

/// The header actions a plugin registers on its admin pages
/// (registerPluginHeaderActionComponent): chat's Create export.
pub fn admin_plugin_actions(cx: &crate::admin::view::AdminCx, plugin_name: &str) -> String {
    match plugin_name {
        chat::admin_view::PLUGIN_ID => chat::admin_view::header_actions(cx),
        _ => String::new(),
    }
}

/// A plugin's configuration nav (`addAdminPluginConfigurationNav`) as its
/// settings page's tabs; None for a plugin whose own admin pages the port
/// doesn't draw.
pub fn admin_config_nav(cx: &crate::admin::view::AdminCx, plugin_id: &str) -> Option<String> {
    match plugin_id {
        "discourse-gamification" => Some(gamification::admin_view::config_nav(cx, false)),
        chat::admin_view::PLUGIN_ID => Some(chat::admin_view::config_nav(cx, false)),
        _ => None,
    }
}

/// The related items component of a report's plugin renderer
/// (`registerAdminReportRelatedItemsRenderer`), drawn after the related
/// users: discourse-solved's solved topics for accepted_solutions.
pub fn admin_report_related_items_html(
    cx: &crate::admin::view::AdminCx,
    list: &crate::topic_list_view::ListContext,
    report_type: &str,
    report: &serde_json::Value,
    start: &str,
    end: &str,
) -> String {
    if report_type == solved::report_view::REPORT {
        return solved::report_view::related_items(cx, list, report, start, end);
    }
    String::new()
}
