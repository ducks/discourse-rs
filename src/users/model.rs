//! Public user profiles for anonymous readers: users_controller#show and
//! #summary (UserSerializer, HiddenProfileSerializer, UserSummary), the
//! badge side-loads (UserBadgeSerializer, BadgeSerializer) and
//! user_actions#index (UserAction.stream, UserActionSerializer).

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::Unsupported;
use crate::avatar::{self, AvatarError};
use crate::badges_view::{BadgeRow, badge_json, badge_type_json};
use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::site_settings::{SettingError, SiteSettings};
use crate::topic_list::{LookupUser, TopicListError, TopicListSerializer, time_json};
use crate::url::Urls;

#[derive(Debug)]
pub enum UsersError {
    Db(sqlx::Error),
    Setting(SettingError),
    Unsupported(Unsupported),
    TopicList(TopicListError),
    Avatar(AvatarError),
    Bookmarks(crate::bookmarks::BookmarksError),
    /// A plugin's error (chat's keys).
    App(crate::AppError),
}

impl std::fmt::Display for UsersError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UsersError::Db(e) => write!(f, "database: {e}"),
            UsersError::Setting(e) => e.fmt(f),
            UsersError::Unsupported(e) => e.fmt(f),
            UsersError::TopicList(e) => e.fmt(f),
            UsersError::Avatar(e) => e.fmt(f),
            UsersError::Bookmarks(e) => e.fmt(f),
            UsersError::App(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for UsersError {}

impl From<crate::AppError> for UsersError {
    fn from(e: crate::AppError) -> Self {
        UsersError::App(e)
    }
}

impl From<sqlx::Error> for UsersError {
    fn from(e: sqlx::Error) -> Self {
        UsersError::Db(e)
    }
}

impl From<SettingError> for UsersError {
    fn from(e: SettingError) -> Self {
        UsersError::Setting(e)
    }
}

impl From<crate::guardian::GuardianError> for UsersError {
    fn from(e: crate::guardian::GuardianError) -> Self {
        match e {
            crate::guardian::GuardianError::Db(e) => UsersError::Db(e),
            crate::guardian::GuardianError::Setting(e) => UsersError::Setting(e),
            crate::guardian::GuardianError::Unsupported(e) => UsersError::Unsupported(e),
        }
    }
}

impl From<Unsupported> for UsersError {
    fn from(e: Unsupported) -> Self {
        UsersError::Unsupported(e)
    }
}

impl From<crate::plugins::PluginError> for UsersError {
    fn from(e: crate::plugins::PluginError) -> Self {
        match e {
            crate::plugins::PluginError::Db(e) => UsersError::Db(e),
            crate::plugins::PluginError::Setting(e) => UsersError::Setting(e),
            crate::plugins::PluginError::Unsupported(e) => UsersError::Unsupported(e),
        }
    }
}

impl From<TopicListError> for UsersError {
    fn from(e: TopicListError) -> Self {
        UsersError::TopicList(e)
    }
}

impl From<AvatarError> for UsersError {
    fn from(e: AvatarError) -> Self {
        UsersError::Avatar(e)
    }
}

impl From<crate::bookmarks::BookmarksError> for UsersError {
    fn from(e: crate::bookmarks::BookmarksError) -> Self {
        UsersError::Bookmarks(e)
    }
}

/// `UserAction` types.
pub const LIKE: i32 = 1;
pub const WAS_LIKED: i32 = 2;
pub const NEW_TOPIC: i32 = 4;
pub const REPLY: i32 = 5;
pub const RESPONSE: i32 = 6;
pub const MENTION: i32 = 7;
pub const QUOTE: i32 = 9;
pub const EDIT: i32 = 11;
/// `UserAction.private_types`
pub const PRIVATE_TYPES: &[i32] = &[WAS_LIKED, RESPONSE, MENTION, QUOTE, EDIT];
/// `UserAction.types.values - private_types`
pub const PUBLIC_TYPES: &[i32] = &[1, 4, 5, 12, 13, 15, 16, 17];

/// `UserSummary::MAX_SUMMARY_RESULTS`, `MAX_BADGES`
const MAX_SUMMARY_RESULTS: i64 = 6;
const MAX_BADGES: i64 = 6;

/// UserCardSerializer's attributes in order: BasicUserSerializer's, the
/// card's own, its untrusted and staff attributes, then the plugins'
/// (chat, discourse-cakeday, discourse-gamification,
/// discourse-solved) and the featured badges' ids.
const USER_CARD_KEYS: &[&str] = &[
    "id",
    "username",
    "name",
    "avatar_template",
    "status",
    "email",
    "secondary_emails",
    "unconfirmed_emails",
    "last_posted_at",
    "last_seen_at",
    "created_at",
    "ignored",
    "muted",
    "can_ignore_user",
    "can_mute_user",
    "can_send_private_messages",
    "can_send_private_message_to_user",
    "trust_level",
    "moderator",
    "admin",
    "title",
    "suspend_reason",
    "suspended_till",
    "silence_reason",
    "silenced_till",
    "badge_count",
    "user_fields",
    "custom_fields",
    "topic_post_count",
    "time_read",
    "recent_time_read",
    "primary_group_id",
    "primary_group_name",
    "flair_group_id",
    "flair_name",
    "flair_url",
    "flair_bg_color",
    "flair_color",
    "featured_topic",
    "timezone",
    "pending_posts_count",
    "bio_excerpt",
    "website",
    "website_name",
    "location",
    "card_background_upload_url",
    "staged",
    "can_chat_user",
    "cakedate",
    "birthdate",
    "gamification_score",
    "vote_count",
    "accepted_answers",
    "featured_user_badge_ids",
];

/// HiddenProfileSerializer's attributes in order, and chat's.
const HIDDEN_PROFILE_KEYS: &[&str] = &[
    "id",
    "username",
    "name",
    "avatar_template",
    "profile_hidden",
    "title",
    "topic_post_count",
    "primary_group_name",
    "can_send_private_message_to_user",
    "can_chat_user",
];

/// A user with what the profile serializers read from users, user_stats,
/// user_profiles and user_options.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct User {
    pub id: i32,
    pub username: String,
    pub name: Option<String>,
    pub uploaded_avatar_id: Option<i32>,
    pub primary_group_id: Option<i32>,
    pub flair_group_id: Option<i32>,
    pub admin: bool,
    pub moderator: bool,
    pub trust_level: i32,
    pub staged: bool,
    pub active: bool,
    pub title: Option<String>,
    pub last_posted_at: Option<NaiveDateTime>,
    pub last_seen_at: Option<NaiveDateTime>,
    pub created_at: NaiveDateTime,
    pub suspended_till: Option<NaiveDateTime>,
    pub silenced_till: Option<NaiveDateTime>,
    pub post_count: Option<i32>,
    pub topic_count: Option<i32>,
    pub distinct_badge_count: Option<i32>,
    pub time_read: Option<i32>,
    pub likes_given: Option<i32>,
    pub likes_received: Option<i32>,
    pub topics_entered: Option<i32>,
    pub posts_read_count: Option<i32>,
    pub days_visited: Option<i32>,
    pub profile_id: Option<i32>,
    pub views: Option<i32>,
    pub bio_raw: Option<String>,
    pub bio_cooked: Option<String>,
    pub website: Option<String>,
    pub location: Option<String>,
    pub card_background_upload_id: Option<i32>,
    pub profile_background_upload_id: Option<i32>,
    pub featured_topic_id: Option<i32>,
    pub hide_profile: Option<bool>,
    pub allow_private_messages: Option<bool>,
}

const USER_COLUMNS: &str = "users.id, users.username, users.name, users.uploaded_avatar_id, \
    users.primary_group_id, users.flair_group_id, users.admin, users.moderator, users.trust_level, \
    users.staged, users.active, users.title, users.last_posted_at, users.last_seen_at, users.created_at, \
    users.suspended_till, users.silenced_till, \
    us.post_count, us.topic_count, us.distinct_badge_count, us.time_read, us.likes_given, \
    us.likes_received, us.topics_entered, us.posts_read_count, us.days_visited, \
    up.user_id AS profile_id, up.views, up.bio_raw, up.bio_cooked, up.website, up.location, \
    up.card_background_upload_id, up.profile_background_upload_id, up.featured_topic_id, \
    uo.hide_profile, uo.allow_private_messages";

const USER_FROM: &str = "FROM users \
    LEFT JOIN user_stats us ON us.user_id = users.id \
    LEFT JOIN user_profiles up ON up.user_id = users.id \
    LEFT JOIN user_options uo ON uo.user_id = users.id";

impl User {
    /// `fetch_user_from_params` for an anonymous reader: by username_lower,
    /// active only.
    pub async fn find_active(
        conn: &mut PgConnection,
        username: &str,
    ) -> Result<Option<User>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {USER_COLUMNS} {USER_FROM} WHERE users.username_lower = $1 AND users.active = TRUE LIMIT 1"
        ))
        .bind(username.to_lowercase())
        .fetch_optional(conn)
        .await
    }

    /// `fetch_user_from_params(include_inactive: true)`: by username_lower,
    /// active or not.
    pub async fn find_any(
        conn: &mut PgConnection,
        username: &str,
    ) -> Result<Option<User>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {USER_COLUMNS} {USER_FROM} WHERE users.username_lower = $1 LIMIT 1"
        ))
        .bind(username.to_lowercase())
        .fetch_optional(conn)
        .await
    }

    /// The user by id, active or not.
    pub async fn find_by_id(conn: &mut PgConnection, id: i32) -> Result<Option<User>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {USER_COLUMNS} {USER_FROM} WHERE users.id = $1"
        ))
        .bind(id)
        .fetch_optional(conn)
        .await
    }

    /// `User#has_trust_level?`
    fn has_trust_level(&self, level: i32) -> bool {
        self.admin || self.moderator || self.staged || self.trust_level >= level
    }

    fn suspended(&self) -> bool {
        self.suspended_till
            .is_some_and(|t| t > crate::clock::now_naive())
    }

    fn silenced(&self) -> bool {
        self.silenced_till
            .is_some_and(|t| t > crate::clock::now_naive())
    }

    /// `guardian.can_see_profile?(user)` for an anonymous reader.
    pub fn visible_to_anonymous(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        if settings.get("hide_user_profiles_from_public")?.truthy() {
            return Ok(false);
        }
        let profile_hidden = settings.get("allow_users_to_hide_profile")?.truthy()
            && self.hide_profile.unwrap_or(false);
        if (self.admin || self.moderator) && !profile_hidden {
            return Ok(true);
        }
        if settings.get("hide_new_user_profiles")?.truthy()
            && !settings.get("invite_only")?.truthy()
            && !settings.get("must_approve_users")?.truthy()
        {
            if self.post_count.unwrap_or(0) == 0 && !self.has_trust_level(2) {
                return Ok(false);
            }
            return Ok(self.has_trust_level(1) && !profile_hidden);
        }
        Ok(!profile_hidden)
    }

    /// `guardian.can_see_profile?(user)` for a viewer: self and staff
    /// always; otherwise the anonymous rules, with the new-profile gate
    /// relaxed for TL1/TL2 viewers.
    pub fn visible_to(
        &self,
        settings: &SiteSettings,
        guardian: &Guardian,
    ) -> Result<bool, SettingError> {
        if settings.get("hide_user_profiles_from_public")?.truthy() && guardian.is_anonymous() {
            return Ok(false);
        }
        if guardian.is_me(self.id) || guardian.is_staff() {
            return Ok(true);
        }
        let profile_hidden = settings.get("allow_users_to_hide_profile")?.truthy()
            && self.hide_profile.unwrap_or(false);
        if (self.admin || self.moderator) && !profile_hidden {
            return Ok(true);
        }
        if settings.get("hide_new_user_profiles")?.truthy()
            && !settings.get("invite_only")?.truthy()
            && !settings.get("must_approve_users")?.truthy()
        {
            if self.post_count.unwrap_or(0) == 0
                && !self.has_trust_level(2)
                && (guardian.is_anonymous() || !guardian.has_trust_level(2))
            {
                return Ok(false);
            }
            if guardian.is_anonymous() || !guardian.has_trust_level(1) {
                return Ok(self.has_trust_level(1) && !profile_hidden);
            }
        }
        Ok(!profile_hidden)
    }

    /// `guardian.restrict_user_fields?(user)`: TL0 targets hide their
    /// details from anonymous viewers.
    pub fn restrict_fields_for(
        &self,
        settings: &SiteSettings,
        guardian: &Guardian,
    ) -> Result<bool, SettingError> {
        Ok((self.trust_level == 0 && guardian.is_anonymous())
            || !self.visible_to(settings, guardian)?)
    }

    /// `guardian.restrict_user_fields?(user)`
    pub fn restrict_fields(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        Ok(self.trust_level == 0 || !self.visible_to_anonymous(settings)?)
    }

    fn lookup_user(&self) -> LookupUser {
        LookupUser {
            id: self.id,
            username: self.username.clone(),
            name: self.name.clone(),
            uploaded_avatar_id: self.uploaded_avatar_id,
            primary_group_id: self.primary_group_id,
            flair_group_id: self.flair_group_id,
            admin: self.admin,
            moderator: self.moderator,
            trust_level: self.trust_level,
        }
    }
}

/// A row of `User#featured_user_badges`.
#[derive(Debug, sqlx::FromRow)]
struct UserBadgeRow {
    id: i32,
    badge_id: i32,
    user_id: i32,
    granted_at: NaiveDateTime,
    granted_by_id: i32,
    created_at: NaiveDateTime,
    count: i64,
    post_id: Option<i32>,
    /// `BOOL_OR(user_badges.is_favorite)`
    is_favorite: Option<bool>,
}

/// The side-loaded roots a document accumulates while serializing badges
/// (AMS embeds ids and appends the objects to top-level arrays, deduped).
#[derive(Default)]
pub struct SideLoads {
    pub badges: Vec<Value>,
    pub badge_types: Vec<Value>,
    pub users: Vec<Value>,
    /// BasicTopicSerializer rows for the badge posts' topics (admins).
    pub topics: Vec<Value>,
    badge_ids: Vec<i32>,
    badge_type_ids: Vec<i32>,
    user_ids: Vec<i32>,
    topic_ids: Vec<i32>,
}

/// What `UserAction.stream` is asked for.
pub struct ActionQuery<'a> {
    /// All of them when empty.
    pub action_types: &'a [i32],
    pub offset: i64,
    pub limit: i64,
    pub acting_username: Option<&'a str>,
    /// Not `ignore_private_messages`: those the viewer may read.
    pub private_messages: bool,
}

pub struct Users<'a> {
    pub conn: &'a mut PgConnection,
    pub settings: &'a SiteSettings,
    pub i18n: &'a I18n,
    pub guardian: &'a Guardian,
    pub urls: &'a Urls<'a>,
    pub base_path: &'a str,
    /// The request's hashed `_t` token, for `is_active` on auth tokens.
    pub auth_token: Option<&'a str>,
}

impl Users<'_> {
    fn list(&mut self) -> TopicListSerializer<'_> {
        TopicListSerializer {
            conn: &mut *self.conn,
            settings: self.settings,
            i18n: self.i18n,
            guardian: self.guardian,
            urls: self.urls,
            more_topics_url: None,
            category_id: None,
            group_id: None,
            prefetched: Default::default(),
        }
    }

    /// `User#avatar_template` (the system user may get the site logo).
    async fn avatar_template(&mut self, user: &LookupUser) -> Result<String, UsersError> {
        let logo = self.list().logo_small_url().await?;
        Ok(avatar::avatar_template(
            self.urls,
            user.id,
            &user.username,
            user.uploaded_avatar_id,
            logo.as_deref(),
        )?)
    }

    /// users#show: `{user_badges, [badges, badge_types, users], user}`, or
    /// the hidden profile document.
    pub async fn show(&mut self, user: &User) -> Result<Value, UsersError> {
        let enable_names = self.settings.get("enable_names")?.truthy();
        let mut out = Map::new();
        let g = self.guardian;
        // can_edit_user?: the private attribute block and user_option.
        let me = g.is_me(user.id);
        let can_edit = me || g.is_staff();
        let can_pm_user = self.can_send_private_message_to(user)?;
        if !user.visible_to(self.settings, g)? {
            // HiddenProfileSerializer
            let mut u = Map::new();
            u.insert("id".into(), json!(user.id));
            u.insert("username".into(), json!(user.username));
            if enable_names {
                u.insert("name".into(), json!(user.name));
            }
            u.insert(
                "avatar_template".into(),
                json!(self.avatar_template(&user.lookup_user()).await?),
            );
            u.insert("profile_hidden".into(), json!(true));
            u.insert("title".into(), json!(user.title));
            u.insert(
                "primary_group_name".into(),
                json!(self.group_name(user.primary_group_id).await?),
            );
            u.insert(
                "can_send_private_message_to_user".into(),
                json!(can_pm_user),
            );
            if crate::plugins::chat::enabled(self.settings)? {
                u.insert(
                    "can_chat_user".into(),
                    json!(
                        crate::plugins::chat::can_chat_user(
                            &mut *self.conn,
                            self.settings,
                            g,
                            user.id
                        )
                        .await?
                    ),
                );
            }
            out.insert("user".into(), Value::Object(u));
            return Ok(Value::Object(out));
        }

        let mut side = SideLoads::default();
        let rank_limit = {
            let max = self.settings.get("max_favorite_badges")?.to_i();
            if max > 0 { max + 1 } else { 3 }
        };
        let featured = self
            .featured_badges(user.id, rank_limit, false, &mut side)
            .await?;
        out.insert("user_badges".into(), Value::Array(featured.clone()));
        if !side.badges.is_empty() {
            // UserCardSerializer's include_status reaches the badges'
            // users too (AMS hands its options to associations).
            let mut users = side.users.clone();
            crate::users::status::include(&mut *self.conn, self.settings, g, &mut users).await?;
            out.insert("badges".into(), Value::Array(side.badges.clone()));
            out.insert("badge_types".into(), Value::Array(side.badge_types.clone()));
            out.insert("users".into(), Value::Array(users));
            if !side.topics.is_empty() {
                out.insert("topics".into(), Value::Array(side.topics.clone()));
            }
        }

        // UserSerializer
        let mut u = Map::new();
        // UserStatusMixin (UserCardSerializer sets include_status).
        if let Some(status) =
            crate::users::status::visible_one(&mut *self.conn, self.settings, g, user.id).await?
        {
            u.insert("status".into(), status);
        }
        u.insert("id".into(), json!(user.id));
        u.insert("username".into(), json!(user.username));
        if enable_names {
            u.insert("name".into(), json!(user.name));
        }
        u.insert(
            "avatar_template".into(),
            json!(self.avatar_template(&user.lookup_user()).await?),
        );
        if can_edit {
            self.private().emails(user, &mut u).await?;
        }
        u.insert(
            "last_posted_at".into(),
            json!(user.last_posted_at.map(time_json)),
        );
        u.insert(
            "last_seen_at".into(),
            json!(user.last_seen_at.map(time_json)),
        );
        u.insert("created_at".into(), json!(time_json(user.created_at)));
        let (ignored, muted) = self.ignored_and_muted(user.id).await?;
        u.insert("ignored".into(), json!(ignored));
        u.insert("muted".into(), json!(muted));
        let target_staff = user.admin || user.moderator;
        u.insert(
            "can_ignore_user".into(),
            json!(g.can_ignore_users(self.settings)? && !g.is_me(user.id) && !target_staff),
        );
        u.insert(
            "can_mute_user".into(),
            json!(g.can_mute_users() && !g.is_me(user.id) && !target_staff),
        );
        u.insert(
            "can_send_private_messages".into(),
            json!(g.can_send_private_messages(self.settings)?),
        );
        u.insert(
            "can_send_private_message_to_user".into(),
            json!(can_pm_user),
        );
        u.insert("trust_level".into(), json!(user.trust_level));
        u.insert("moderator".into(), json!(user.moderator));
        u.insert("admin".into(), json!(user.admin));
        u.insert("title".into(), json!(user.title));
        // suspend_reason, suspended_till, silence_reason, silenced_till.
        // An anonymous shadow has its owner's dates, which would name them.
        let till_shown = g.is_staff()
            || !(user.suspended() || user.silenced())
            || !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM anonymous_users WHERE user_id = $1)",
            )
            .bind(user.id)
            .fetch_one(&mut *self.conn)
            .await?;
        if user.suspended() {
            if !self.settings.get("hide_suspension_reasons")?.truthy()
                || g.is_me(user.id)
                || g.is_staff()
            {
                let reason = self.penalty_reason(user.id, 10).await?;
                u.insert("suspend_reason".into(), reason);
            }
            if till_shown {
                u.insert(
                    "suspended_till".into(),
                    json!(user.suspended_till.map(time_json)),
                );
            }
        }
        if user.silenced() {
            if !self.settings.get("hide_silencing_reasons")?.truthy()
                || g.is_me(user.id)
                || g.is_staff()
            {
                let reason = self.penalty_reason(user.id, 30).await?;
                u.insert("silence_reason".into(), reason);
            }
            if till_shown {
                u.insert(
                    "silenced_till".into(),
                    json!(user.silenced_till.map(time_json)),
                );
            }
        }
        u.insert(
            "badge_count".into(),
            json!(user.distinct_badge_count.unwrap_or(0)),
        );
        let profile_details = !user.restrict_fields_for(self.settings, g)?;
        if profile_details {
            let staff_or_me = g.is_staff() || g.is_me(user.id);
            let fields = self.user_fields(user.id, staff_or_me).await?;
            if !fields.is_empty() {
                u.insert("user_fields".into(), Value::Object(fields));
            }
        }
        u.insert(
            "custom_fields".into(),
            self.custom_fields(g, user.id).await?,
        );
        u.insert("time_read".into(), json!(user.time_read.unwrap_or(0)));
        u.insert(
            "recent_time_read".into(),
            json!(self.recent_time_read(user.id).await?),
        );
        u.insert("primary_group_id".into(), json!(user.primary_group_id));
        u.insert(
            "primary_group_name".into(),
            json!(self.group_name(user.primary_group_id).await?),
        );
        u.insert("flair_group_id".into(), json!(user.flair_group_id));
        let flair = match user.flair_group_id {
            Some(id) => crate::groups::load(&mut *self.conn, &[id])
                .await?
                .remove(&id),
            None => None,
        };
        u.insert(
            "flair_name".into(),
            json!(flair.as_ref().map(|g| g.name.clone())),
        );
        u.insert(
            "flair_url".into(),
            json!(flair.as_ref().map(|g| g.flair_url()).transpose()?.flatten()),
        );
        u.insert(
            "flair_bg_color".into(),
            json!(flair.as_ref().and_then(|g| g.flair_bg_color.clone())),
        );
        u.insert(
            "flair_color".into(),
            json!(flair.as_ref().and_then(|g| g.flair_color.clone())),
        );
        if can_edit {
            u.insert(
                "pending_posts_count".into(),
                json!(self.private().pending_posts_count(user.id).await?),
            );
        }
        // chat's UserCardSerializer key.
        if crate::plugins::chat::enabled(self.settings)? {
            u.insert(
                "can_chat_user".into(),
                json!(
                    crate::plugins::chat::can_chat_user(&mut *self.conn, self.settings, g, user.id)
                        .await?
                ),
            );
        }
        if user.featured_topic_id.is_some() {
            return Err(Unsupported("featured_topic on profiles").into());
        }
        // include_timezone?: display_local_time_in_user_card.
        if self
            .settings
            .get("display_local_time_in_user_card")?
            .truthy()
        {
            let timezone: Option<String> =
                sqlx::query_scalar("SELECT timezone FROM user_options WHERE user_id = $1")
                    .bind(user.id)
                    .fetch_optional(&mut *self.conn)
                    .await?
                    .flatten();
            u.insert("timezone".into(), json!(timezone));
        }
        // untrusted_attributes: only with profile details and a value.
        let bio = user.bio_cooked.as_deref().filter(|b| !b.trim().is_empty());
        // UserProfile#bio_excerpt(350, keep_newlines:, keep_emoji_images:)
        // and #bio_processed; suspended users are refused above.
        let mut bio_fields = Vec::new();
        if let (true, Some(cooked)) = (profile_details, bio) {
            let opts = crate::excerpt::Options {
                keep_newlines: true,
                keep_emoji_images: true,
                ..Default::default()
            };
            let excerpt = crate::excerpt::excerpt(
                cooked,
                350,
                &opts,
                crate::excerpt::Plugins::from_settings(self.settings)?,
            );
            let excerpt = excerpt.strip_suffix("<br>").unwrap_or(&excerpt).to_string();
            if !user.has_trust_level(1) && cooked.contains("<a") {
                return Err(Unsupported("bio links of TL0 users (PrettyText.strip_links)").into());
            }
            if !excerpt.trim().is_empty() {
                bio_fields.push(("bio_excerpt", excerpt));
            }
            bio_fields.push(("bio_cooked", cooked.to_string()));
        }
        if profile_details {
            for (key, value) in bio_fields {
                u.insert(key.into(), json!(value));
            }
            if let Some(w) = user.website.as_deref().filter(|w| !w.is_empty()) {
                u.insert("website".into(), json!(w));
                if let Some(name) = website_name(w) {
                    u.insert("website_name".into(), json!(name));
                }
            }
            if let Some(l) = user.location.as_deref().filter(|l| !l.is_empty()) {
                u.insert("location".into(), json!(l));
            }
            if let Some(url) = self.upload_url(user.card_background_upload_id).await? {
                u.insert("card_background_upload_url".into(), json!(url));
            }
            if g.is_staff() {
                u.insert("staged".into(), json!(user.staged));
            }
            if let Some(raw) = user.bio_raw.as_deref().filter(|b| !b.is_empty()) {
                u.insert("bio_raw".into(), json!(raw));
            }
        }
        let s = self.settings;
        u.insert("can_edit".into(), json!(can_edit));
        // can_edit_avatar? and can_pick_avatar_source?(user, "custom")
        // (Discourse 2b6dd368623): the system user may always upload, others
        // in uploaded_avatars_allowed_groups.
        let can_edit_avatar = can_edit
            && !s.get("auth_overrides_avatar")?.truthy()
            && !s.get("discourse_connect_overrides_avatar")?.truthy();
        u.insert("can_edit_avatar".into(), json!(can_edit_avatar));
        let can_upload_avatar = !g.is_anonymous()
            && can_edit_avatar
            && (user.id == -1
                || crate::routes::user_avatar_writes::user_in_any_groups(
                    &mut *self.conn,
                    s,
                    user.id,
                    &s.group_ids("uploaded_avatars_allowed_groups")?,
                )
                .await
                .map_err(UsersError::App)?);
        u.insert("can_upload_avatar".into(), json!(can_upload_avatar));
        // can_edit_username?
        let username_period = s.get("username_change_period")?.to_i();
        let can_edit_username = if s.get("auth_overrides_username")?.truthy() {
            false
        } else if g.is_staff() {
            true
        } else {
            username_period > 0
                && me
                && user.created_at
                    > crate::clock::now_naive() - chrono::Duration::days(username_period)
        };
        u.insert("can_edit_username".into(), json!(can_edit_username));
        // can_edit_email?
        let can_edit_email = !s.get("auth_overrides_email")?.truthy()
            && s.get("email_editable")?.truthy()
            && (g.is_admin() || ((me || !g.is_moderator()) && can_edit));
        u.insert("can_edit_email".into(), json!(can_edit_email));
        // can_edit_name?
        let can_edit_name = !s.get("auth_overrides_name")?.truthy()
            && (g.is_admin() || (enable_names && (g.is_moderator() || can_edit)));
        u.insert("can_edit_name".into(), json!(can_edit_name));
        u.insert("uploaded_avatar_id".into(), json!(user.uploaded_avatar_id));
        if can_edit {
            u.insert(
                "has_title_badges".into(),
                json!(self.private().has_title_badges(user.id).await?),
            );
        }
        u.insert("pending_count".into(), json!(0));
        u.insert("profile_view_count".into(), json!(user.views.unwrap_or(0)));
        // Profile flags (8e75f6fb8ed): profile_reporting_available? needs the
        // flaggable_user_profiles upcoming change for the viewer; without it
        // there is nothing to flag or report.
        if g.upcoming_change_enabled(&mut *self.conn, s, "flaggable_user_profiles")
            .await?
        {
            return Err(Unsupported("flagging user profiles (flaggable_user_profiles)").into());
        }
        u.insert("available_profile_flag_ids".into(), json!([]));
        u.insert("can_report_profile_by_email".into(), json!(false));
        u.insert("can_submit_profile_dsa_notice".into(), json!(false));
        self.private().second_factor(user, &mut u).await?;
        if profile_details
            && let Some(url) = self.upload_url(user.profile_background_upload_id).await?
        {
            u.insert("profile_background_upload_url".into(), json!(url));
        }
        // STAFF_ONLY_SETTINGS (3a6ee0fe11b): what the viewed user may do
        // themself, and what only staff may do for them.
        let settings_view = if can_edit {
            Some(self.staff_only(user, can_edit_username).await?)
        } else {
            None
        };
        let available = |setting: StaffOnlySetting| {
            settings_view
                .as_ref()
                .is_some_and(|v| v.own[setting as usize] || v.staff_only.contains(&setting))
        };
        // can_upload_profile_header / can_upload_user_card_background:
        // available_setting?
        u.insert(
            "can_upload_profile_header".into(),
            json!(available(StaffOnlySetting::ProfileHeader)),
        );
        u.insert(
            "can_upload_user_card_background".into(),
            json!(available(StaffOnlySetting::CardBackground)),
        );
        self.private().password_and_mcp(user, &mut u).await?;
        if g.is_staff() {
            self.private().staff_attributes(user, &mut u).await?;
            let mut names: Vec<String> = settings_view
                .as_ref()
                .map(|v| v.staff_only.iter().map(|s| s.name().to_string()).collect())
                .unwrap_or_default();
            if let Some(v) = &settings_view {
                names.extend(v.user_fields.iter().cloned());
            }
            u.insert("staff_only_settings".into(), json!(names));
        }
        // gravatar_avatar_* and custom_avatar_*: in the private block, and
        // only for those who may edit the user (Discourse de1522843ac).
        let avatars: Option<(Option<i32>, Option<i32>)> = sqlx::query_as(
            "SELECT gravatar_upload_id, custom_upload_id FROM user_avatars WHERE user_id = $1",
        )
        .bind(user.id)
        .fetch_optional(&mut *self.conn)
        .await?;
        let mut avatar_keys: Vec<(&'static str, Value)> = Vec::new();
        if let Some((gravatar, custom)) = avatars {
            for (id, id_key, template_key) in [
                (
                    gravatar,
                    "gravatar_avatar_upload_id",
                    "gravatar_avatar_template",
                ),
                (custom, "custom_avatar_upload_id", "custom_avatar_template"),
            ] {
                if let Some(id) = id {
                    avatar_keys.push((id_key, json!(id)));
                    avatar_keys.push((
                        template_key,
                        json!(avatar::class_avatar_template(
                            self.urls,
                            &user.username,
                            Some(id)
                        )?),
                    ));
                }
            }
        }
        if can_edit {
            // User.default_template (2b6dd368623): default_avatars first.
            let system_avatar = avatar::default_template(s, self.urls, &user.username)?;
            // associated_account_avatars and selected_user_associated_account_id
            // (Discourse 2b6dd368623), private: the user's connected accounts
            // of enabled authenticators that kept an avatar upload.
            let enabled: Vec<&str> = crate::auth::enabled(s)?.iter().map(|p| p.name).collect();
            let accounts: Vec<(i64, String, i32)> = sqlx::query_as(
                "SELECT a.id, a.provider_name, a.avatar_upload_id FROM user_associated_accounts a \
                 INNER JOIN uploads ON uploads.id = a.avatar_upload_id \
                 WHERE a.user_id = $1 AND a.provider_name = ANY($2) ORDER BY a.id",
            )
            .bind(user.id)
            .bind(&enabled)
            .fetch_all(&mut *self.conn)
            .await?;
            let mut account_avatars = Vec::new();
            for (id, name, upload_id) in accounts {
                account_avatars.push(json!({
                    "id": id,
                    "name": name,
                    "upload_id": upload_id,
                    "avatar_template": avatar::class_avatar_template(
                        self.urls,
                        &user.username,
                        Some(upload_id)
                    )?,
                }));
            }
            let selected: Option<Option<i64>> = sqlx::query_scalar(
                "SELECT selected_user_associated_account_id FROM user_avatars WHERE user_id = $1",
            )
            .bind(user.id)
            .fetch_optional(&mut *self.conn)
            .await?;
            let mut avatar_keys = avatar_keys;
            avatar_keys.push(("associated_account_avatars", json!(account_avatars)));
            avatar_keys.push((
                "selected_user_associated_account_id",
                json!(selected.flatten()),
            ));
            self.private()
                .private_block(user, &system_avatar, &avatar_keys, &mut u)
                .await?;
            // can_mute_users, can_ignore_users and (for an editor)
            // can_send_private_messages: available_setting?.
            for (key, setting) in [
                ("can_mute_users", StaffOnlySetting::MutedUsers),
                ("can_ignore_users", StaffOnlySetting::IgnoredUsers),
                (
                    "can_send_private_messages",
                    StaffOnlySetting::PrivateMessages,
                ),
            ] {
                if u.contains_key(key) {
                    u.insert(key.into(), json!(available(setting)));
                }
            }
        }
        u.insert(
            "featured_user_badge_ids".into(),
            json!(featured.iter().map(|b| b["id"].clone()).collect::<Vec<_>>()),
        );
        u.insert("invited_by".into(), self.invited_by(user).await?);
        // groups: the target's groups the viewer may see, and whose
        // members they may see unless viewing themselves.
        let visible = crate::groups::visible_groups_where(self.guardian, "g");
        let members_visible = if self.guardian.is_me(user.id) {
            String::new()
        } else {
            format!(
                " AND (g.id > 0) AND (g.id NOT IN (4, 5)) AND ({})",
                crate::groups::visible_groups_where(self.guardian, "g")
                    .replace("g.visibility_level", "g.members_visibility_level")
            )
        };
        let groups: Vec<crate::groups::BasicGroup> = sqlx::query_as(&format!(
            "SELECT {} FROM groups g LEFT JOIN uploads u ON u.id = g.flair_upload_id \
             JOIN group_users gu ON gu.group_id = g.id \
             WHERE gu.user_id = $1 AND g.id > 0 AND g.id NOT IN (4, 5) AND ({visible}){members_visible} \
             ORDER BY g.id ASC, g.name ASC",
            crate::groups::BASIC_GROUP_COLUMNS
        ))
        .bind(user.id)
        .fetch_all(&mut *self.conn)
        .await?;
        let memberships: Vec<(i32, bool)> = match self.guardian.user_id() {
            Some(uid) => {
                sqlx::query_as("SELECT group_id, owner FROM group_users WHERE user_id = $1")
                    .bind(uid)
                    .fetch_all(&mut *self.conn)
                    .await?
            }
            None => Vec::new(),
        };
        let mut group_json = Vec::new();
        for g in &groups {
            let membership = memberships
                .iter()
                .find(|(id, _)| *id == g.id)
                .map(|(_, owner)| (true, *owner));
            group_json.push(g.json(self.i18n, self.guardian, self.settings, membership)?);
        }
        u.insert("groups".into(), Value::Array(group_json));
        if me || g.is_admin() {
            u.insert(
                "group_users".into(),
                self.private().group_users(user.id).await?,
            );
        }
        // discourse-cakeday's user and user card keys.
        crate::plugins::cakeday::user_keys(&mut *self.conn, self.settings, g, user.id, &mut u)
            .await?;
        // discourse-gamification's user card key.
        crate::plugins::gamification::user_keys(&mut *self.conn, self.settings, user.id, &mut u)
            .await?;
        // discourse-post-voting's user card key.
        if crate::plugins::post_voting::enabled(self.settings)? {
            u.insert(
                "vote_count".into(),
                json!(
                    crate::plugins::post_voting::user_vote_count(&mut *self.conn, user.id).await?
                ),
            );
        }
        // chat's `can_chat` (3a6ee0fe11b): whether the viewed user can chat,
        // for a viewer who can edit them.
        if can_edit && crate::plugins::chat::enabled(self.settings)? {
            let target = crate::session::current::SessionUser::load(&mut *self.conn, user.id)
                .await?
                .ok_or(crate::Unsupported("a user serialized without its row"))?;
            let target = crate::guardian::Guardian::for_user(&mut *self.conn, &target).await?;
            u.insert(
                "can_chat".into(),
                json!(
                    crate::plugins::chat::can_chat(&mut *self.conn, self.settings, &target).await?
                ),
            );
        }
        // discourse-solved's user card key.
        if crate::plugins::solved::enabled(self.settings)? {
            u.insert(
                "accepted_answers".into(),
                json!(crate::plugins::solved::solved_count(&mut *self.conn, user.id).await?),
            );
        }
        if can_edit {
            u.insert(
                "user_option".into(),
                self.private().user_option(user.id).await?,
            );
        }
        out.insert("user".into(), Value::Object(u));
        Ok(Value::Object(out))
    }

    /// users#show_card: UserCardSerializer, or HiddenProfileSerializer for
    /// a profile the viewer may not see, with `topic_post_count` when
    /// given (assign_topic_post_count). UserSerializer extends the card's
    /// serializer, so the card is show's document cut down to the card's
    /// attributes, in their order. An inactive user is `inactive_card`.
    pub async fn card(
        &mut self,
        user: &User,
        topic_post_count: Option<Value>,
    ) -> Result<Value, UsersError> {
        let mut doc = self.show(user).await?;
        let Some(Value::Object(mut full)) = doc.get_mut("user").map(Value::take) else {
            return Ok(doc);
        };
        if let Some(count) = topic_post_count {
            full.insert("topic_post_count".into(), count);
        }
        let keys = if full.get("profile_hidden") == Some(&Value::Bool(true)) {
            HIDDEN_PROFILE_KEYS
        } else {
            USER_CARD_KEYS
        };
        let mut card = Map::new();
        for key in keys {
            if let Some(value) = full.remove(*key) {
                card.insert((*key).into(), value);
            }
        }
        doc["user"] = Value::Object(card);
        Ok(doc)
    }

    /// InactiveUserSerializer, for a viewer who isn't staff.
    pub async fn inactive_card(
        &mut self,
        user: &User,
        topic_post_count: Option<Value>,
    ) -> Result<Value, UsersError> {
        let mut u = Map::new();
        u.insert("id".into(), json!(user.id));
        u.insert("username".into(), json!(user.username));
        if self.settings.get("enable_names")?.truthy() {
            u.insert("name".into(), json!(user.name));
        }
        u.insert(
            "avatar_template".into(),
            json!(self.avatar_template(&user.lookup_user()).await?),
        );
        u.insert("inactive".into(), json!(true));
        if let Some(count) = topic_post_count {
            u.insert("topic_post_count".into(), count);
        }
        Ok(json!({ "user": u }))
    }

    /// assign_topic_post_count: `{topic_id => count}` of the user's posts
    /// in the topic the viewer may see (Post.secured), or None.
    pub async fn topic_post_count(
        &mut self,
        user: &User,
        topic_id: i32,
    ) -> Result<Option<Value>, UsersError> {
        if topic_id == 0 {
            return Ok(None);
        }
        let g = self.guardian;
        let Some(topic) =
            crate::topic_guardian::TopicCtx::load(&mut *self.conn, self.settings, g, topic_id)
                .await?
        else {
            return Ok(None);
        };
        let secure = g
            .secure_category_ids(&mut *self.conn, self.settings)
            .await?;
        if !g.can_see_topic(self.settings, &topic, true, &secure)? {
            return Ok(None);
        }
        let secured = g
            .visible_posts_clause(&mut *self.conn, self.settings, "posts")
            .await?
            .unwrap_or_else(|| "TRUE".to_string());
        let count: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM posts WHERE topic_id = $1 AND user_id = $2 \
             AND deleted_at IS NULL AND {secured}"
        ))
        .bind(topic_id)
        .bind(user.id)
        .fetch_one(&mut *self.conn)
        .await?;
        Ok(Some(json!({ topic_id.to_string(): count })))
    }

    fn private(&mut self) -> crate::user_private::Private<'_> {
        crate::user_private::Private {
            conn: &mut *self.conn,
            settings: self.settings,
            guardian: self.guardian,
            auth_token: self.auth_token,
            i18n: self.i18n,
        }
    }

    /// `can_send_private_message?(target)` for a user target.
    fn can_send_private_message_to(&self, target: &User) -> Result<bool, UsersError> {
        let g = self.guardian;
        if !g.can_send_private_messages(self.settings)? {
            return Ok(false);
        }
        let target_staff = target.admin || target.moderator;
        Ok(
            (g.is_staff() || target.allow_private_messages.unwrap_or(true))
                && (g.is_staff() || !target.suspended())
                && (!g.is_silenced() || target_staff),
        )
    }

    /// Whether the viewer ignores or muted the target.
    /// `suspend_reason` / `silence_reason`: the latest penalty record's
    /// details through `User.sanitize_staff_reason`, first line. Reasons
    /// with markup would need the sanitizer, not ported.
    async fn penalty_reason(&mut self, user_id: i32, action: i32) -> Result<Value, UsersError> {
        let details: Option<Option<String>> = sqlx::query_scalar(
            "SELECT details FROM user_histories WHERE target_user_id = $1 AND action = $2 \
             ORDER BY id DESC LIMIT 1",
        )
        .bind(user_id)
        .bind(action)
        .fetch_optional(&mut *self.conn)
        .await?;
        let Some(Some(details)) = details else {
            return Ok(Value::Null);
        };
        if crate::ruby::is_blank(&details) {
            return Ok(Value::Null);
        }
        if details.contains(['<', '>', '&', '"', '\'']) {
            return Err(Unsupported("penalty reasons with markup (sanitize_staff_reason)").into());
        }
        Ok(json!(details.split('\n').next().unwrap_or_default()))
    }

    /// UserSerializer's `own_settings` and `staff_only_settings` (with
    /// `staff_only_user_fields`) for an editor of the user.
    /// `viewer_can_edit_username` is the viewer's can_edit_username?.
    async fn staff_only(
        &mut self,
        user: &User,
        viewer_can_edit_username: bool,
    ) -> Result<StaffOnly, UsersError> {
        let g = self.guardian;
        let s = self.settings;
        let me = g.is_me(user.id);
        // own_settings: each check with the viewed user's own guardian.
        let target_guardian;
        let own_g = if me {
            g
        } else {
            let target = crate::session::current::SessionUser::load(&mut *self.conn, user.id)
                .await?
                .ok_or(Unsupported("a user serialized without its row"))?;
            target_guardian = crate::guardian::Guardian::for_user(&mut *self.conn, &target).await?;
            &target_guardian
        };
        let target_staff = user.admin || user.moderator;
        // Guardian#can_edit_username?(user) as the user.
        let period = s.get("username_change_period")?.to_i();
        let own_username = !s.get("auth_overrides_username")?.truthy()
            && (target_staff
                || (period > 0
                    && user.created_at
                        > crate::clock::now_naive() - chrono::Duration::days(period)));
        let own = [
            own_username,
            target_staff || own_g.in_setting_groups(s, "profile_background_allowed_groups")?,
            target_staff || own_g.in_setting_groups(s, "user_card_background_allowed_groups")?,
            own_g.can_ignore_users(s)?,
            own_g.can_mute_users(),
            own_g.can_send_private_messages(s)?,
        ];
        if !g.is_staff() || me {
            return Ok(StaffOnly {
                own,
                staff_only: Vec::new(),
                user_fields: Vec::new(),
            });
        }
        // The rules' checks as the viewer.
        let viewer = [
            viewer_can_edit_username,
            true,
            true,
            g.can_ignore_users(s)?,
            g.can_mute_users(),
            g.can_send_private_messages(s)?,
        ];
        // restricted_to_staff?: the setting's groups are staff groups only.
        let staff_groups_only = |name: &str| -> Result<bool, UsersError> {
            Ok(s.group_ids(name)?
                .iter()
                .all(|id| STAFF_GROUP_IDS.contains(id)))
        };
        let (allow_pms, allowed_pm_users): (bool, bool) = sqlx::query_as(
            "SELECT COALESCE(allow_private_messages, true), COALESCE(enable_allowed_pm_users, false) \
             FROM users LEFT JOIN user_options ON user_options.user_id = users.id WHERE users.id = $1",
        )
        .bind(user.id)
        .fetch_one(&mut *self.conn)
        .await?;
        let ignores: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM ignored_users WHERE user_id = $1)")
                .bind(user.id)
                .fetch_one(&mut *self.conn)
                .await?;
        let mut staff_only = Vec::new();
        for setting in StaffOnlySetting::ALL {
            let restricted = match setting {
                StaffOnlySetting::ProfileHeader => {
                    staff_groups_only("profile_background_allowed_groups")?
                        && user.profile_background_upload_id.is_none()
                }
                StaffOnlySetting::CardBackground => {
                    staff_groups_only("user_card_background_allowed_groups")?
                        && user.card_background_upload_id.is_none()
                }
                StaffOnlySetting::IgnoredUsers => {
                    staff_groups_only("ignore_allowed_groups")? && !ignores
                }
                StaffOnlySetting::PrivateMessages => {
                    staff_groups_only("personal_message_enabled_groups")?
                        && allow_pms
                        && !allowed_pm_users
                }
                StaffOnlySetting::Username | StaffOnlySetting::MutedUsers => false,
            };
            if restricted || own[setting as usize] || !viewer[setting as usize] {
                continue;
            }
            staff_only.push(setting);
        }
        // staff_only_user_fields: the fields the user may not edit.
        let user_fields = if target_staff {
            Vec::new()
        } else {
            sqlx::query_scalar::<_, i32>(
                "SELECT id FROM user_fields WHERE NOT editable ORDER BY id",
            )
            .fetch_all(&mut *self.conn)
            .await?
            .into_iter()
            .map(|id| format!("user_field_{id}"))
            .collect()
        };
        Ok(StaffOnly {
            own,
            staff_only,
            user_fields,
        })
    }

    async fn ignored_and_muted(&mut self, target_id: i32) -> Result<(bool, bool), UsersError> {
        let Some(uid) = self.guardian.user_id() else {
            return Ok((false, false));
        };
        Ok(sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM ignored_users WHERE user_id = $1 AND ignored_user_id = $2), \
                    EXISTS (SELECT 1 FROM muted_users WHERE user_id = $1 AND muted_user_id = $2)",
        )
        .bind(uid)
        .bind(target_id)
        .fetch_one(&mut *self.conn)
        .await?)
    }

    async fn group_name(&mut self, id: Option<i32>) -> Result<Option<String>, UsersError> {
        let Some(id) = id else {
            return Ok(None);
        };
        Ok(sqlx::query_scalar("SELECT name FROM groups WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *self.conn)
            .await?)
    }

    async fn upload_url(&mut self, id: Option<i32>) -> Result<Option<String>, UsersError> {
        let Some(id) = id else {
            return Ok(None);
        };
        if self.urls.config.globals.cdn_url().is_some() {
            return Err(Unsupported("profile uploads behind a CDN").into());
        }
        Ok(sqlx::query_scalar("SELECT url FROM uploads WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *self.conn)
            .await?)
    }

    /// `User#user_fields(guardian.allowed_user_field_ids(user))`: every
    /// field for staff and the user, else those shown on the profile or
    /// card, keyed by id. `field_type` is the legacy varchar Rails ignores
    /// (rows it creates leave it NULL); the type is `field_type_enum`
    /// (confirm = 1), whose value is the custom field read as a boolean.
    /// No ORDER BY: Rails' pluck has none, so the keys follow the scan.
    async fn user_fields(
        &mut self,
        user_id: i32,
        staff_or_me: bool,
    ) -> Result<Map<String, Value>, UsersError> {
        let fields: Vec<(i32, i32)> = sqlx::query_as(if staff_or_me {
            "SELECT id, field_type_enum FROM user_fields"
        } else {
            "SELECT id, field_type_enum FROM user_fields WHERE show_on_profile OR show_on_user_card"
        })
        .fetch_all(&mut *self.conn)
        .await?;
        let mut out = Map::new();
        for (id, field_type) in fields {
            let value =
                crate::user_fields::custom_field_value(&mut *self.conn, user_id, id).await?;
            let value = if field_type == 1 {
                json!(
                    value
                        .as_str()
                        .is_some_and(|v| crate::user_fields::CUSTOM_FIELD_TRUE.contains(&v))
                )
            } else {
                value
            };
            out.insert(id.to_string(), value);
        }
        Ok(out)
    }

    /// `custom_fields`: the names `User.allowed_user_custom_fields(scope)`
    /// gives (the public ones, and for staff the staff ones and those the
    /// enabled plugins allow), each with its first value.
    async fn custom_fields(
        &mut self,
        g: &crate::guardian::Guardian,
        user_id: i32,
    ) -> Result<Value, UsersError> {
        let mut out = Map::new();
        let mut names = crate::review_list::allowed_user_custom_fields(self.settings, g)?;
        let mut seen = std::collections::HashSet::new();
        names.retain(|n| seen.insert(n.clone()));
        for name in names {
            let value: Option<String> = sqlx::query_scalar(
                "SELECT value FROM user_custom_fields WHERE user_id = $1 AND name = $2 ORDER BY id LIMIT 1",
            )
            .bind(user_id)
            .bind(&name)
            .fetch_optional(&mut *self.conn)
            .await?;
            if let Some(v) = value {
                out.insert(name, json!(v));
            }
        }
        Ok(Value::Object(out))
    }

    /// `UserStat#recent_time_read`: the last 60 days of visits.
    async fn recent_time_read(&mut self, user_id: i32) -> Result<i64, UsersError> {
        Ok(sqlx::query_scalar(
            "SELECT COALESCE(SUM(time_read), 0)::bigint FROM user_visits \
             WHERE user_id = $1 AND visited_at >= now() - interval '60 days'",
        )
        .bind(user_id)
        .fetch_one(&mut *self.conn)
        .await?)
    }

    /// `invited_by`: the inviter of the invite redeemed at sign-up, as a
    /// BasicUser.
    async fn invited_by(&mut self, user: &User) -> Result<Value, UsersError> {
        let inviter: Option<i32> = sqlx::query_scalar(
            "SELECT invites.invited_by_id FROM invites \
             JOIN invited_users ON invited_users.invite_id = invites.id \
             WHERE invited_users.user_id = $1 AND invited_users.redeemed_at <= $2 \
             ORDER BY invites.id LIMIT 1",
        )
        .bind(user.id)
        .bind(user.created_at + chrono::Duration::seconds(5))
        .fetch_optional(&mut *self.conn)
        .await?;
        let Some(id) = inviter else {
            return Ok(Value::Null);
        };
        let users = self.list().user_lookup_for(&[id]).await?;
        let Some(u) = users.get(&id) else {
            return Ok(Value::Null);
        };
        let mut out = Map::new();
        out.insert("id".into(), json!(u.id));
        out.insert("username".into(), json!(u.username));
        if self.settings.get("enable_names")?.truthy() {
            out.insert("name".into(), json!(u.name));
        }
        let template = self.avatar_template(u).await?;
        out.insert("avatar_template".into(), json!(template));
        Ok(Value::Object(out))
    }

    /// `User#featured_user_badges(limit)`: one row per badge with the grant
    /// count, by featured rank; each serialized (UserBadgeSerializer) with
    /// its badge, badge type and users side-loaded. With `summary`,
    /// UserSummarySerializer::BadgeSerializer's `is_favorite` too.
    async fn featured_badges(
        &mut self,
        user_id: i32,
        rank_limit: i64,
        summary: bool,
        side: &mut SideLoads,
    ) -> Result<Vec<Value>, UsersError> {
        let rows: Vec<UserBadgeRow> = sqlx::query_as(
            "SELECT MAX(user_badges.id) AS id, MAX(user_badges.badge_id) AS badge_id, \
                    MAX(user_badges.user_id) AS user_id, MAX(user_badges.granted_at) AS granted_at, \
                    MAX(user_badges.granted_by_id) AS granted_by_id, \
                    MAX(user_badges.created_at) AS created_at, COUNT(*) AS count, \
                    MAX(user_badges.post_id) AS post_id, \
                    BOOL_OR(user_badges.is_favorite) AS is_favorite \
             FROM user_badges \
             WHERE user_badges.user_id = $1 \
             AND (user_badges.badge_id IN (SELECT id FROM badges WHERE enabled)) \
             AND (featured_rank <= $2) \
             GROUP BY user_badges.badge_id, user_badges.user_id \
             ORDER BY MAX(featured_rank) ASC",
        )
        .bind(user_id)
        .bind(rank_limit as i32)
        .fetch_all(&mut *self.conn)
        .await?;
        let mut out = Vec::new();
        for row in rows {
            let mut ub = self.user_badge(&row, side).await?;
            if summary && let Value::Object(map) = &mut ub {
                // An attribute: before the associations' ids.
                let at = map.keys().position(|k| k == "badge_id");
                let at = at.unwrap_or(map.len());
                map.shift_insert(at, "is_favorite".into(), json!(row.is_favorite));
            }
            out.push(ub);
        }
        Ok(out)
    }

    async fn user_badge(
        &mut self,
        row: &UserBadgeRow,
        side: &mut SideLoads,
    ) -> Result<Value, UsersError> {
        let mut ub = Map::new();
        ub.insert("id".into(), json!(row.id));
        ub.insert("granted_at".into(), json!(time_json(row.granted_at)));
        ub.insert("created_at".into(), json!(time_json(row.created_at)));
        ub.insert("count".into(), json!(row.count));
        // UserBadgePostAndTopicAttributesMixin: admins see the post and
        // topic of a grant (others would need allowed topic ids, never
        // passed here).
        let mut topic_id: Option<i32> = None;
        if self.guardian.is_admin()
            && let Some(post_id) = row.post_id
        {
            let post: Option<(i32, i32, bool)> = sqlx::query_as(
                    "SELECT p.post_number, p.topic_id, b.show_posts FROM posts p JOIN badges b ON b.id = $2 \
                     WHERE p.id = $1 AND p.deleted_at IS NULL",
                )
                .bind(post_id)
                .bind(row.badge_id)
                .fetch_optional(&mut *self.conn)
                .await?;
            if let Some((post_number, tid, true)) = post {
                ub.insert("post_id".into(), json!(post_id));
                ub.insert("post_number".into(), json!(post_number));
                topic_id = Some(tid);
            }
        }
        ub.insert("badge_id".into(), json!(row.badge_id));
        ub.insert("user_id".into(), json!(row.user_id));
        ub.insert("granted_by_id".into(), json!(row.granted_by_id));
        if let Some(tid) = topic_id {
            let topic: Option<(String, Option<String>, Option<String>, i32)> = sqlx::query_as(
                "SELECT title, fancy_title, slug, posts_count FROM topics WHERE id = $1 AND deleted_at IS NULL",
            )
            .bind(tid)
            .fetch_optional(&mut *self.conn)
            .await?;
            if let Some((title, fancy, slug, posts_count)) = topic {
                ub.insert("topic_id".into(), json!(tid));
                if !side.topic_ids.contains(&tid) {
                    side.topic_ids.push(tid);
                    side.topics.push(json!({
                        "fancy_title": fancy.unwrap_or_else(|| title.clone()),
                        "id": tid, "title": title, "slug": slug, "posts_count": posts_count,
                    }));
                }
            }
        }

        if !side.badge_ids.contains(&row.badge_id) {
            let badge = BadgeRow::load(&mut *self.conn, row.badge_id).await?;
            side.badge_ids.push(row.badge_id);
            side.badges.push(badge_json(
                self.i18n,
                self.settings,
                self.urls,
                self.base_path,
                &badge,
                false,
                None,
            )?);
            if !side.badge_type_ids.contains(&badge.badge_type_id) {
                side.badge_type_ids.push(badge.badge_type_id);
                side.badge_types
                    .push(badge_type_json(badge.badge_type_id, &badge.badge_type_name));
            }
        }
        for id in [row.user_id, row.granted_by_id] {
            if side.user_ids.contains(&id) {
                continue;
            }
            let users = self.list().user_lookup_for(&[id]).await?;
            let Some(u) = users.get(&id) else {
                continue;
            };
            let groups = crate::groups::load(
                &mut *self.conn,
                &[u.primary_group_id, u.flair_group_id]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>(),
            )
            .await?;
            let logo = self.list().logo_small_url().await?;
            let json = self.list().serialize_user(u, logo.as_deref(), &groups)?;
            side.user_ids.push(id);
            side.users.push(json);
        }
        Ok(Value::Object(ub))
    }

    /// users#summary: `{topics, [badges, badge_types, users], user_summary}`.
    pub async fn summary(&mut self, user: &User) -> Result<Value, UsersError> {
        // Topic.secured(guardian): the viewer's secure categories too.
        let secure = self
            .guardian
            .secure_category_ids(&mut *self.conn, self.settings)
            .await?
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let secured = format!(
            "topics.deleted_at IS NULL AND (topics.category_id IS NULL OR topics.category_id IN \
             (SELECT id FROM categories WHERE NOT read_restricted OR id = ANY(ARRAY[{secure}]::int[])))"
        );
        let listable_visible = "topics.deleted_at IS NULL AND topics.archetype != 'private_message' AND topics.visible = TRUE";
        let post_query = format!(
            "FROM posts JOIN topics ON topics.deleted_at IS NULL AND topics.id = posts.topic_id \
             WHERE posts.deleted_at IS NULL AND posts.post_type IN (1) AND {listable_visible} AND {secured} \
             AND posts.user_id = $1"
        );
        let mut side = SideLoads::default();
        let mut topic_ids: Vec<i32> = Vec::new();
        let mut topics: Vec<Value> = Vec::new();

        // topics: the user's own, most liked first.
        let own: Vec<SummaryTopic> = sqlx::query_as(&format!(
            "SELECT {SUMMARY_TOPIC_COLUMNS} FROM topics WHERE {secured} AND {listable_visible} \
             AND topics.user_id = $1 ORDER BY like_count DESC, created_at DESC LIMIT $2"
        ))
        .bind(user.id)
        .bind(MAX_SUMMARY_RESULTS)
        .fetch_all(&mut *self.conn)
        .await?;
        let own_ids: Vec<i32> = own.iter().map(|t| t.id).collect();
        for t in &own {
            if !topic_ids.contains(&t.id) {
                topic_ids.push(t.id);
                topics.push(self.summary_topic(t)?);
            }
        }

        // replies: side-load their topics too.
        let replies: Vec<(i32, i32, NaiveDateTime, i32)> = sqlx::query_as(&format!(
            "SELECT posts.post_number, posts.like_count, posts.created_at, posts.topic_id {post_query} \
             AND (post_number > 1) ORDER BY posts.like_count DESC, posts.created_at DESC LIMIT $2"
        ))
        .bind(user.id)
        .bind(MAX_SUMMARY_RESULTS)
        .fetch_all(&mut *self.conn)
        .await?;
        let mut replies_json = Vec::new();
        for (post_number, like_count, created_at, topic_id) in &replies {
            replies_json.push(json!({
                "post_number": post_number,
                "like_count": like_count,
                "created_at": time_json(*created_at),
                "topic_id": topic_id,
            }));
            self.side_load_topic(*topic_id, &mut topic_ids, &mut topics)
                .await?;
        }

        // links
        let links: Vec<(String, Option<String>, i32, i32, i32)> = sqlx::query_as(&format!(
            "SELECT topic_links.url, topic_links.title, topic_links.clicks, posts.post_number, topic_links.topic_id \
             FROM topic_links \
             INNER JOIN topics ON topics.deleted_at IS NULL AND topics.id = topic_links.topic_id \
             INNER JOIN posts ON posts.deleted_at IS NULL AND posts.id = topic_links.post_id \
             WHERE posts.user_id = $1 AND posts.hidden = FALSE AND posts.post_type IN (1, 2, 3) \
             AND {listable_visible} AND {secured} \
             AND topic_links.user_id = $1 AND topic_links.internal = FALSE \
             AND topic_links.reflection = FALSE AND topic_links.quote = FALSE \
             ORDER BY clicks DESC, topic_links.created_at DESC LIMIT $2"
        ))
        .bind(user.id)
        .bind(MAX_SUMMARY_RESULTS)
        .fetch_all(&mut *self.conn)
        .await?;
        let mut links_json = Vec::new();
        for (url, title, clicks, post_number, topic_id) in &links {
            links_json.push(json!({
                "url": url,
                "title": title,
                "clicks": clicks,
                "post_number": post_number,
                "topic_id": topic_id,
            }));
            self.side_load_topic(*topic_id, &mut topic_ids, &mut topics)
                .await?;
        }

        let liked_join = format!(
            "FROM user_actions \
             INNER JOIN topics ON topics.deleted_at IS NULL AND topics.id = user_actions.target_topic_id \
             INNER JOIN posts ON posts.deleted_at IS NULL AND posts.id = user_actions.target_post_id \
             WHERE {listable_visible} AND {secured}"
        );
        let most_liked_by: Vec<(i32, i64)> = sqlx::query_as(&format!(
            "SELECT user_actions.acting_user_id, COUNT(*) {liked_join} \
             AND user_actions.user_id = $1 AND user_actions.action_type = {WAS_LIKED} \
             GROUP BY user_actions.acting_user_id ORDER BY COUNT(*) DESC LIMIT $2"
        ))
        .bind(user.id)
        .bind(MAX_SUMMARY_RESULTS)
        .fetch_all(&mut *self.conn)
        .await?;
        let most_liked: Vec<(i32, i64)> = sqlx::query_as(&format!(
            "SELECT user_actions.user_id, COUNT(*) {liked_join} \
             AND user_actions.action_type = {WAS_LIKED} AND user_actions.acting_user_id = $1 \
             GROUP BY user_actions.user_id ORDER BY COUNT(*) DESC LIMIT $2"
        ))
        .bind(user.id)
        .bind(MAX_SUMMARY_RESULTS)
        .fetch_all(&mut *self.conn)
        .await?;
        let most_replied: Vec<(i32, i64)> = sqlx::query_as(&format!(
            "SELECT replies.user_id, COUNT(*) FROM posts \
             INNER JOIN topics topics_posts ON topics_posts.deleted_at IS NULL AND topics_posts.id = posts.topic_id \
             JOIN posts replies ON posts.topic_id = replies.topic_id AND posts.reply_to_post_number = replies.post_number \
             JOIN topics ON replies.topic_id = topics.id AND topics.archetype <> 'private_message' AND replies.post_type IN (1) \
             WHERE posts.deleted_at IS NULL AND posts.post_type IN (1) AND {listable_visible} AND {secured} \
             AND posts.user_id = $1 AND (replies.user_id <> posts.user_id) \
             GROUP BY replies.user_id ORDER BY COUNT(*) DESC LIMIT $2"
        ))
        .bind(user.id)
        .bind(MAX_SUMMARY_RESULTS)
        .fetch_all(&mut *self.conn)
        .await?;
        let most_liked_by_json = self.users_with_counts(&most_liked_by).await?;
        let most_liked_json = self.users_with_counts(&most_liked).await?;
        let most_replied_json = self.users_with_counts(&most_replied).await?;

        let badges = if self.settings.get("enable_badges")?.truthy() {
            Some(
                self.featured_badges(user.id, MAX_BADGES, true, &mut side)
                    .await?,
            )
        } else {
            None
        };

        // top_categories
        let ids: Vec<Option<i32>> = sqlx::query_scalar(&format!(
            "SELECT topics.category_id {post_query} GROUP BY topics.category_id ORDER BY count(*) DESC LIMIT $2"
        ))
        .bind(user.id)
        .bind(MAX_SUMMARY_RESULTS)
        .fetch_all(&mut *self.conn)
        .await?;
        let ids: Vec<i32> = ids.into_iter().flatten().collect();
        let mut top_categories = Vec::new();
        if !ids.is_empty() {
            let rows: Vec<TopCategory> = sqlx::query_as(
                "SELECT id, name, color, text_color, style_type, icon, emoji, slug, read_restricted, \
                        parent_category_id FROM categories WHERE id = ANY($1)",
            )
            .bind(&ids)
            .fetch_all(&mut *self.conn)
            .await?;
            let post_counts: Vec<(Option<i32>, i64)> = sqlx::query_as(&format!(
                "SELECT topics.category_id, COUNT(*) {post_query} AND (post_number > 1) \
                 AND (topics.category_id = ANY($2)) GROUP BY topics.category_id"
            ))
            .bind(user.id)
            .bind(&ids)
            .fetch_all(&mut *self.conn)
            .await?;
            let topic_counts: Vec<(Option<i32>, i64)> = sqlx::query_as(&format!(
                "SELECT category_id, COUNT(*) FROM topics WHERE {listable_visible} AND {secured} \
                 AND (topics.category_id = ANY($2)) AND topics.user_id = $1 GROUP BY topics.category_id"
            ))
            .bind(user.id)
            .bind(&ids)
            .fetch_all(&mut *self.conn)
            .await?;
            let count = |list: &[(Option<i32>, i64)], id: i32| {
                list.iter()
                    .find(|(c, _)| *c == Some(id))
                    .map(|(_, n)| *n)
                    .unwrap_or(0)
            };
            let mut entries: Vec<(i64, Value)> = rows
                .iter()
                .map(|c| {
                    let topic_count = count(&topic_counts, c.id);
                    let post_count = count(&post_counts, c.id);
                    (
                        topic_count + post_count,
                        json!({
                            "topic_count": topic_count,
                            "post_count": post_count,
                            "id": c.id,
                            "name": c.name,
                            "color": c.color,
                            "text_color": c.text_color,
                            "style_type": crate::categories::style_type(c.style_type),
                            "icon": c.icon,
                            "emoji": c.emoji,
                            "slug": c.slug,
                            "read_restricted": c.read_restricted,
                            "parent_category_id": c.parent_category_id,
                        }),
                    )
                })
                .collect();
            // sort_by { -(post_count + topic_count) }, stable under glibc's
            // qsort_r (a merge sort) as Ruby calls it: ties keep the order
            // the categories came in, which Category.where(id:).pluck leaves
            // to the plan (no ORDER BY), so the table's physical order.
            entries.sort_by_key(|(total, _)| -total);
            top_categories = entries.into_iter().map(|(_, v)| v).collect();
        }

        // The badges' topics join the summary's under the one root key, as
        // AMS's merge_association does: appended, the first of each id kept.
        // discourse-solved's keys on the summary's topics
        // (UserSummarySerializer::TopicSerializer), not on badges' topics.
        if crate::plugins::solved::enabled(self.settings)? {
            let ids: Vec<i32> = topics
                .iter()
                .filter_map(|t| t["id"].as_i64().map(|id| id as i32))
                .collect();
            let answered = crate::plugins::solved::answered_topics(&mut *self.conn, &ids).await?;
            let facts: Vec<crate::plugins::solved::TopicFacts> = sqlx::query_as(
                "SELECT id, user_id, category_id, archetype, closed, archived, \
                        deleted_at IS NOT NULL AS deleted FROM topics WHERE id = ANY($1)",
            )
            .bind(&ids)
            .fetch_all(&mut *self.conn)
            .await?;
            for topic in topics.iter_mut() {
                let id = topic["id"].as_i64().unwrap_or(0) as i32;
                let (Some(f), Some(map)) =
                    (facts.iter().find(|f| f.id == id), topic.as_object_mut())
                else {
                    continue;
                };
                crate::plugins::solved::topic_list_keys(
                    &mut *self.conn,
                    self.settings,
                    f,
                    answered.contains(&id),
                    None,
                    map,
                )
                .await?;
            }
        }
        for topic in side.topics.drain(..) {
            let id = topic["id"].as_i64().unwrap_or(0) as i32;
            if !topic_ids.contains(&id) {
                topic_ids.push(id);
                topics.push(topic);
            }
        }
        let mut out = Map::new();
        out.insert("topics".into(), Value::Array(topics));
        if !side.badges.is_empty() {
            out.insert("badges".into(), Value::Array(side.badges.clone()));
            out.insert("badge_types".into(), Value::Array(side.badge_types.clone()));
            out.insert("users".into(), Value::Array(side.users.clone()));
        }
        let mut s = Map::new();
        s.insert("likes_given".into(), json!(user.likes_given.unwrap_or(0)));
        s.insert(
            "likes_received".into(),
            json!(user.likes_received.unwrap_or(0)),
        );
        s.insert(
            "topics_entered".into(),
            json!(user.topics_entered.unwrap_or(0)),
        );
        s.insert(
            "posts_read_count".into(),
            json!(user.posts_read_count.unwrap_or(0)),
        );
        s.insert("days_visited".into(), json!(user.days_visited.unwrap_or(0)));
        s.insert("topic_count".into(), json!(user.topic_count.unwrap_or(0)));
        s.insert("post_count".into(), json!(user.post_count.unwrap_or(0)));
        s.insert("time_read".into(), json!(user.time_read.unwrap_or(0)));
        s.insert(
            "recent_time_read".into(),
            json!(self.recent_time_read(user.id).await?),
        );
        // For the user themself.
        if self.guardian.user_id() == Some(user.id) {
            let count = crate::bookmarks::Bookmarks {
                conn: &mut *self.conn,
                settings: self.settings,
                i18n: self.i18n,
                guardian: self.guardian,
                urls: self.urls,
            }
            .count_all(user.id)
            .await?;
            s.insert("bookmark_count".into(), json!(count));
        }
        s.insert("can_see_summary_stats".into(), json!(true));
        s.insert(
            "can_see_user_actions".into(),
            json!(self.can_see_actions(user, &[])?),
        );
        s.insert("topic_ids".into(), json!(own_ids));
        s.insert("replies".into(), Value::Array(replies_json));
        s.insert("links".into(), Value::Array(links_json));
        s.insert(
            "most_liked_by_users".into(),
            Value::Array(most_liked_by_json),
        );
        s.insert("most_liked_users".into(), Value::Array(most_liked_json));
        s.insert(
            "most_replied_to_users".into(),
            Value::Array(most_replied_json),
        );
        if let Some(b) = badges {
            s.insert("badges".into(), Value::Array(b));
        }
        s.insert("top_categories".into(), Value::Array(top_categories));
        // discourse-solved's summary key.
        if crate::plugins::solved::enabled(self.settings)? {
            s.insert(
                "solved_count".into(),
                json!(crate::plugins::solved::solved_count(&mut *self.conn, user.id).await?),
            );
        }
        out.insert("user_summary".into(), Value::Object(s));
        Ok(Value::Object(out))
    }

    async fn side_load_topic(
        &mut self,
        topic_id: i32,
        topic_ids: &mut Vec<i32>,
        topics: &mut Vec<Value>,
    ) -> Result<(), UsersError> {
        if topic_ids.contains(&topic_id) {
            return Ok(());
        }
        let t: Option<SummaryTopic> = sqlx::query_as(&format!(
            "SELECT {SUMMARY_TOPIC_COLUMNS} FROM topics WHERE topics.id = $1"
        ))
        .bind(topic_id)
        .fetch_optional(&mut *self.conn)
        .await?;
        if let Some(t) = t {
            topic_ids.push(topic_id);
            topics.push(self.summary_topic(&t)?);
        }
        Ok(())
    }

    /// UserSummarySerializer::TopicSerializer
    fn summary_topic(&self, t: &SummaryTopic) -> Result<Value, UsersError> {
        let Some(fancy_title) = &t.fancy_title else {
            return Err(Unsupported("topics without a stored fancy_title").into());
        };
        Ok(json!({
            "fancy_title": fancy_title,
            "id": t.id,
            "title": t.title,
            "slug": t.slug,
            "posts_count": t.posts_count,
            "category_id": t.category_id,
            "like_count": t.like_count,
            "created_at": time_json(t.created_at),
        }))
    }

    /// `user_counts` + UserWithCountSerializer: users missing from the
    /// lookup are dropped; ordered by count.
    async fn users_with_counts(&mut self, counts: &[(i32, i64)]) -> Result<Vec<Value>, UsersError> {
        if counts.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<i32> = counts.iter().map(|(id, _)| *id).collect();
        let users = self.list().user_lookup_for(&ids).await?;
        let group_ids: Vec<i32> = users
            .values()
            .flat_map(|u| [u.primary_group_id, u.flair_group_id])
            .flatten()
            .collect();
        let groups = crate::groups::load(&mut *self.conn, &group_ids).await?;
        let enable_names = self.settings.get("enable_names")?.truthy();
        let mut out = Vec::new();
        for (id, count) in counts {
            let Some(u) = users.get(id) else {
                continue;
            };
            let mut j = Map::new();
            j.insert("id".into(), json!(u.id));
            j.insert("username".into(), json!(u.username));
            if enable_names {
                j.insert("name".into(), json!(u.name));
            }
            j.insert("count".into(), json!(count));
            // The class-level template: the system user gets no logo here.
            j.insert(
                "avatar_template".into(),
                json!(avatar::class_avatar_template(
                    self.urls,
                    &u.username,
                    u.uploaded_avatar_id
                )?),
            );
            j.insert("admin".into(), json!(u.admin));
            j.insert("moderator".into(), json!(u.moderator));
            j.insert("trust_level".into(), json!(u.trust_level));
            let flair = u.flair_group_id.and_then(|g| groups.get(&g));
            j.insert("flair_name".into(), json!(flair.map(|g| g.name.clone())));
            j.insert(
                "flair_url".into(),
                json!(flair.map(|g| g.flair_url()).transpose()?.flatten()),
            );
            j.insert(
                "flair_bg_color".into(),
                json!(flair.and_then(|g| g.flair_bg_color.clone())),
            );
            j.insert(
                "flair_color".into(),
                json!(flair.and_then(|g| g.flair_color.clone())),
            );
            j.insert(
                "primary_group_name".into(),
                json!(
                    u.primary_group_id
                        .and_then(|g| groups.get(&g))
                        .map(|g| g.name.clone())
                ),
            );
            out.push(Value::Object(j));
        }
        Ok(out)
    }

    /// `guardian.can_see_user_actions?(user, action_types)`
    pub fn can_see_actions(&self, user: &User, action_types: &[i32]) -> Result<bool, SettingError> {
        if self.guardian.is_me(user.id) || self.guardian.is_admin() {
            return Ok(true);
        }
        Ok(!self.settings.get("hide_user_activity_tab")?.truthy()
            && !action_types.iter().any(|t| PRIVATE_TYPES.contains(t)))
    }

    /// `UserAction.stream`
    pub(crate) async fn stream(
        &mut self,
        user: &User,
        q: &ActionQuery<'_>,
    ) -> Result<Vec<ActionRow>, UsersError> {
        let mut sql = String::from(
            "SELECT a.id, t.title, t.slug, a.action_type, a.created_at, t.id AS topic_id, \
                    t.closed AS topic_closed, t.archived AS topic_archived, \
                    a.user_id AS target_user_id, au.name AS target_name, au.username AS target_username, \
                    coalesce(p.post_number, 1) AS post_number, p.id AS post_id, p.reply_to_post_number, \
                    pu.username, pu.name, pu.id AS user_id, pu.uploaded_avatar_id, \
                    u.id AS acting_user_id, u.name AS acting_name, u.username AS acting_username, \
                    u.uploaded_avatar_id AS acting_uploaded_avatar_id, \
                    coalesce(p.cooked, p2.cooked) AS cooked, \
                    CASE WHEN coalesce(p.deleted_at, p2.deleted_at, t.deleted_at) IS NULL THEN false ELSE true END AS deleted, \
                    p.hidden, p.post_type, p.action_code, pc.value AS action_code_who, \
                    pc2.value AS action_code_path, p.edit_reason, t.category_id \
             FROM user_actions AS a \
             JOIN topics t ON t.id = a.target_topic_id \
             LEFT JOIN posts p ON p.id = a.target_post_id \
             JOIN posts p2 ON p2.topic_id = a.target_topic_id AND p2.post_number = 1 \
             JOIN users u ON u.id = a.acting_user_id \
             JOIN users pu ON pu.id = COALESCE(p.user_id, t.user_id) \
             JOIN users au ON au.id = a.user_id \
             LEFT JOIN categories c ON c.id = t.category_id \
             LEFT JOIN post_custom_fields pc ON pc.post_id = a.target_post_id AND pc.name = 'action_code_who' \
             LEFT JOIN post_custom_fields pc2 ON pc2.post_id = a.target_post_id AND pc2.name = 'action_code_path' \
             WHERE (t.deleted_at IS NULL) \
             AND (COALESCE(p.post_type, p2.post_type) = ANY($6)) \
             AND (a.user_id = $1)",
        );
        let guardian = self.guardian;
        let viewer = guardian.user_id();
        if !guardian.can_delete_all_posts_and_topics(self.settings)? {
            sql.push_str(
                " AND (p.deleted_at IS NULL AND p2.deleted_at IS NULL) \
                 AND (NOT COALESCE(p.hidden, p2.hidden, false) \
                      OR CASE WHEN p.id IS NULL THEN p2.user_id ELSE p.user_id END = $7)",
            );
        }
        if !guardian.is_staff() && !guardian.is_me(user.id) {
            sql.push_str(" AND (t.visible)");
        }
        // filter_private_messages
        if !q.private_messages || !(guardian.is_admin() || guardian.is_me(user.id)) {
            sql.push_str(" AND (t.archetype <> 'private_message')");
        } else if !guardian.is_admin() {
            sql.push_str(
                " AND (t.archetype <> 'private_message' \
                 OR EXISTS (SELECT 1 FROM topic_allowed_users tu WHERE tu.topic_id = t.id AND tu.user_id = $7) \
                 OR EXISTS (SELECT 1 FROM topic_allowed_groups tg WHERE tg.topic_id = t.id AND tg.group_id IN \
                      (SELECT group_id FROM group_users gu WHERE gu.user_id = $7)))",
            );
        }
        // filter_ignored_users
        sql.push_str(
            " AND NOT EXISTS (SELECT 1 FROM ignored_users ig \
             INNER JOIN users iu ON iu.id = ig.ignored_user_id \
             WHERE ig.user_id = $7 AND ig.ignored_user_id = a.acting_user_id AND ig.ignored_user_id <> $7)",
        );
        // filter_categories: admins see every category, others their
        // secure ones besides the open.
        if !self.guardian.is_admin() {
            let secure = self
                .guardian
                .secure_category_ids(&mut *self.conn, self.settings)
                .await?
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",");
            sql.push_str(&format!(
                " AND (c.read_restricted IS NULL OR NOT c.read_restricted \
                 OR c.id = ANY(ARRAY[{secure}]::int[]))"
            ));
        }
        if !q.action_types.is_empty() {
            sql.push_str(" AND (a.action_type = ANY($4))");
        }
        if q.acting_username.is_some() {
            sql.push_str(" AND (u.username_lower = $5)");
        }
        if !self.settings.get("enable_mentions")?.truthy() {
            sql.push_str(&format!(" AND (a.action_type <> {MENTION})"));
        }
        // discourse-reactions' user_action_stream_builder modifier: likes
        // that are a reaction's shadow aren't listed.
        if crate::plugins::reactions::enabled(self.settings)? {
            sql = sql.replacen(
                " WHERE (t.deleted_at IS NULL)",
                &format!(
                    "{} WHERE (t.deleted_at IS NULL)",
                    crate::plugins::reactions::STREAM_JOIN
                ),
                1,
            );
            sql.push_str(crate::plugins::reactions::STREAM_WHERE);
        }
        sql.push_str(" ORDER BY a.created_at DESC OFFSET $2 LIMIT $3");
        Ok(sqlx::query_as(&sql)
            .bind(user.id)
            .bind(q.offset)
            .bind(q.limit)
            .bind(q.action_types)
            .bind(q.acting_username.map(|u| u.to_lowercase()))
            .bind(guardian.visible_post_types(self.settings)?)
            .bind(viewer.unwrap_or(-2))
            .fetch_all(&mut *self.conn)
            .await?)
    }

    /// `UserAction.stream` + UserActionSerializer.
    pub async fn actions(
        &mut self,
        user: &User,
        q: &ActionQuery<'_>,
    ) -> Result<Vec<Value>, UsersError> {
        let rows = self.stream(user, q).await?;
        let enable_names = self.settings.get("enable_names")?.truthy();
        let mut out = Vec::new();
        let plugins = crate::excerpt::Plugins::from_settings(self.settings)?;
        for r in &rows {
            let mut j = Map::new();
            let cooked = r.cooked.as_deref().unwrap_or("");
            let excerpt = crate::excerpt::excerpt(
                cooked,
                300,
                &crate::excerpt::Options {
                    keep_emoji_images: true,
                    ..Default::default()
                },
                plugins,
            );
            j.insert("excerpt".into(), json!(excerpt));
            if cooked.chars().count() > 300 {
                j.insert("truncated".into(), json!(true));
            }
            j.insert("action_type".into(), json!(r.action_type));
            j.insert("created_at".into(), json!(time_json(r.created_at)));
            j.insert(
                "avatar_template".into(),
                json!(avatar::class_avatar_template(
                    self.urls,
                    &r.username,
                    r.uploaded_avatar_id
                )?),
            );
            j.insert(
                "acting_avatar_template".into(),
                json!(avatar::class_avatar_template(
                    self.urls,
                    &r.acting_username,
                    r.acting_uploaded_avatar_id
                )?),
            );
            if r.title.as_deref().is_some_and(|t| !t.is_empty()) {
                let Some(slug) = &r.slug else {
                    return Err(Unsupported("topics without a stored slug (Slug.for)").into());
                };
                j.insert("slug".into(), json!(slug));
            }
            j.insert("topic_id".into(), json!(r.topic_id));
            j.insert("target_user_id".into(), json!(r.target_user_id));
            if enable_names {
                j.insert("target_name".into(), json!(r.target_name));
            }
            j.insert("target_username".into(), json!(r.target_username));
            j.insert("post_number".into(), json!(r.post_number));
            j.insert("post_id".into(), json!(r.post_id));
            if r.action_type == REPLY {
                j.insert("reply_to_post_number".into(), json!(r.reply_to_post_number));
            }
            j.insert("username".into(), json!(r.username));
            if enable_names {
                j.insert("name".into(), json!(r.name));
            }
            j.insert("user_id".into(), json!(r.user_id));
            j.insert("acting_username".into(), json!(r.acting_username));
            if enable_names {
                j.insert("acting_name".into(), json!(r.acting_name));
            }
            j.insert("acting_user_id".into(), json!(r.acting_user_id));
            j.insert("title".into(), json!(r.title));
            j.insert("deleted".into(), json!(r.deleted));
            j.insert("hidden".into(), json!(r.hidden));
            j.insert("post_type".into(), json!(r.post_type));
            j.insert("action_code".into(), json!(r.action_code));
            if let Some(who) = &r.action_code_who {
                j.insert("action_code_who".into(), json!(who));
            }
            if let Some(path) = &r.action_code_path {
                j.insert("action_code_path".into(), json!(path));
            }
            if r.action_type == EDIT {
                j.insert("edit_reason".into(), json!(r.edit_reason));
            }
            j.insert("category_id".into(), json!(r.category_id));
            j.insert("closed".into(), json!(r.topic_closed));
            j.insert("archived".into(), json!(r.topic_archived));
            out.push(Value::Object(j));
        }
        Ok(out)
    }

    /// `UserProfileView.add(profile_id, ip, viewer_id)`: one view per
    /// profile per day per viewer (logged in) or address (anonymous), as
    /// the redis key `user-profile-view:<profile>:<date>:<viewer>` gates it
    /// for user_profile_view_duration_hours (an expiring key here, not the
    /// views already in the table); bumps `user_profiles.views`.
    pub async fn track_view(&mut self, user: &User, ip: &str) -> Result<(), UsersError> {
        let Some(profile_id) = user.profile_id else {
            return Ok(());
        };
        let hours = self
            .settings
            .get("user_profile_view_duration_hours")?
            .to_i();
        let viewer = self.guardian.user_id();
        if viewer.is_some_and(|id| id < 1) {
            return Ok(());
        }
        let today: chrono::NaiveDate = sqlx::query_scalar("SELECT now()::date")
            .fetch_one(&mut *self.conn)
            .await?;
        let who = match viewer {
            Some(id) => format!("user-{id}"),
            None => format!("ip-{ip}"),
        };
        let key = format!("user-profile-view:{profile_id}:{today}:{who}");
        if !crate::owned_schema::set_once(&mut *self.conn, &key, hours * 3600).await? {
            return Ok(());
        }
        let inserted = sqlx::query(
            "INSERT INTO user_profile_views (user_profile_id, ip_address, viewed_at, user_id) \
             VALUES ($1, CASE WHEN $3::int IS NULL THEN $2::inet END, now(), $3)",
        )
        .bind(profile_id)
        .bind(ip)
        .bind(viewer)
        .execute(&mut *self.conn)
        .await?;
        if inserted.rows_affected() == 1 {
            sqlx::query("UPDATE user_profiles SET views = views + 1 WHERE user_id = $1")
                .bind(profile_id)
                .execute(&mut *self.conn)
                .await?;
        }
        Ok(())
    }
}

#[derive(Debug, sqlx::FromRow)]
struct SummaryTopic {
    id: i32,
    title: String,
    fancy_title: Option<String>,
    slug: Option<String>,
    posts_count: i32,
    category_id: Option<i32>,
    like_count: i32,
    created_at: NaiveDateTime,
}

const SUMMARY_TOPIC_COLUMNS: &str = "topics.id, topics.title, topics.fancy_title, topics.slug, \
    topics.posts_count, topics.category_id, topics.like_count, topics.created_at";

#[derive(Debug, sqlx::FromRow)]
struct TopCategory {
    id: i32,
    name: String,
    color: String,
    text_color: String,
    style_type: i32,
    icon: Option<String>,
    emoji: Option<String>,
    slug: String,
    read_restricted: bool,
    parent_category_id: Option<i32>,
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct ActionRow {
    pub id: i32,
    pub action_type: i32,
    pub created_at: NaiveDateTime,
    pub title: Option<String>,
    slug: Option<String>,
    pub topic_id: i32,
    topic_closed: bool,
    topic_archived: bool,
    target_user_id: i32,
    target_name: Option<String>,
    pub target_username: String,
    pub post_number: i32,
    pub post_id: Option<i32>,
    reply_to_post_number: Option<i32>,
    pub username: String,
    name: Option<String>,
    user_id: i32,
    uploaded_avatar_id: Option<i32>,
    acting_user_id: i32,
    acting_name: Option<String>,
    pub acting_username: String,
    acting_uploaded_avatar_id: Option<i32>,
    pub cooked: Option<String>,
    deleted: bool,
    hidden: Option<bool>,
    post_type: Option<i32>,
    action_code: Option<String>,
    action_code_who: Option<String>,
    action_code_path: Option<String>,
    edit_reason: Option<String>,
    pub category_id: Option<i32>,
}

/// `UserSerializer#website_name`: the host without `www.` plus the path.
pub(crate) fn website_name(website: &str) -> Option<String> {
    let rest = website
        .strip_prefix("https://")
        .or_else(|| website.strip_prefix("http://"))?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if host.is_empty() {
        return None;
    }
    let host = host.strip_prefix("www.").unwrap_or(host);
    Some(format!("{host}{path}"))
}

/// `UserSerializer::STAFF_ONLY_SETTINGS`' keys, in their order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StaffOnlySetting {
    Username,
    ProfileHeader,
    CardBackground,
    IgnoredUsers,
    MutedUsers,
    PrivateMessages,
}

impl StaffOnlySetting {
    const ALL: [StaffOnlySetting; 6] = [
        StaffOnlySetting::Username,
        StaffOnlySetting::ProfileHeader,
        StaffOnlySetting::CardBackground,
        StaffOnlySetting::IgnoredUsers,
        StaffOnlySetting::MutedUsers,
        StaffOnlySetting::PrivateMessages,
    ];

    fn name(self) -> &'static str {
        match self {
            StaffOnlySetting::Username => "username",
            StaffOnlySetting::ProfileHeader => "profile_header",
            StaffOnlySetting::CardBackground => "card_background",
            StaffOnlySetting::IgnoredUsers => "ignored_users",
            StaffOnlySetting::MutedUsers => "muted_users",
            StaffOnlySetting::PrivateMessages => "private_messages",
        }
    }
}

/// `UserSerializer::STAFF_GROUP_IDS`: admins, moderators, staff.
const STAFF_GROUP_IDS: [i64; 3] = [1, 2, 3];

/// What UserSerializer works out once for an editor of the user.
struct StaffOnly {
    /// `own_settings`, by StaffOnlySetting.
    own: [bool; 6],
    /// `staff_only_settings` but the user fields.
    staff_only: Vec<StaffOnlySetting>,
    /// `staff_only_user_fields`
    user_fields: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_and_website_names() {
        assert_eq!(crate::badges_view::slug_for("Basic"), "basic");
        assert_eq!(crate::badges_view::slug_for("First Like"), "first-like");
        assert_eq!(
            website_name("https://www.example.com/a/b"),
            Some("example.com/a/b".into())
        );
        assert_eq!(
            website_name("http://example.com"),
            Some("example.com".into())
        );
        assert_eq!(website_name("nope"), None);
    }
}
