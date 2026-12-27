//! Port of `Notification::Feed` (eed278d3901, 9bc23cb71a5, ee3689b8566,
//! 0f4e42181ae): the one visibility query that lists, counts and emails a
//! user's notifications. A notification shows when every rule holds for
//! the user (and for the admin viewing another user's list): its topic
//! and post are visible, a reviewable mention's reviewable is in the
//! review queue, a group inbox summary names a group the user is in, a
//! bookmark reminder's bookmarkable is visible, a badge grant's badge is
//! enabled, likes aren't turned off, and the plugins' registered rules
//! (chat's channels and threads, live's rooms) allow it.

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::AppError;
use crate::guardian::Guardian;
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;

/// `MAX_COUNTED`: each counted window reads at most this many.
pub const MAX_COUNTED: i64 = 400;
/// `User::MAX_UNREAD_NOTIFICATIONS`
pub const MAX_UNREAD_NOTIFICATIONS: i64 = 99;
/// `MAX_ID_DIGITS`
const MAX_ID_DIGITS: u32 = 18;

const MENTIONED: i32 = 1;
const PRIVATE_MESSAGE: i32 = 6;
const GRANTED_BADGE: i32 = 12;
const GROUP_MESSAGE_SUMMARY: i32 = 16;
const BOOKMARK_REMINDER: i32 = 24;
/// `Notification.like_types`
pub const LIKE_TYPES: &[i32] = &[5, 19, 25];
/// `PostAlerter::COLLAPSED_NOTIFICATION_TYPES`: replied, posted,
/// private_message, watching_category_or_tag.
const COLLAPSED_NOTIFICATION_TYPES: &[i32] = &[2, 9, 6, 36];

/// `Feed.data_id(key)`: the id the data names under `key`, NULL unless it
/// is all digits (so a malformed one never raises).
pub fn data_id(key: &str) -> String {
    format!(
        "substring(notifications.data::jsonb->>'{key}' FROM '^[0-9]{{1,{MAX_ID_DIGITS}}}$')::bigint"
    )
}

/// `Feed.exists(relation)`: EXISTS over a `SELECT 1 ...`, behind an
/// OFFSET 0 optimization fence.
pub fn exists(select_one: &str) -> String {
    format!("EXISTS ({select_one} OFFSET 0)")
}

fn ids(types: &[i32]) -> String {
    types
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// `unless_type(types, condition)`
fn unless_type(types: &[i32], condition: &str) -> String {
    format!(
        "(notifications.notification_type NOT IN ({}) OR {condition})",
        ids(types)
    )
}

/// `READ_STATES`: read or unread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Read,
    Unread,
}

impl State {
    /// `READ_STATES.keys.find { |name| name.to_s == params[:filter] }`
    pub fn from_param(filter: Option<&str>) -> Option<State> {
        match filter {
            Some("read") => Some(State::Read),
            Some("unread") => Some(State::Unread),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            State::Read => "read",
            State::Unread => "unread",
        }
    }
}

/// One row of `counted_rows`.
#[derive(Debug, Clone, sqlx::FromRow)]
struct CountRow {
    notification_type: i32,
    high_priority: bool,
    read: bool,
    unseen: bool,
    count: i64,
    newest_id: i64,
}

/// `Feed::Counts`: the counts over the two windows (unread high priority,
/// and the rest) of at most MAX_COUNTED visible notifications each.
#[derive(Debug, Clone, Default)]
pub struct Counts {
    rows: Vec<CountRow>,
}

impl Counts {
    fn unread(&self) -> impl Iterator<Item = &CountRow> {
        self.rows.iter().filter(|r| !r.read)
    }

    fn sum(&self, keep: impl Fn(&CountRow) -> bool) -> i64 {
        self.unread().filter(|r| keep(r)).map(|r| r.count).sum()
    }

    /// `full?`: a window that reached MAX_COUNTED.
    fn full(&self) -> bool {
        let (high, rest): (Vec<&CountRow>, Vec<&CountRow>) =
            self.rows.iter().partition(|r| r.high_priority && !r.read);
        [high, rest]
            .iter()
            .any(|w| w.iter().map(|r| r.count).sum::<i64>() >= MAX_COUNTED)
    }

    /// `types`: the counted types, in the order counted; None when a window
    /// is full and they may not be all.
    fn types(&self) -> Option<Vec<i32>> {
        if self.full() {
            return None;
        }
        let mut out: Vec<i32> = Vec::new();
        for r in &self.rows {
            if !out.contains(&r.notification_type) {
                out.push(r.notification_type);
            }
        }
        Some(out)
    }

    /// `newest_id`
    pub fn newest_id(&self) -> Option<i64> {
        self.rows.iter().map(|r| r.newest_id).max()
    }

    /// `grouped`: unread counts by type (`grouped_unread_notifications`).
    pub fn grouped(&self) -> Map<String, Value> {
        let mut out: Vec<(i32, i64)> = Vec::new();
        for r in self.unread() {
            match out.iter_mut().find(|(t, _)| *t == r.notification_type) {
                Some((_, c)) => *c += r.count,
                None => out.push((r.notification_type, r.count)),
            }
        }
        out.into_iter()
            .map(|(t, c)| (t.to_string(), json!(c)))
            .collect()
    }

    /// `high_priority`: unread high priority ones.
    pub fn high_priority(&self) -> i64 {
        self.sum(|r| r.high_priority)
    }

    /// `unseen(except_type:)`: unread past the last seen, at most
    /// MAX_UNREAD_NOTIFICATIONS.
    pub fn unseen(&self, except_type: Option<i32>) -> i64 {
        self.sum(|r| r.unseen && Some(r.notification_type) != except_type)
            .min(MAX_UNREAD_NOTIFICATIONS)
    }

    /// `unseen_low_priority`
    pub fn unseen_low_priority(&self) -> i64 {
        self.sum(|r| r.unseen && !r.high_priority)
            .min(MAX_UNREAD_NOTIFICATIONS)
    }

    /// `unseen_of_type(type)`
    pub fn unseen_of_type(&self, notification_type: i32) -> i64 {
        self.sum(|r| r.unseen && r.notification_type == notification_type)
    }

    /// `new_personal_messages_notifications_count`
    pub fn new_personal_messages(&self) -> i64 {
        self.unseen_of_type(PRIVATE_MESSAGE)
    }
}

/// `Notification::Feed.new(user, viewer:)`
#[derive(Debug, Clone)]
pub struct Feed {
    user_id: i32,
    visible: String,
}

impl Feed {
    /// The feed of `user`'s guardian's user, also limited to what `viewer`
    /// sees when that is someone else.
    pub async fn new(
        conn: &mut PgConnection,
        settings: &SiteSettings,
        user: &Guardian,
        viewer: Option<&Guardian>,
    ) -> Result<Feed, AppError> {
        let Some(user_id) = user.user_id() else {
            return Err(crate::Unsupported("a notification feed without a user").into());
        };
        let mut guardians = vec![user];
        if let Some(v) = viewer
            && v.user_id() != Some(user_id)
        {
            guardians.push(v);
        }
        let visible = visible(conn, settings, user_id, &guardians).await?;
        Ok(Feed { user_id, visible })
    }

    /// `user.notification_feed` for a user id; None without the user.
    pub async fn load(
        conn: &mut PgConnection,
        settings: &SiteSettings,
        user_id: i32,
    ) -> Result<Option<Feed>, AppError> {
        let Some(user) = SessionUser::load(&mut *conn, user_id).await? else {
            return Ok(None);
        };
        let guardian = Guardian::for_user(&mut *conn, &user).await?;
        Ok(Some(Feed::new(conn, settings, &guardian, None).await?))
    }

    pub fn user_id(&self) -> i32 {
        self.user_id
    }

    /// The visibility condition on `notifications`.
    pub fn visible(&self) -> &str {
        &self.visible
    }

    /// `notifications(types:, state:)`'s condition on `notifications`.
    pub fn condition(&self, types: &[i32], state: Option<State>) -> String {
        let mut sql = format!(
            "notifications.user_id = {} AND ({})",
            self.user_id, self.visible
        );
        if !types.is_empty() {
            sql.push_str(&format!(
                " AND notifications.notification_type IN ({})",
                ids(types)
            ));
        }
        match state {
            Some(State::Read) => sql.push_str(" AND notifications.read = TRUE"),
            Some(State::Unread) => sql.push_str(" AND notifications.read = FALSE"),
            None => {}
        }
        sql
    }

    /// `notifications(types:, state:).to_sql`
    pub fn notifications_sql(&self, types: &[i32], state: Option<State>) -> String {
        format!(
            "SELECT notifications.* FROM notifications WHERE {}",
            self.condition(types, state)
        )
    }

    /// `notifications(types:, state:).count`, created after `since` when
    /// given (`User#unread_notifications_of_type`).
    pub async fn count(
        &self,
        conn: &mut PgConnection,
        types: &[i32],
        state: Option<State>,
        since: Option<chrono::NaiveDateTime>,
    ) -> Result<i64, AppError> {
        Ok(sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM notifications WHERE {} \
             AND ($1::timestamp IS NULL OR notifications.created_at > $1)",
            self.condition(types, state)
        ))
        .bind(since)
        .fetch_one(conn)
        .await?)
    }

    /// `counts`
    pub async fn counts(&self, conn: &mut PgConnection) -> Result<Counts, AppError> {
        let any: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM notifications WHERE user_id = $1)")
                .bind(self.user_id)
                .fetch_one(&mut *conn)
                .await?;
        if !any {
            return Ok(Counts::default());
        }
        let seen: Option<i64> =
            sqlx::query_scalar("SELECT seen_notification_id::bigint FROM users WHERE id = $1")
                .bind(self.user_id)
                .fetch_optional(&mut *conn)
                .await?;
        let window = format!(
            "SELECT notifications.* FROM notifications WHERE {} \
             AND ((notifications.high_priority AND NOT notifications.read) = windows.unread_high_priority) \
             ORDER BY notifications.high_priority AND NOT notifications.read DESC, \
                      NOT notifications.read DESC, notifications.created_at DESC \
             LIMIT {MAX_COUNTED}",
            self.condition(&[], None)
        );
        let rows: Vec<CountRow> = sqlx::query_as(&format!(
            "SELECT notification_type, high_priority, read, id > {} AS unseen, \
                    COUNT(*) AS count, MAX(id)::bigint AS newest_id \
             FROM (VALUES (TRUE), (FALSE)) windows (unread_high_priority) \
             CROSS JOIN LATERAL ({window}) visible \
             GROUP BY 1, 2, 3, 4",
            seen.unwrap_or(0)
        ))
        .fetch_all(conn)
        .await?;
        Ok(Counts { rows })
    }

    /// `types` (`available_notification_types`): the counted types, else
    /// every type with a visible notification.
    pub async fn types(
        &self,
        conn: &mut PgConnection,
        counts: &Counts,
    ) -> Result<Vec<i32>, AppError> {
        if let Some(types) = counts.types() {
            return Ok(types);
        }
        Ok(sqlx::query_scalar(&format!(
            "SELECT types.notification_type \
             FROM (SELECT notification_type, ARRAY_AGG(id) AS ids FROM notifications \
                   WHERE notifications.user_id = {} GROUP BY notification_type) types \
             WHERE {}",
            self.user_id,
            exists(&format!(
                "SELECT 1 FROM notifications WHERE (notifications.id = ANY (types.ids)) AND ({})",
                self.visible
            ))
        ))
        .fetch_all(conn)
        .await?)
    }

    /// `User#bump_last_seen_notification!`: the seen id moves up to the
    /// newest counted notification, never back. Whether it moved.
    pub async fn bump_last_seen(&self, conn: &mut PgConnection) -> Result<bool, AppError> {
        let Some(newest) = self.counts(&mut *conn).await?.newest_id() else {
            return Ok(false);
        };
        let done = sqlx::query(
            "UPDATE users SET seen_notification_id = $2 \
             WHERE id = $1 AND COALESCE(seen_notification_id, 0) < $2",
        )
        .bind(self.user_id)
        .bind(newest)
        .execute(conn)
        .await?;
        Ok(done.rows_affected() > 0)
    }
}

/// `visible`: every guardian's topic, reviewable, group inbox and bookmark
/// rules, the plugins' registered rules, then the badge and like rules.
async fn visible(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    user_id: i32,
    guardians: &[&Guardian],
) -> Result<String, AppError> {
    let mut rules: Vec<String> = Vec::new();
    for guardian in guardians {
        rules.push(visible_topic(conn, settings, guardian).await?);
        rules.push(visible_reviewable(conn, settings, guardian).await?);
        if let Some(rule) = visible_group_inbox(settings, guardian)? {
            rules.push(rule);
        }
        rules.push(visible_bookmark(conn, settings, guardian).await?);
    }
    rules.extend(registered_rules(conn, settings, guardians).await?);
    rules.push(visible_badge(settings)?);
    if let Some(rule) = visible_like(conn, user_id).await? {
        rules.push(rule);
    }
    Ok(rules.join(" AND "))
}

/// `visible_topic`: no topic, or a live topic the guardian sees whose post
/// at the number is visible, gone, or (for a collapsed notification) one
/// it covers is visible (0f4e42181ae).
async fn visible_topic(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<String, AppError> {
    let mut topics = "topics.id = notifications.topic_id AND topics.deleted_at IS NULL".to_string();
    if let Some(clause) = guardian
        .visible_topic_clause(&mut *conn, settings, false)
        .await?
    {
        topics = format!("{topics} AND ({clause})");
    }
    let posts = "posts.topic_id = topics.id AND posts.post_number = notifications.post_number";
    let covered = format!(
        "posts.topic_id = topics.id AND posts.post_number > notifications.post_number \
         AND posts.id <= {}",
        data_id("original_post_id")
    );
    let filter = guardian.visible_posts_without_topic_check_clause(settings, "posts")?;
    let with_filter = |base: &str| match &filter {
        Some(f) => format!("SELECT 1 FROM posts WHERE ({base}) AND {f}"),
        None => format!("SELECT 1 FROM posts WHERE ({base})"),
    };
    let posts_rule = format!(
        "notifications.post_number IS NULL OR {} OR NOT {} \
         OR (notifications.notification_type IN ({}) AND {})",
        exists(&with_filter(posts)),
        exists(&format!("SELECT 1 FROM posts WHERE ({posts})")),
        ids(COLLAPSED_NOTIFICATION_TYPES),
        exists(&with_filter(&covered)),
    );
    Ok(format!(
        "(notifications.topic_id IS NULL OR {})",
        exists(&format!(
            "SELECT 1 FROM topics WHERE {topics} AND ({posts_rule})"
        ))
    ))
}

/// `can_see_review_queue?`
pub(crate) async fn can_see_review_queue(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<bool, AppError> {
    if guardian.is_staff() {
        return Ok(true);
    }
    let Some(user_id) = guardian.user_id() else {
        return Ok(false);
    };
    if !guardian.category_group_moderation_allowed(settings)? {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM reviewables \
           INNER JOIN category_moderation_groups \
             ON category_moderation_groups.category_id = reviewables.category_id \
           WHERE reviewables.category_id IN ({}) \
             AND category_moderation_groups.group_id IN \
               (SELECT group_id FROM group_users WHERE user_id = $1))",
        guardian.allowed_category_ids_sql(settings)?
    ))
    .bind(user_id)
    .fetch_one(conn)
    .await?)
}

/// `visible_reviewable`: a mention naming a reviewable shows while the
/// reviewable is in the guardian's review queue.
async fn visible_reviewable(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<String, AppError> {
    let reviewable = if can_see_review_queue(&mut *conn, settings, guardian).await? {
        let id = format!("reviewables.id = {}", data_id("reviewable_id"));
        match crate::reviewables::viewable_by(&mut *conn, settings, guardian).await? {
            Some(v) => exists(&format!(
                "SELECT 1 FROM reviewables{} WHERE ({}) AND ({id})",
                v.joins, v.clause
            )),
            None => exists(&format!("SELECT 1 FROM reviewables WHERE ({id})")),
        }
    } else {
        "FALSE".to_string()
    };
    Ok(unless_type(
        &[MENTIONED],
        &format!("NULLIF(notifications.data::jsonb->>'reviewable_id', '') IS NULL OR {reviewable}"),
    ))
}

/// `visible_group_inbox`: a group inbox summary shows while the guardian
/// is in the group (only moderators' when they can't send messages).
/// None for admins.
fn visible_group_inbox(
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<Option<String>, AppError> {
    if guardian.is_admin() {
        return Ok(None);
    }
    let user_id = guardian
        .user_id()
        .map_or_else(|| "NULL".to_string(), |id| id.to_string());
    let mut memberships = format!(
        "SELECT group_users.group_id FROM group_users WHERE group_users.user_id = {user_id}"
    );
    if !guardian.in_setting_groups(settings, "personal_message_enabled_groups")? {
        memberships.push_str(&format!(
            " AND group_users.group_id = {}",
            crate::guardian::auto_groups::MODERATORS
        ));
    }
    Ok(Some(unless_type(
        &[GROUP_MESSAGE_SUMMARY],
        &format!("{} IN ({memberships})", data_id("group_id")),
    )))
}

/// `visible_bookmark`: a bookmark reminder shows with its topic (checked
/// by visible_topic), or when a registered bookmarkable with a
/// `visible_scope` (chat's messages, data explorer's query groups) vouches
/// for what its data names.
async fn visible_bookmark(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<String, AppError> {
    let mut vouched = vec!["notifications.topic_id IS NOT NULL".to_string()];
    if crate::plugins::chat::bookmarks::registered(settings)? {
        let rule =
            crate::plugins::chat::notification_visibility::bookmark_rule(conn, settings, guardian)
                .await?;
        vouched.push(format!(
            "(notifications.data::jsonb->>'bookmarkable_type' = '{}' AND {rule})",
            crate::plugins::chat::bookmarks::POLYMORPHIC_NAME
        ));
    }
    if settings.get("data_explorer_enabled")?.truthy() {
        vouched.push(format!(
            "(notifications.data::jsonb->>'bookmarkable_type' = 'DiscourseDataExplorer::QueryGroup' AND {})",
            query_group_rule(guardian)
        ));
    }
    Ok(unless_type(&[BOOKMARK_REMINDER], &vouched.join(" OR ")))
}

/// discourse-data-explorer's `QueryGroupBookmarkable.visible_scope`: the
/// query group of a query that isn't hidden, shared with a group the
/// guardian is in (any for admins).
fn query_group_rule(guardian: &Guardian) -> String {
    let mut sql = "SELECT 1 FROM data_explorer_query_groups \
         INNER JOIN data_explorer_queries ON data_explorer_queries.id = data_explorer_query_groups.query_id \
         INNER JOIN groups ON groups.id = data_explorer_query_groups.group_id WHERE "
        .to_string();
    if !guardian.is_admin() {
        let user_id = guardian
            .user_id()
            .map_or_else(|| "NULL".to_string(), |id| id.to_string());
        sql.push_str(&format!(
            "data_explorer_queries.hidden = FALSE \
             AND data_explorer_query_groups.group_id IN \
               (SELECT group_users.group_id FROM group_users WHERE group_users.user_id = {user_id}) AND "
        ));
    }
    sql.push_str(&format!(
        "(data_explorer_query_groups.id = {})",
        data_id("bookmarkable_id")
    ));
    exists(&sql)
}

/// `registered_rules`: each plugin's `register_notification_visibility_rule`,
/// in load order, for every guardian; a disabled plugin's types never
/// show.
async fn registered_rules(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardians: &[&Guardian],
) -> Result<Vec<String>, AppError> {
    use crate::plugins::chat::notification_visibility as chat;
    let mut out = Vec::new();
    if crate::plugins::chat::enabled(settings)? {
        for guardian in guardians {
            let rule = chat::channel_rule(&mut *conn, settings, guardian).await?;
            out.push(unless_type(chat::CHANNEL_RULE_TYPES, &rule));
        }
        for guardian in guardians {
            let rule = chat::thread_rule(settings, guardian)?;
            out.push(unless_type(chat::THREAD_RULE_TYPES, &rule));
        }
    } else {
        out.push(unless_type(chat::CHANNEL_RULE_TYPES, "FALSE"));
        out.push(unless_type(chat::THREAD_RULE_TYPES, "FALSE"));
    }
    let live = crate::plugins::live::RULE_TYPES;
    if crate::plugins::live::enabled(settings)? {
        for guardian in guardians {
            let rule = crate::plugins::live::rule(settings, guardian)?;
            out.push(unless_type(live, &rule));
        }
    } else {
        out.push(unless_type(live, "FALSE"));
    }
    Ok(out)
}

/// `visible_badge`: a badge grant shows while its badge is enabled, and
/// none with badges off.
fn visible_badge(settings: &SiteSettings) -> Result<String, AppError> {
    let badge = if settings.get("enable_badges")?.truthy() {
        format!(
            "{} IN (SELECT badges.id FROM badges WHERE badges.enabled = TRUE)",
            data_id("badge_id")
        )
    } else {
        "FALSE".to_string()
    };
    Ok(unless_type(&[GRANTED_BADGE], &badge))
}

/// `visible_like`: no likes for a user who turned their notifications
/// off.
async fn visible_like(conn: &mut PgConnection, user_id: i32) -> Result<Option<String>, AppError> {
    let never: Option<bool> = sqlx::query_scalar(
        "SELECT like_notification_frequency = 3 FROM user_options WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(conn)
    .await?;
    Ok((never == Some(true)).then(|| {
        format!(
            "notifications.notification_type NOT IN ({})",
            ids(LIKE_TYPES)
        )
    }))
}
