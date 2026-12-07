//! Port of NotificationsController#index over Notification::Feed (feed.rs),
//! and NotificationSerializer.

pub mod create;
pub mod desktop;
pub mod emailer;
pub mod feed;
pub mod schedule;

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::Unsupported;
use crate::guardian::{Guardian, GuardianError};
use crate::session::current::SessionUser;
use crate::site_settings::{SettingError, SiteSettings};
use crate::topic_list::time_json;
use crate::url::{UrlError, Urls};

pub use feed::{Feed, State};

/// `Notification.types`
pub const TYPES: &[(&str, i32)] = &[
    ("mentioned", 1),
    ("replied", 2),
    ("quoted", 3),
    ("edited", 4),
    ("liked", 5),
    ("private_message", 6),
    ("invited_to_private_message", 7),
    ("invitee_accepted", 8),
    ("posted", 9),
    ("moved_post", 10),
    ("linked", 11),
    ("granted_badge", 12),
    ("invited_to_topic", 13),
    ("custom", 14),
    ("group_mentioned", 15),
    ("group_message_summary", 16),
    ("watching_first_post", 17),
    ("topic_reminder", 18),
    ("liked_consolidated", 19),
    ("post_approved", 20),
    ("code_review_commit_approved", 21),
    ("membership_request_accepted", 22),
    ("membership_request_consolidated", 23),
    ("bookmark_reminder", 24),
    ("reaction", 25),
    ("votes_released", 26),
    ("event_reminder", 27),
    ("event_invitation", 28),
    ("chat_mention", 29),
    ("chat_message", 30),
    ("chat_invitation", 31),
    ("chat_group_mention", 32),
    ("chat_quoted", 33),
    ("assigned", 34),
    ("question_answer_user_commented", 35),
    ("watching_category_or_tag", 36),
    ("new_features", 37),
    ("admin_problems", 38),
    ("linked_consolidated", 39),
    ("chat_watched_thread", 40),
    ("upcoming_change_available", 41),
    ("upcoming_change_automatically_promoted", 42),
    ("boost", 43),
    ("suggested_edit_created", 44),
    ("suggested_edit_accepted", 45),
    ("following", 800),
    ("following_created_topic", 801),
    ("following_replied", 802),
    ("circles_activity", 900),
    ("live_invitation", 1000),
];

/// `Notification.like_types`, written in.
const LIKE_TYPES: &str = "5,19,25";

#[derive(Debug)]
pub enum NotificationsError {
    Db(sqlx::Error),
    Setting(SettingError),
    Unsupported(Unsupported),
    /// The pending reviewables' list (crate::reviewables::user_menu_list).
    Review(crate::AppError),
    Url(UrlError),
    /// The Feed's visibility query (feed.rs) and the plugin rules in it.
    Feed(crate::AppError),
}

impl std::fmt::Display for NotificationsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotificationsError::Db(e) => write!(f, "loading notifications: {e}"),
            NotificationsError::Setting(e) => e.fmt(f),
            NotificationsError::Unsupported(e) => e.fmt(f),
            NotificationsError::Review(e) => e.fmt(f),
            NotificationsError::Url(e) => e.fmt(f),
            NotificationsError::Feed(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for NotificationsError {}

impl From<sqlx::Error> for NotificationsError {
    fn from(e: sqlx::Error) -> Self {
        NotificationsError::Db(e)
    }
}

impl From<SettingError> for NotificationsError {
    fn from(e: SettingError) -> Self {
        NotificationsError::Setting(e)
    }
}

impl From<Unsupported> for NotificationsError {
    fn from(e: Unsupported) -> Self {
        NotificationsError::Unsupported(e)
    }
}

impl From<UrlError> for NotificationsError {
    fn from(e: UrlError) -> Self {
        NotificationsError::Url(e)
    }
}

impl From<crate::avatar::AvatarError> for NotificationsError {
    fn from(e: crate::avatar::AvatarError) -> Self {
        match e {
            crate::avatar::AvatarError::Setting(e) => NotificationsError::Setting(e),
            crate::avatar::AvatarError::Url(e) => NotificationsError::Url(e),
            crate::avatar::AvatarError::Unsupported(e) => NotificationsError::Unsupported(e),
        }
    }
}

impl From<GuardianError> for NotificationsError {
    fn from(e: GuardianError) -> Self {
        match e {
            GuardianError::Db(e) => NotificationsError::Db(e),
            GuardianError::Setting(e) => NotificationsError::Setting(e),
            GuardianError::Unsupported(e) => NotificationsError::Unsupported(e),
        }
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct Row {
    id: i64,
    user_id: i32,
    notification_type: i32,
    read: bool,
    high_priority: bool,
    created_at: NaiveDateTime,
    post_number: Option<i32>,
    topic_id: Option<i32>,
    data: String,
    /// From the `visible` scope's preloaded topic.
    fancy_title: Option<String>,
    slug: Option<String>,
    subtype: Option<String>,
    /// discourse-assign's `topic_bumped_at`.
    bumped_at: Option<NaiveDateTime>,
    /// The user's DiscourseConnect external id.
    external_id: Option<String>,
    /// `populate_acting_user`: None when it did not run, else the acting
    /// user found, if any.
    #[sqlx(skip)]
    acting: Option<Option<ActingUser>>,
}

/// A notification's acting user, as NotificationSerializer shows it.
#[derive(Debug, Clone)]
struct ActingUser {
    avatar_template: String,
    name: Option<String>,
}

const COLUMNS: &str = "notifications.id, notifications.user_id, notifications.notification_type, \
    notifications.read, notifications.high_priority, notifications.created_at, notifications.post_number, \
    notifications.topic_id, notifications.data, topics.fancy_title, topics.slug, topics.subtype, \
    topics.bumped_at, \
    (SELECT external_id FROM single_sign_on_records s WHERE s.user_id = notifications.user_id) AS external_id";

/// What the request asks for.
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub recent: bool,
    /// `?silent`: skip the seen-id bump.
    pub silent: bool,
    pub limit: i64,
    /// The paged list's cursor: the created_at and id of the last one
    /// already listed (60dd0764641).
    pub before: Option<(NaiveDateTime, i64)>,
    /// "read" / "unread"; anything else is ignored (but echoed).
    pub filter: Option<String>,
    /// `filter_by_types`, resolved to ids.
    pub types: Vec<i32>,
    /// `params[:filter_by_types].presence`, for the load-more link.
    pub filter_by_types: Option<String>,
}

pub struct Notifications<'a> {
    pub conn: &'a mut PgConnection,
    pub settings: &'a SiteSettings,
    pub guardian: &'a Guardian,
    pub urls: &'a Urls<'a>,
}

impl Notifications<'_> {
    /// The document for `user_id` (the viewer, or the admin's target), and
    /// whether `seen_notification_id` moved (Rails then publishes the
    /// notification state).
    pub async fn index(
        &mut self,
        user_id: i32,
        username: &str,
        q: &Query,
    ) -> Result<(Value, bool), NotificationsError> {
        if q.recent {
            self.recent(user_id, q).await
        } else {
            Ok((self.paged(user_id, username, q).await?, false))
        }
    }

    /// The Feed of `user_id`, which is the guardian's user or, for the
    /// paged list, the one an admin reads (`viewer:`).
    async fn feed(&mut self, user_id: i32) -> Result<Feed, NotificationsError> {
        if self.guardian.user_id() == Some(user_id) {
            return Feed::new(&mut *self.conn, self.settings, self.guardian, None)
                .await
                .map_err(NotificationsError::Feed);
        }
        let Some(user) = SessionUser::load(&mut *self.conn, user_id).await? else {
            return Err(Unsupported("notifications of a user that is gone").into());
        };
        let owner = Guardian::for_user(&mut *self.conn, &user).await?;
        Feed::new(&mut *self.conn, self.settings, &owner, Some(self.guardian))
            .await
            .map_err(NotificationsError::Feed)
    }

    /// `notification_feed.menu(limit:, types:)` + the bump of
    /// `seen_notification_id`.
    async fn recent(
        &mut self,
        user_id: i32,
        q: &Query,
    ) -> Result<(Value, bool), NotificationsError> {
        let feed = self.feed(user_id).await?;
        let mut rows = self.menu(&feed, &q.types, None, q.limit).await?;
        // bump_last_seen_notification!: the newest counted notification.
        let mut bumped = false;
        if !rows.is_empty() && !q.silent {
            bumped = feed
                .bump_last_seen(&mut *self.conn)
                .await
                .map_err(NotificationsError::Feed)?;
        }
        self.populate_acting_user(&mut rows).await?;
        let seen: i64 = sqlx::query_scalar("SELECT seen_notification_id FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&mut *self.conn)
            .await?;
        let mut out = Map::new();
        out.insert("notifications".into(), self.serialize(&rows)?);
        out.insert("seen_notification_id".into(), json!(seen));
        // pending_reviewables for the all notifications tab, when the user
        // can see the review queue.
        if q.types.is_empty() && self.guardian.is_staff() {
            let pending =
                crate::reviewables::user_menu_list(&mut *self.conn, self.settings, self.guardian)
                    .await
                    .map_err(NotificationsError::Review)?;
            out.insert("pending_reviewables".into(), Value::Array(pending));
        }
        Ok((Value::Object(out), bumped))
    }

    /// `Feed#menu(limit:, types:, state:)`: the visible ones, unread high
    /// priority first, then unread (likes after the rest when no types
    /// are asked for), newest first.
    async fn menu(
        &mut self,
        feed: &Feed,
        types: &[i32],
        state: Option<State>,
        limit: i64,
    ) -> Result<Vec<Row>, NotificationsError> {
        let unread_first = if types.is_empty() {
            format!(
                "NOT notifications.read AND notifications.notification_type NOT IN ({LIKE_TYPES}) DESC"
            )
        } else {
            "NOT notifications.read DESC".to_string()
        };
        Ok(sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM notifications LEFT JOIN topics ON notifications.topic_id = topics.id \
             WHERE {} \
             ORDER BY notifications.high_priority AND NOT notifications.read DESC, {unread_first}, \
                      notifications.created_at DESC, notifications.id DESC LIMIT $1",
            feed.condition(types, state)
        ))
        .bind(limit)
        .fetch_all(&mut *self.conn)
        .await?)
    }

    /// The paged branch (`Notification::Feed#page`, 60dd0764641): newest
    /// first, after the cursor, one more fetched than the page to tell
    /// whether a next page exists.
    async fn paged(
        &mut self,
        user_id: i32,
        username: &str,
        q: &Query,
    ) -> Result<Value, NotificationsError> {
        let state = State::from_param(q.filter.as_deref());
        let feed = self.feed(user_id).await?;
        let (before_at, before_id) = q.before.unzip();
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM notifications LEFT JOIN topics ON notifications.topic_id = topics.id \
             WHERE {} \
               AND ($2::timestamp IS NULL OR (notifications.created_at, notifications.id) < ($2, $3)) \
             ORDER BY notifications.created_at DESC, notifications.id DESC LIMIT $1",
            feed.condition(&q.types, state)
        ))
        .bind(q.limit + 1)
        .bind(before_at)
        .bind(before_id)
        .fetch_all(&mut *self.conn)
        .await?;
        let limit = usize::try_from(q.limit).unwrap_or(0);
        let cursor = (limit > 0 && rows.len() > limit)
            .then(|| (rows[limit - 1].created_at, rows[limit - 1].id));
        let mut rows: Vec<Row> = rows.into_iter().take(limit).collect();
        self.populate_acting_user(&mut rows).await?;
        let seen: i64 = sqlx::query_scalar("SELECT seen_notification_id FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&mut *self.conn)
            .await?;
        let mut out = Map::new();
        out.insert("notifications".into(), self.serialize(&rows)?);
        out.insert("seen_notification_id".into(), json!(seen));
        if let Some((created_at, id)) = cursor {
            // notifications_path(username:, before_created_at:, before_id:,
            // limit:, filter:, filter_by_types:): nil left out, keys sorted.
            let enc = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            let mut pairs = vec![
                (
                    "before_created_at",
                    created_at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
                ),
                ("before_id", id.to_string()),
                ("limit", q.limit.to_string()),
                ("username", username.to_string()),
            ];
            if let Some(f) = state {
                pairs.push(("filter", f.name().to_string()));
            }
            if let Some(t) = &q.filter_by_types {
                pairs.push(("filter_by_types", t.clone()));
            }
            pairs.sort();
            let query = pairs
                .iter()
                .map(|(k, v)| format!("{k}={}", enc(v)))
                .collect::<Vec<_>>()
                .join("&");
            out.insert(
                "load_more_notifications".into(),
                json!(format!(
                    "{}/notifications?{query}",
                    self.urls.config.globals.relative_url_root()
                )),
            );
        }
        Ok(Value::Object(out))
    }

    /// `current_user.notification_feed.menu(limit:, types:, state:)` for
    /// the guardian's user, serialized: the user menu's tabs.
    pub async fn for_user_menu(
        &mut self,
        types: &[i32],
        state: State,
        limit: i64,
    ) -> Result<Vec<Value>, NotificationsError> {
        let Some(user_id) = self.guardian.user_id() else {
            return Ok(Vec::new());
        };
        let feed = self.feed(user_id).await?;
        let mut rows = self.menu(&feed, types, Some(state), limit).await?;
        self.populate_acting_user(&mut rows).await?;
        match self.serialize(&rows)? {
            Value::Array(items) => Ok(items),
            _ => Ok(Vec::new()),
        }
    }

    /// `Notification.populate_acting_user`: with avatars in the user menu
    /// or full names first, each notification's acting user is the user
    /// named by its data's username, display_username,
    /// mentioned_by_username, invited_by_username or original_username,
    /// the first one set.
    async fn populate_acting_user(&mut self, rows: &mut [Row]) -> Result<(), NotificationsError> {
        if !(self.settings.get("show_user_menu_avatars")?.truthy()
            || self.settings.get("prioritize_full_name_in_ux")?.truthy())
        {
            return Ok(());
        }
        let mut names: Vec<Option<String>> = Vec::with_capacity(rows.len());
        for r in rows.iter() {
            let data: Map<String, Value> = serde_json::from_str(&r.data).unwrap_or_default();
            let named = [
                "username",
                "display_username",
                "mentioned_by_username",
                "invited_by_username",
                "original_username",
            ]
            .iter()
            .find_map(|key| {
                data.get(*key)
                    .filter(|v| !matches!(v, Value::Null | Value::Bool(false)))
            });
            names.push(match named {
                None => None,
                Some(Value::String(s)) => Some(s.to_lowercase()),
                // `.downcase` raises on anything but a string.
                Some(_) => {
                    return Err(
                        Unsupported("notification data naming a user by a non-string").into(),
                    );
                }
            });
        }
        let mut wanted: Vec<String> = names.iter().flatten().cloned().collect();
        wanted.sort_unstable();
        wanted.dedup();
        // id, username, username_lower, name, uploaded_avatar_id
        type UserRow = (i32, String, String, Option<String>, Option<i32>);
        let users: Vec<UserRow> = sqlx::query_as(
            "SELECT id, username, username_lower, name, uploaded_avatar_id FROM users \
             WHERE username_lower = ANY($1)",
        )
        .bind(&wanted)
        .fetch_all(&mut *self.conn)
        .await?;
        let logo: Option<String> = if users
            .iter()
            .any(|(id, ..)| *id == crate::avatar::SYSTEM_USER_ID)
        {
            let id = self.settings.get("logo_small")?.to_i();
            if id == 0 {
                None
            } else {
                sqlx::query_scalar("SELECT url FROM uploads WHERE id = $1")
                    .bind(i32::try_from(id).unwrap_or(0))
                    .fetch_optional(&mut *self.conn)
                    .await?
            }
        } else {
            None
        };
        for (r, name) in rows.iter_mut().zip(names) {
            let found = users
                .iter()
                .find(|(_, _, lower, ..)| Some(lower) == name.as_ref());
            r.acting = Some(match found {
                Some((id, username, _, name, uploaded_avatar_id)) => {
                    // avatar_template_url: absolute, without `http:`.
                    let template = crate::avatar::avatar_template(
                        self.urls,
                        *id,
                        username,
                        *uploaded_avatar_id,
                        logo.as_deref(),
                    )?;
                    let absolute = self.urls.absolute(&template)?;
                    let avatar_template = match absolute.get(..5) {
                        Some(p) if p.eq_ignore_ascii_case("http:") => absolute[5..].to_string(),
                        _ => absolute,
                    };
                    Some(ActingUser {
                        avatar_template,
                        name: name.clone(),
                    })
                }
                None => None,
            });
        }
        Ok(())
    }

    fn serialize(&self, rows: &[Row]) -> Result<Value, NotificationsError> {
        serialize(self.settings, rows)
    }
}

/// NotificationSerializer for one notification, its topic as the
/// association loads it (a trashed topic is none).
pub async fn serialize_by_id(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    id: i64,
) -> Result<Option<Value>, NotificationsError> {
    let row: Option<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM notifications LEFT JOIN topics ON notifications.topic_id = topics.id \
         AND topics.deleted_at IS NULL WHERE notifications.id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    // A trashed topic: no slug (Slug.for only runs with a topic).
    const NO_TOPIC: &str = "\u{0}";
    Ok(match row {
        Some(mut row) => {
            if row.topic_id.is_some() && row.slug.is_none() {
                row.slug = Some(NO_TOPIC.into());
            }
            match serialize(settings, &[row])? {
                Value::Array(mut items) => items.pop().map(|mut n| {
                    if n["slug"] == NO_TOPIC {
                        n["slug"] = Value::Null;
                    }
                    n
                }),
                _ => None,
            }
        }
        None => None,
    })
}

/// NotificationSerializer for each row.
fn serialize(settings: &SiteSettings, rows: &[Row]) -> Result<Value, NotificationsError> {
    let enable_names = settings.get("enable_names")?.truthy();
    let discourse_connect = settings.get("enable_discourse_connect")?.truthy();
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let mut n = Map::new();
        if let Some(title) = r.fancy_title.as_deref().filter(|t| !t.is_empty()) {
            n.insert("fancy_title".into(), json!(title));
        }
        n.insert("id".into(), json!(r.id));
        n.insert("user_id".into(), json!(r.user_id));
        if discourse_connect {
            n.insert("external_id".into(), json!(r.external_id));
        }
        n.insert("notification_type".into(), json!(r.notification_type));
        n.insert("read".into(), json!(r.read));
        n.insert("high_priority".into(), json!(r.high_priority));
        n.insert("created_at".into(), json!(time_json(r.created_at)));
        n.insert("post_number".into(), json!(r.post_number));
        n.insert("topic_id".into(), json!(r.topic_id));
        // Slug.for(topic.title) is the stored slug on every topic here.
        let slug = match (r.topic_id, &r.slug) {
            (Some(_), Some(s)) if !s.is_empty() => json!(s),
            (Some(_), _) => {
                return Err(Unsupported("topics without a stored slug (Slug.for)").into());
            }
            (None, _) => Value::Null,
        };
        n.insert("slug".into(), slug);
        let mut data: Value = serde_json::from_str(&r.data).unwrap_or(json!({}));
        // With names off, no name in the data (fbce98a62ec).
        if !enable_names && let Some(obj) = data.as_object_mut() {
            for key in ["display_name", "name", "name2", "original_name"] {
                obj.remove(key);
            }
        }
        // populate_acting_user sets data_hash[:original_name] with names on.
        if enable_names
            && let Some(acting) = &r.acting
            && let Some(obj) = data.as_object_mut()
        {
            obj.insert(
                "original_name".into(),
                json!(acting.as_ref().and_then(|a| a.name.clone())),
            );
        }
        n.insert("data".into(), data);
        if r.subtype.as_deref() == Some("moderator_warning") {
            n.insert("is_warning".into(), json!(true));
        }
        if let Some(Some(acting)) = &r.acting {
            n.insert(
                "acting_user_avatar_template".into(),
                json!(acting.avatar_template),
            );
            if enable_names {
                n.insert("acting_user_name".into(), json!(acting.name));
            }
        }
        // discourse-assign's, for an assigned notification with its topic.
        if r.notification_type == crate::plugins::assign::ASSIGNED
            && let Some(bumped_at) = r.bumped_at
            && crate::plugins::assign::enabled(settings)?
        {
            n.insert("topic_bumped_at".into(), json!(time_json(bumped_at)));
        }
        out.push(Value::Object(n));
    }
    Ok(Value::Array(out))
}

/// `filter_by_types=a,b` to ids; the first unknown name is the error.
pub fn parse_types(raw: &str) -> Result<Vec<i32>, String> {
    raw.split(',')
        .filter(|s| !s.is_empty())
        .map(|name| {
            TYPES
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, id)| *id)
                .ok_or_else(|| format!("invalid notification type: {name}"))
        })
        .collect()
}
