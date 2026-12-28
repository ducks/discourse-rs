//! Port of app/models/site.rb (Site.json_for) and
//! app/serializers/site_serializer.rb for anonymous users.
//!
//! Attributes are emitted in the serializer's declaration order. Plugin
//! contributions not ported (topic-voting's `votes` filter, category
//! custom fields) are listed with `ignore=` in parity/cases; chat's hashtag
//! and markdown entries come from src/plugins/chat/site_integration.rs.
//! Categories are a slice of their own and are left out too.

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::Unsupported;
use crate::categories::{Categories, CategoriesError};
use crate::color_scheme::ColorScheme;
use crate::config::Config;
use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::site_settings::{Definitions, SettingError, SiteSettings};
use crate::tags::tagging::{TOP_TAG_DESCRIPTION_LENGTH, TopTagRow};
use crate::tags::visible_tag_ids_subquery;
use crate::url::UrlError;

/// `Archetype.default`
const DEFAULT_ARCHETYPE: &str = "regular";

/// `Notification.types` (app/models/notification.rb), plugin-reserved ids
/// included since they're declared in core.
pub(crate) const NOTIFICATION_TYPES: &[(&str, i64)] = &[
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

/// `Post.types`
const POST_TYPES: &[(&str, i64)] = &[
    ("regular", 1),
    ("moderator_action", 2),
    ("small_action", 3),
    ("whisper", 4),
];

/// `User.user_tips`
const USER_TIPS: &[(&str, i64)] = &[
    ("first_notification", 1),
    ("topic_timeline", 2),
    ("post_menu", 3),
    ("topic_notification_levels", 4),
    ("suggested_topics", 5),
];

/// `TrustLevel.levels`
const TRUST_LEVELS: &[(&str, i64)] = &[
    ("newuser", 0),
    ("basic", 1),
    ("member", 2),
    ("regular", 3),
    ("leader", 4),
];

/// `Discourse.filters` (lib/discourse.rb), core only.
const FILTERS: &[&str] = &[
    "latest",
    "unread",
    "new",
    "unseen",
    "top",
    "read",
    "posted",
    "bookmarks",
    "hot",
];

/// `Discourse.anonymous_filters`
const ANONYMOUS_FILTERS: &[&str] = &["latest", "top", "categories", "hot"];

/// What the bundled plugins push onto `Discourse.filters`,
/// `anonymous_filters`, `top_menu_items` and `anonymous_top_menu_items`
/// when they load, enabled or not: discourse-topic-voting's `votes`.
const PLUGIN_FILTERS: &[&str] = &["votes"];

/// `Discourse.filters` with the plugins'.
fn filters() -> Vec<&'static str> {
    FILTERS.iter().chain(PLUGIN_FILTERS).copied().collect()
}

/// `Discourse.anonymous_filters` with the plugins'.
fn anonymous_filters() -> Vec<&'static str> {
    ANONYMOUS_FILTERS
        .iter()
        .chain(PLUGIN_FILTERS)
        .copied()
        .collect()
}

/// `TopTopic.periods`
const PERIODS: &[&str] = &["all", "yearly", "quarterly", "monthly", "weekly", "daily"];

/// `UserField.max_length`
const USER_FIELD_MAX_LENGTH: i64 = 2048;

/// `DiscourseTagging::TAGS_FILTER_REGEXP.source`; Ruby drops the `\/`
/// lexer escape from the literal.
const TAGS_FILTER_REGEXP: &str = r#"[/\?#\[\]@!\$&'\(\)\*\+,;=%\\`^\s|\{\}"<>]+"#;

/// `Archetype.list` minus private_message.
const ARCHETYPES: &[&str] = &["regular", "banner"];

/// Whether a login provider is enabled (`Discourse.enabled_auth_providers`
/// is not empty), the client's login methods.
pub fn external_logins_enabled(
    s: &crate::site_settings::SiteSettings,
) -> Result<bool, crate::AppError> {
    Ok(!crate::auth::enabled(s)?.is_empty())
}

#[derive(Debug)]
pub enum SiteError {
    Db(sqlx::Error),
    Setting(SettingError),
    Url(UrlError),
    Unsupported(Unsupported),
    /// From parts shared with the request handlers (category types).
    App(crate::AppError),
}

impl std::fmt::Display for SiteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SiteError::Db(e) => write!(f, "building site.json: {e}"),
            SiteError::Setting(e) => e.fmt(f),
            SiteError::Url(e) => e.fmt(f),
            SiteError::Unsupported(e) => e.fmt(f),
            SiteError::App(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SiteError {}

impl From<sqlx::Error> for SiteError {
    fn from(e: sqlx::Error) -> Self {
        SiteError::Db(e)
    }
}

impl From<SettingError> for SiteError {
    fn from(e: SettingError) -> Self {
        SiteError::Setting(e)
    }
}

impl From<UrlError> for SiteError {
    fn from(e: UrlError) -> Self {
        SiteError::Url(e)
    }
}

impl From<crate::AppError> for SiteError {
    fn from(e: crate::AppError) -> Self {
        SiteError::App(e)
    }
}

impl From<Unsupported> for SiteError {
    fn from(e: Unsupported) -> Self {
        SiteError::Unsupported(e)
    }
}

pub struct Site<'a> {
    pub conn: &'a mut PgConnection,
    pub config: &'a Config,
    pub settings: &'a SiteSettings,
    pub defs: &'a Definitions,
    pub i18n: &'a I18n,
    pub guardian: Guardian,
}

fn enum_object(pairs: &[(&str, i64)]) -> Value {
    Value::Object(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect(),
    )
}

fn str_list(items: &[&str]) -> Value {
    json!(items)
}

/// `String#parameterize` for ASCII titles.
pub(crate) fn parameterize(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

impl Site<'_> {
    fn setting(&self, name: &str) -> Result<&crate::site_settings::Value, SiteError> {
        Ok(self.settings.get(name)?)
    }

    fn truthy(&self, name: &str) -> Result<bool, SiteError> {
        Ok(self.setting(name)?.truthy())
    }

    /// `Discourse.base_path`
    fn base_path(&self) -> &str {
        self.config.globals.relative_url_root()
    }

    /// The part of `json_for` the preferences read: user_fields,
    /// user_themes, user_color_schemes, and whether user_tips is there.
    pub async fn preferences_json(&mut self) -> Result<Value, SiteError> {
        Ok(json!({
            "user_fields": self.user_fields().await?,
            "user_themes": self.user_themes().await?,
            "user_color_schemes": self.user_color_schemes().await?,
            "default_light_color_scheme": self.default_color_scheme("color_scheme_id").await?,
            "default_dark_color_scheme": self.default_color_scheme("dark_color_scheme_id").await?,
            "user_tips": self.truthy("enable_user_tips")?,
        }))
    }

    /// `Site.json_for(guardian)`: the full serializer, or the reduced
    /// login_required document for anonymous users.
    /// The part of `json_for` the sidebar reads, built the same way:
    /// uncategorized_category_id, categories, navigation_menu_site_top_tags,
    /// and for an anonymous visitor anonymous_default_navigation_menu_tags
    /// and anonymous_sidebar_sections.
    pub async fn sidebar_json(&mut self) -> Result<Value, SiteError> {
        let mut out = Map::new();
        out.insert(
            "uncategorized_category_id".into(),
            json!(self.setting("uncategorized_category_id")?),
        );
        let tagging = self.truthy("tagging_enabled")?;
        if tagging {
            let top_tags = self.top_tags().await?;
            out.insert(
                "navigation_menu_site_top_tags".into(),
                self.navigation_menu_site_top_tags(&top_tags).await?,
            );
        }
        let mut categories = Categories {
            conn: self.conn,
            settings: self.settings,
            i18n: self.i18n,
            guardian: &self.guardian,
            base_path: self.config.globals.relative_url_root(),
        }
        .for_site()
        .await?;
        self.fill_category_types(&mut categories).await?;
        self.fill_documentation(&mut categories).await?;
        if !categories.is_empty() {
            out.insert("categories".into(), Value::Array(categories));
        }
        if self.guardian.is_anonymous() {
            if let Some(tags) = self.anonymous_default_navigation_menu_tags(tagging).await? {
                out.insert("anonymous_default_navigation_menu_tags".into(), tags);
            }
            out.insert(
                "anonymous_sidebar_sections".into(),
                self.anonymous_sidebar_sections().await?,
            );
        }
        Ok(Value::Object(out))
    }

    pub async fn json_for(&mut self) -> Result<Value, SiteError> {
        if self.guardian.is_anonymous() && self.truthy("login_required")? {
            return self.login_required_json().await;
        }

        let mut out = Map::new();
        out.insert("default_archetype".into(), json!(DEFAULT_ARCHETYPE));
        out.insert("notification_types".into(), enum_object(NOTIFICATION_TYPES));
        out.insert("post_types".into(), enum_object(POST_TYPES));
        if self.truthy("enable_user_tips")? {
            out.insert("user_tips".into(), enum_object(USER_TIPS));
        }
        out.insert("trust_levels".into(), enum_object(TRUST_LEVELS));
        out.insert("groups".into(), self.groups().await?);
        out.insert("filters".into(), str_list(&filters()));
        out.insert(
            "anonymous_list_filters".into(),
            self.anonymous_list_filters(),
        );
        out.insert("homepage_choices".into(), self.homepage_choices()?);
        out.insert("homepage_options".into(), self.homepage_options().await?);
        out.insert("periods".into(), str_list(PERIODS));
        out.insert("top_menu_items".into(), self.top_menu_items());
        out.insert(
            "anonymous_top_menu_items".into(),
            self.anonymous_top_menu_items(),
        );
        out.insert(
            "uncategorized_category_id".into(),
            json!(self.setting("uncategorized_category_id")?),
        );
        let default_locale = self.setting("default_locale")?.to_s();
        out.insert(
            "uncategorized_category_default_name".into(),
            json!(
                self.i18n
                    .locale(&default_locale)
                    .t("uncategorized_category_name")
            ),
        );
        out.insert("user_field_max_length".into(), json!(USER_FIELD_MAX_LENGTH));
        let used_flag_ids = self.used_flag_ids().await?;
        out.insert(
            "post_action_types".into(),
            self.post_action_types(&used_flag_ids).await?,
        );
        out.insert(
            "topic_flag_types".into(),
            self.topic_flag_types(&used_flag_ids).await?,
        );
        out.insert(
            "can_create_tag".into(),
            json!(self.guardian.can_create_tag(self.settings)?),
        );
        out.insert(
            "can_search".into(),
            json!(self.guardian.can_search(self.settings)?),
        );
        out.insert(
            "can_tag_topics".into(),
            json!(self.guardian.can_tag_topics(self.settings)?),
        );
        out.insert(
            "can_tag_pms".into(),
            json!(self.guardian.can_tag_pms(self.settings)?),
        );
        let tagging = self.truthy("tagging_enabled")?;
        if tagging {
            out.insert("tags_filter_regexp".into(), json!(TAGS_FILTER_REGEXP));
            let top_tags = self.top_tags().await?;
            let nav_tags = self.navigation_menu_site_top_tags(&top_tags).await?;
            out.insert("top_tags".into(), Value::Array(top_tags));
            out.insert("navigation_menu_site_top_tags".into(), nav_tags);
        }
        if self.guardian.is_admin() {
            // AssociatedGroup.has_provider?: an enabled authenticator that
            // provides groups (plugin authenticators only).
            out.insert("can_associate_groups".into(), json!(false));
        }
        if self.wizard_required().await? {
            out.insert("wizard_required".into(), json!(true));
        }
        if self.truthy("topic_featured_link_enabled")? {
            out.insert(
                "topic_featured_link_allowed_category_ids".into(),
                self.topic_featured_link_allowed_category_ids().await?,
            );
        }
        out.insert("user_themes".into(), self.user_themes().await?);
        out.insert(
            "user_color_schemes".into(),
            self.user_color_schemes().await?,
        );
        out.insert(
            "default_light_color_scheme".into(),
            self.default_color_scheme("color_scheme_id").await?,
        );
        out.insert(
            "default_dark_color_scheme".into(),
            self.default_color_scheme("dark_color_scheme_id").await?,
        );
        out.insert(
            "censored_regexp".into(),
            self.watched_words("censor").await?.unwrap_or(json!([])),
        );
        if let Some(id) = self.settings.get("shared_drafts_category")?.presence()
            && self.guardian.can_see_shared_draft(self.settings)?
        {
            out.insert(
                "shared_drafts_category_id".into(),
                json!(crate::ruby::to_i(&id)),
            );
        }
        // Plugin::CustomEmoji.translations: plugins only.
        out.insert("custom_emoji_translation".into(), json!({}));
        out.insert(
            "watched_words_replace".into(),
            self.watched_words("replace").await?.unwrap_or(Value::Null),
        );
        out.insert(
            "watched_words_link".into(),
            self.watched_words("link").await?.unwrap_or(Value::Null),
        );
        let mut categories = Categories {
            conn: self.conn,
            settings: self.settings,
            i18n: self.i18n,
            guardian: &self.guardian,
            base_path: self.config.globals.relative_url_root(),
        }
        .for_site()
        .await?;
        self.fill_category_types(&mut categories).await?;
        self.fill_documentation(&mut categories).await?;
        if !categories.is_empty() {
            out.insert("categories".into(), Value::Array(categories));
        }
        // Site.markdown_additional_options: plugins only, chat's.
        let hashtag_configurations = self.hashtag_configurations(tagging)?;
        out.insert(
            "markdown_additional_options".into(),
            json!({
                "chat": crate::plugins::chat::site_integration::markdown_additional_options(
                    self.settings,
                    hashtag_configurations.clone()
                )?
            }),
        );
        out.insert("hashtag_configurations".into(), hashtag_configurations);
        out.insert("hashtag_icons".into(), self.hashtag_icons(tagging)?);
        // documentation: `docs_legacy_path` (GlobalSetting.docs_path).
        if crate::plugins::documentation::enabled(self.settings)?
            && crate::plugins::documentation::legacy_mode(self.settings)?
        {
            out.insert(
                "docs_legacy_path".into(),
                json!(self.config.globals.get("docs_path").unwrap_or("docs")),
            );
        }
        if self.guardian.is_anonymous() {
            if let Some(tags) = self.anonymous_default_navigation_menu_tags(tagging).await? {
                out.insert("anonymous_default_navigation_menu_tags".into(), tags);
            }
            out.insert(
                "anonymous_sidebar_sections".into(),
                self.anonymous_sidebar_sections().await?,
            );
        }
        if self.guardian.can_see_whispers(self.settings)? {
            let ids = self.settings.group_ids("whispers_allowed_groups")?;
            let names: Vec<String> =
                sqlx::query_scalar("SELECT name FROM groups WHERE id = ANY($1::bigint[])")
                    .bind(&ids)
                    .fetch_all(&mut *self.conn)
                    .await?;
            out.insert("whispers_allowed_groups_names".into(), json!(names));
        }
        if let Some(denied) = self.denied_emojis()? {
            out.insert("denied_emojis".into(), denied);
        }
        if let Some(url) = self.tos_url().await? {
            out.insert("tos_url".into(), json!(url));
        }
        if let Some(url) = self.privacy_policy_url().await? {
            out.insert("privacy_policy_url".into(), json!(url));
        }
        if self.truthy("show_user_menu_avatars")? {
            let urls = crate::url::Urls {
                config: self.config,
                settings: self.settings,
            };
            let template =
                crate::avatar::template_for(&mut *self.conn, &urls, crate::avatar::SYSTEM_USER_ID)
                    .await?;
            out.insert("system_user_avatar_template".into(), json!(template));
        }
        if self.guardian.can_lazy_load_categories(self.settings)? {
            out.insert("lazy_load_categories".into(), json!(true));
        }
        if self.guardian.is_admin() {
            // Flag.valid_applies_to_types: core's, plus what plugins add.
            out.insert(
                "valid_flag_applies_to_types".into(),
                json!(["Post", "Topic"]),
            );
            // DiscoursePluginRegistry.admin_config_login_routes: plugins only.
            out.insert("admin_config_login_routes".into(), json!([]));
        }
        out.insert(
            "full_name_required_for_signup".into(),
            json!(self.full_name_requirement()? == "required_at_signup"),
        );
        out.insert(
            "full_name_visible_in_signup".into(),
            json!(self.full_name_requirement()? != "hidden_at_signup"),
        );
        out.insert(
            "email_configured".into(),
            json!(self.config.globals.get("smtp_address").is_some()),
        );
        out.insert(
            "upcoming_changes_with_css".into(),
            json!(self.defs.upcoming_changes_with_css()),
        );
        if self.guardian.is_staff() {
            out.insert(
                "permanent_upcoming_change_names".into(),
                json!(self.defs.permanent_upcoming_change_names()),
            );
        }
        // AclTarget registry: plugins only.
        out.insert(
            "access_control".into(),
            json!({"mandatory_acl": {}, "banned_acl": {}}),
        );
        if self.guardian.is_staff() {
            out.insert("category_types".into(), self.category_types().await?);
        }
        out.insert("archetypes".into(), self.archetypes());
        out.insert("user_fields".into(), self.user_fields().await?);
        out.insert("auth_providers".into(), self.auth_providers()?);
        // The plugins' add_to_serializer(:site) keys, after core's, in
        // plugin load order: discourse-gamification's.
        crate::plugins::gamification::site_keys(&mut *self.conn, self.settings, &mut out)
            .await
            .map_err(crate::AppError::from)?;
        // discourse-ai's, for visitors.
        if crate::plugins::ai::ai_bot::keys::anonymous_preview(self.settings, &self.guardian)? {
            out.insert("ai_bot_anonymous_preview".into(), json!(true));
        }
        // discourse-math's, while it is on.
        if crate::plugins::math::enabled(self.settings)? {
            out.insert(
                "discourse_math_bundle_url".into(),
                json!(crate::plugins::math::public_url_base()),
            );
        }
        // styleguide's, while it is on (plugin load order puts it last).
        if crate::plugins::styleguide::enabled(self.settings)? {
            out.insert(
                "can_see_styleguide".into(),
                json!(crate::plugins::styleguide::can_see(
                    &self.guardian,
                    self.settings
                )?),
            );
        }

        Ok(Value::Object(out))
    }

    /// `Wizard.user_requires_completion?(user)` (crate::wizard).
    async fn wizard_required(&mut self) -> Result<bool, SiteError> {
        let Some(user_id) = self.guardian.user_id() else {
            return Ok(false);
        };
        Ok(
            crate::wizard::requires_completion(&mut *self.conn, self.defs, self.settings, user_id)
                .await?,
        )
    }

    /// The category type registry over this request's settings.
    async fn with_category_types<T>(
        &mut self,
        f: impl AsyncFnOnce(
            &crate::category_types::Registry<'_>,
            &mut PgConnection,
            &Guardian,
        ) -> Result<T, crate::AppError>,
    ) -> Result<T, SiteError> {
        let urls = crate::url::Urls {
            config: self.config,
            settings: self.settings,
        };
        let cx = crate::admin::site_settings::Context {
            defs: self.defs,
            settings: self.settings,
            i18n: self.i18n,
            globals: &self.config.globals,
            base_path: self.config.globals.relative_url_root(),
            urls: &urls,
        };
        let registry = crate::category_types::Registry { cx: &cx };
        Ok(f(&registry, &mut *self.conn, &self.guardian).await?)
    }

    /// `Categories::TypeRegistry.list(only_visible: true, guardian:)`
    async fn category_types(&mut self) -> Result<Value, SiteError> {
        self.with_category_types(async |r, conn, guardian| r.summaries(conn, guardian).await)
            .await
    }

    /// SiteCategorySerializer#category_types: each category's matching
    /// types.
    /// The documentation plugin's BasicCategorySerializer keys.
    async fn fill_documentation(&mut self, categories: &mut [Value]) -> Result<(), SiteError> {
        let urls = crate::plugins::documentation::UrlCx::new(self.config, self.settings)?;
        crate::plugins::documentation::add_basic_keys(self.conn, self.settings, &urls, categories)
            .await?;
        Ok(())
    }

    async fn fill_category_types(&mut self, categories: &mut [Value]) -> Result<(), SiteError> {
        let ids: Vec<i32> = categories
            .iter()
            .filter_map(|c| c["id"].as_i64())
            .map(|id| id as i32)
            .collect();
        let mut types = self
            .with_category_types(async |r, conn, _| r.for_categories(conn, &ids).await)
            .await?
            .into_iter();
        for c in categories.iter_mut() {
            if c["id"].as_i64().is_some()
                && let Some(t) = types.next()
            {
                c["category_types"] = t;
            }
        }
        Ok(())
    }
    /// Site.json_for's login_required branch (site.rb:245-268).
    async fn login_required_json(&mut self) -> Result<Value, SiteError> {
        let mut out = Map::new();
        out.insert("periods".into(), str_list(PERIODS));
        out.insert("filters".into(), str_list(&filters()));
        out.insert(
            "anonymous_list_filters".into(),
            self.anonymous_list_filters(),
        );
        out.insert("user_fields".into(), self.user_fields().await?);
        out.insert("auth_providers".into(), self.auth_providers()?);
        out.insert(
            "full_name_required_for_signup".into(),
            json!(self.full_name_requirement()? == "required_at_signup"),
        );
        out.insert(
            "full_name_visible_in_signup".into(),
            json!(self.full_name_requirement()? != "hidden_at_signup"),
        );
        out.insert("tos_url".into(), json!(self.tos_url().await?));
        out.insert(
            "privacy_policy_url".into(),
            json!(self.privacy_policy_url().await?),
        );
        out.insert(
            "upcoming_changes_with_css".into(),
            json!(self.defs.upcoming_changes_with_css()),
        );
        Ok(Value::Object(out))
    }

    /// `Discourse.filters & Discourse.anonymous_filters`, in filters order.
    fn anonymous_list_filters(&self) -> Value {
        let anonymous = anonymous_filters();
        json!(
            filters()
                .into_iter()
                .filter(|f| anonymous.contains(f))
                .collect::<Vec<_>>()
        )
    }

    /// `HomepageSiteSetting.choices` = `TopMenu.homepage_choices`
    /// (`TopMenu.choices | (filters - ["unread"])`) and the plugins'
    /// homepages.
    fn homepage_choices(&self) -> Result<Value, SiteError> {
        let mut choices: Vec<&str> = vec![
            "latest",
            "new",
            "unseen",
            "top",
            "categories",
            "read",
            "posted",
            "bookmarks",
            "hot",
        ];
        if !self.truthy("enable_unified_new")? {
            choices.push("unread");
        }
        for f in filters() {
            if f != "unread" && !choices.contains(&f) {
                choices.push(f);
            }
        }
        for (_, homepage) in crate::plugin_api::offered_homepages(self.settings)? {
            choices.push(homepage.id);
        }
        Ok(json!(choices))
    }

    /// `DiscoursePluginRegistry.homepage_options`, each with
    /// `HomepageHelper.option_path`.
    async fn homepage_options(&mut self) -> Result<Value, SiteError> {
        let mut out = Vec::new();
        for option in crate::plugin_api::homepages(self.settings)? {
            let path =
                crate::homepage::option_path(self.conn, self.settings, &self.guardian, &option)
                    .await?;
            out.push(
                json!({ "id": option.1.id, "path": path, "server_side": option.1.server_side }),
            );
        }
        Ok(json!(out))
    }

    /// `Discourse.top_menu_items`: core's filters + categories, memoized
    /// before the plugins push theirs onto the end.
    fn top_menu_items(&self) -> Value {
        json!(
            FILTERS
                .iter()
                .chain(["categories"].iter())
                .chain(PLUGIN_FILTERS)
                .collect::<Vec<_>>()
        )
    }

    /// `Discourse.anonymous_top_menu_items`: anonymous_filters + [categories,
    /// top]; the duplicates are real.
    fn anonymous_top_menu_items(&self) -> Value {
        json!(
            ANONYMOUS_FILTERS
                .iter()
                .chain(["categories", "top"].iter())
                .chain(PLUGIN_FILTERS)
                .collect::<Vec<_>>()
        )
    }

    /// `Site#groups` for anonymous: public groups, custom ones only when
    /// the granular permissions change is on.
    async fn groups(&mut self) -> Result<Value, SiteError> {
        let include_everyone =
            !self.truthy("granular_anonymous_and_logged_in_groups_permissions")?;
        #[derive(sqlx::FromRow)]
        struct Row {
            id: i32,
            name: String,
            full_name: Option<String>,
            flair_icon: Option<String>,
            flair_upload_id: Option<i32>,
            flair_bg_color: Option<String>,
            flair_color: Option<String>,
            automatic: bool,
        }
        let visible = crate::groups::visible_groups_where(&self.guardian, "groups");
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT id, name, full_name, flair_icon, flair_upload_id, flair_bg_color, flair_color, automatic \
             FROM groups WHERE ($1 OR id > 0) AND {visible} ORDER BY name ASC"
        ))
        .bind(include_everyone)
        .fetch_all(&mut *self.conn)
        .await?;

        let mut groups = Vec::with_capacity(rows.len());
        for Row {
            id,
            name,
            full_name,
            flair_icon,
            flair_upload_id,
            flair_bg_color,
            flair_color,
            automatic,
        } in rows
        {
            let display = full_name
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| name.clone());
            let icon = crate::groups::flair_icon(flair_icon.as_deref()).map(str::to_string);
            let flair_url = match (icon, flair_upload_id) {
                (Some(icon), _) => Some(icon),
                (None, Some(_)) => return Err(Unsupported("group flair uploads").into()),
                (None, None) => None,
            };
            groups.push(json!({
                "id": id,
                "name": name,
                "full_name": display,
                "display_name": display,
                "flair_url": flair_url,
                "flair_bg_color": flair_bg_color,
                "flair_color": flair_color,
                "automatic": automatic,
            }));
        }
        Ok(Value::Array(groups))
    }

    /// `Flag.used_flag_ids`: flags with any post_action or reviewable score.
    async fn used_flag_ids(&mut self) -> Result<Vec<i64>, SiteError> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT post_action_type_id::bigint FROM post_actions \
             UNION SELECT DISTINCT reviewable_score_type::bigint FROM reviewable_scores",
        )
        .fetch_all(&mut *self.conn)
        .await?)
    }

    /// FlagSerializer over `Flag.unscoped.order(:position).where(score_type: false)`.
    async fn post_action_types(&mut self, used: &[i64]) -> Result<Value, SiteError> {
        let flags = self
            .flags("SELECT id, name, name_key, description, applies_to, position, require_message, enabled, score_type, auto_action_type \
                    FROM flags WHERE NOT score_type ORDER BY position")
            .await?;
        Ok(Value::Array(
            flags
                .iter()
                .map(|f| self.serialize_flag(f, "post_action", used))
                .collect(),
        ))
    }

    /// Same, restricted to flags that apply to topics.
    async fn topic_flag_types(&mut self, used: &[i64]) -> Result<Value, SiteError> {
        let flags = self
            .flags("SELECT id, name, name_key, description, applies_to, position, require_message, enabled, score_type, auto_action_type \
                    FROM flags WHERE 'Topic' = ANY(applies_to) AND NOT score_type ORDER BY position")
            .await?;
        Ok(Value::Array(
            flags
                .iter()
                .map(|f| self.serialize_flag(f, "topic_flag", used))
                .collect(),
        ))
    }

    async fn flags(&mut self, sql: &str) -> Result<Vec<Flag>, SiteError> {
        Ok(sqlx::query_as(sql).fetch_all(&mut *self.conn).await?)
    }

    fn serialize_flag(&self, flag: &Flag, target: &str, used: &[i64]) -> Value {
        crate::admin::flags::serialize(
            self.i18n,
            self.base_path(),
            flag,
            target,
            used.contains(&flag.id),
        )
    }

    /// `Tag.top_tags(guardian:)`: visible tags with topics in allowed
    /// categories.
    async fn top_tags(&mut self) -> Result<Vec<Value>, SiteError> {
        let category_ids = self
            .guardian
            .allowed_category_ids(self.conn, self.settings)
            .await?;
        if category_ids.is_empty() {
            return Ok(Vec::new());
        }

        let limit = self.setting("max_tags_in_filter_list")?.to_i() + 1;
        let rows: Vec<TopTagRow> = sqlx::query_as(&format!(
            "SELECT tags.id, tags.name, tags.slug, \
             LEFT(tags.description, {TOP_TAG_DESCRIPTION_LENGTH}) AS description, \
             tags.{count} AS count \
             FROM category_tag_stats stats \
             JOIN tags ON stats.tag_id = tags.id AND stats.topic_count > 0 \
             WHERE stats.category_id = ANY($1) AND tags.target_tag_id IS NULL \
             AND tags.id IN {visible} \
             GROUP BY tags.id \
             ORDER BY SUM(stats.topic_count) DESC, tags.name ASC \
             LIMIT $2",
            visible = visible_tag_ids_subquery(&self.guardian, self.settings)?,
            count = self.guardian.tag_count_column(self.settings)?,
        ))
        .bind(&category_ids)
        .bind(limit)
        .fetch_all(&mut *self.conn)
        .await?;
        Ok(rows.into_iter().map(TopTagRow::into_json).collect())
    }

    /// The first five top tags through SidebarTagSerializer, in top-tag
    /// order. `pm_only` uses public_topic_count for non-staff.
    async fn navigation_menu_site_top_tags(
        &mut self,
        top_tags: &[Value],
    ) -> Result<Value, SiteError> {
        const SIDEBAR_TOP_TAGS_TO_SHOW: usize = 5;
        let ids: Vec<i32> = top_tags
            .iter()
            .take(SIDEBAR_TOP_TAGS_TO_SHOW)
            .filter_map(|t| t["id"].as_i64().and_then(|i| i32::try_from(i).ok()))
            .collect();
        if ids.is_empty() {
            return Ok(json!([]));
        }
        #[derive(sqlx::FromRow)]
        struct Tag {
            id: i32,
            name: String,
            slug: Option<String>,
            description: Option<String>,
            public_topic_count: i32,
            pm_topic_count: i32,
        }
        let tags: Vec<Tag> = sqlx::query_as(
            "SELECT id, name, slug, description, public_topic_count, pm_topic_count \
             FROM tags WHERE id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *self.conn)
        .await?;
        let mut out: Vec<(usize, Value)> = tags
            .into_iter()
            .map(|t| {
                let slug = t
                    .slug
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("{}-tag", t.id));
                let pos = ids.iter().position(|id| *id == t.id).unwrap_or(usize::MAX);
                (
                    pos,
                    json!({
                        "id": t.id,
                        "name": t.name,
                        "slug": slug,
                        "description": t.description,
                        "pm_only": t.public_topic_count == 0 && t.pm_topic_count > 0,
                    }),
                )
            })
            .collect();
        out.sort_by_key(|(pos, _)| *pos);
        Ok(Value::Array(out.into_iter().map(|(_, v)| v).collect()))
    }

    async fn topic_featured_link_allowed_category_ids(&mut self) -> Result<Value, SiteError> {
        let ids: Vec<i32> =
            sqlx::query_scalar("SELECT id FROM categories WHERE topic_featured_link_allowed")
                .fetch_all(&mut *self.conn)
                .await?;
        Ok(json!(ids))
    }

    /// `user_themes`: the default theme plus user-selectable ones.
    async fn user_themes(&mut self) -> Result<Value, SiteError> {
        let default_id = self.setting("default_theme_id")?.to_i();
        #[derive(sqlx::FromRow)]
        struct Theme {
            id: i32,
            name: String,
            color_scheme_id: Option<i32>,
            dark_color_scheme_id: Option<i32>,
            only: Option<bool>,
        }
        let rows: Vec<Theme> = sqlx::query_as(
            "SELECT t.id, t.name, t.color_scheme_id, t.dark_color_scheme_id, m.only_theme_color_schemes AS only \
             FROM themes t \
             LEFT JOIN theme_modifier_sets m ON m.theme_id = t.id \
             WHERE t.id = $1 OR t.user_selectable \
             ORDER BY lower(t.name)",
        )
        .bind(i32::try_from(default_id).unwrap_or(0))
        .fetch_all(&mut *self.conn)
        .await?;
        Ok(json!(
            rows.into_iter()
                .map(
                    |Theme {
                         id,
                         name,
                         color_scheme_id,
                         dark_color_scheme_id,
                         only,
                     }| json!({
                        "theme_id": id,
                        "name": name,
                        "default": i64::from(id) == default_id,
                        "color_scheme_id": color_scheme_id,
                        "dark_color_scheme_id": dark_color_scheme_id,
                        "only_theme_color_schemes": only.unwrap_or(false),
                    })
                )
                .collect::<Vec<_>>()
        ))
    }

    /// `user_color_schemes`: user-selectable schemes and those of themes
    /// that only allow their own, by name, through
    /// ColorSchemeSelectableSerializer.
    async fn user_color_schemes(&mut self) -> Result<Value, SiteError> {
        let ids: Vec<i32> = sqlx::query_scalar(
            "SELECT cs.id FROM color_schemes cs \
             WHERE NOT cs.remote_copy AND (cs.user_selectable OR cs.theme_id IN \
               (SELECT theme_id FROM theme_modifier_sets WHERE only_theme_color_schemes)) \
             ORDER BY cs.name",
        )
        .fetch_all(&mut *self.conn)
        .await?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(scheme) = ColorScheme::find(self.conn, id).await? {
                out.push(scheme.serialize_selectable()?);
            }
        }
        Ok(Value::Array(out))
    }

    /// `default_light_color_scheme` / `default_dark_color_scheme`:
    /// `ColorScheme.find_by_id(Theme.find_default&.<column>)` through
    /// ColorSchemeSerializer, null when the theme has none.
    async fn default_color_scheme(&mut self, column: &str) -> Result<Value, SiteError> {
        let default_id = i32::try_from(self.setting("default_theme_id")?.to_i()).unwrap_or(0);
        let sql = format!("SELECT {column} FROM themes WHERE id = $1");
        let scheme_id: Option<Option<i32>> = sqlx::query_scalar(&sql)
            .bind(default_id)
            .fetch_optional(&mut *self.conn)
            .await?;
        let Some(scheme_id) = scheme_id.flatten() else {
            return Ok(Value::Null);
        };
        match ColorScheme::find(self.conn, scheme_id).await? {
            None => Ok(Value::Null),
            Some(scheme) => Ok(scheme.serialize()?),
        }
    }

    /// WordWatcher's regexps for an action: `serialized_regexps_for_action`
    /// for censor (`censored_regexp`), `regexps_for_action` for replace and
    /// link; None when there are no words.
    async fn watched_words(&mut self, action: &str) -> Result<Option<Value>, SiteError> {
        let s = self.settings;
        let (id, serialized) = match action {
            "censor" => (crate::word_watcher::CENSOR, true),
            "replace" => (crate::word_watcher::REPLACE, false),
            _ => (crate::word_watcher::LINK, false),
        };
        if !crate::word_watcher::exists(&mut *self.conn, id).await? {
            return Ok(None);
        }
        let words = crate::word_watcher::words_for_action(&mut *self.conn, s, id).await?;
        Ok(if serialized {
            Some(crate::word_watcher::serialize(
                &crate::word_watcher::compile(&words),
            ))
        } else {
            crate::word_watcher::regexps(&words).map(Value::Object)
        })
    }

    fn hashtag_data_sources(&self, tagging: bool) -> Result<Vec<(&str, &str)>, SiteError> {
        hashtag_data_sources(self.settings, tagging)
    }

    fn hashtag_configurations(&self, tagging: bool) -> Result<Value, SiteError> {
        hashtag_configurations(self.settings, tagging)
    }

    /// `HashtagAutocompleteService.data_source_icon_map`
    fn hashtag_icons(&self, tagging: bool) -> Result<Value, SiteError> {
        let mut icons = Map::new();
        for (t, icon) in self.hashtag_data_sources(tagging)? {
            icons.insert(t.into(), json!(icon));
        }
        Ok(Value::Object(icons))
    }

    async fn anonymous_default_navigation_menu_tags(
        &mut self,
        tagging: bool,
    ) -> Result<Option<Value>, SiteError> {
        if !tagging
            || self
                .setting("default_navigation_menu_tags")?
                .presence()
                .is_none()
        {
            return Ok(None);
        }
        // DiscourseTagging.filter_visible for anonymous viewers (hidden
        // tags out), by name, through SidebarTagSerializer.
        let names: Vec<String> = self
            .setting("default_navigation_menu_tags")?
            .to_s()
            .split('|')
            .map(str::to_string)
            .collect();
        #[derive(sqlx::FromRow)]
        struct Tag {
            id: i32,
            name: String,
            slug: Option<String>,
            description: Option<String>,
            public_topic_count: i32,
            pm_topic_count: i32,
        }
        let tags: Vec<Tag> = sqlx::query_as(
            "SELECT id, name, slug, description, public_topic_count, pm_topic_count FROM tags \
             WHERE name = ANY($1) AND id NOT IN ( \
               SELECT tgm.tag_id FROM tag_group_memberships tgm \
               JOIN tag_group_permissions tgp ON tgp.tag_group_id = tgm.tag_group_id \
               WHERE tgm.tag_id NOT IN ( \
                 SELECT tgm2.tag_id FROM tag_group_memberships tgm2 \
                 JOIN tag_group_permissions tgp2 ON tgp2.tag_group_id = tgm2.tag_group_id \
                 WHERE tgp2.group_id = 0)) \
             ORDER BY name",
        )
        .bind(&names)
        .fetch_all(&mut *self.conn)
        .await?;
        if tags.is_empty() {
            return Ok(None);
        }
        Ok(Some(Value::Array(
            tags.into_iter()
                .map(|t| {
                    let slug = t
                        .slug
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("{}-tag", t.id));
                    json!({
                        "id": t.id,
                        "name": t.name,
                        "slug": slug,
                        "description": t.description,
                        "pm_only": t.public_topic_count == 0 && t.pm_topic_count > 0,
                    })
                })
                .collect(),
        )))
    }

    /// Public sidebar sections with their links (SidebarSectionSerializer).
    async fn anonymous_sidebar_sections(&mut self) -> Result<Value, SiteError> {
        #[derive(sqlx::FromRow)]
        struct Section {
            id: i64,
            title: String,
            public: bool,
            section_type: Option<i32>,
            locale: Option<String>,
        }
        let sections: Vec<Section> = sqlx::query_as(
            "SELECT id, title, public, section_type, locale FROM sidebar_sections WHERE public \
             ORDER BY (section_type IS NOT NULL) DESC, (public IS TRUE) DESC, id",
        )
        .fetch_all(&mut *self.conn)
        .await?;

        let mut out = Vec::with_capacity(sections.len());
        for Section {
            id,
            title,
            public,
            section_type,
            locale,
        } in sections
        {
            #[derive(sqlx::FromRow)]
            struct Link {
                id: i64,
                name: String,
                value: String,
                icon: Option<String>,
                external: bool,
                segment: i32,
                locale: Option<String>,
            }
            let links: Vec<Link> = sqlx::query_as(
                "SELECT u.id, u.name, u.value, u.icon, u.external, u.segment, u.locale \
                 FROM sidebar_section_links l \
                 JOIN sidebar_urls u ON u.id = l.linkable_id AND l.linkable_type = 'SidebarUrl' \
                 WHERE l.sidebar_section_id::bigint = $1 ORDER BY l.position",
            )
            .bind(id)
            .fetch_all(&mut *self.conn)
            .await?;
            let links: Vec<Value> = links
                .into_iter()
                .map(
                    |Link {
                         id,
                         name,
                         value,
                         icon,
                         external,
                         segment,
                         locale,
                     }| {
                        json!({
                            "id": id,
                            "name": name,
                            "value": value,
                            "icon": icon,
                            "external": external,
                            "segment": if segment == 0 { "primary" } else { "secondary" },
                            "locale": locale,
                        })
                    },
                )
                .collect();
            out.push(json!({
                "id": id,
                "title": title,
                "links": links,
                "slug": parameterize(&title),
                "public": public,
                "section_type": section_type.map(|_| "community"),
                "locale": locale,
            }));
        }
        Ok(Value::Array(out))
    }

    /// `Emoji.denied`: nil unless emoji_deny_list has entries.
    fn denied_emojis(&self) -> Result<Option<Value>, SiteError> {
        Ok(self
            .setting("emoji_deny_list")?
            .presence()
            .map(|_| json!(self.settings.emojis().denied)))
    }

    /// `Discourse.tos_url`: the tos_url setting, else /tos when the ToS topic exists.
    async fn tos_url(&mut self) -> Result<Option<String>, SiteError> {
        self.legal_url("tos_url", "tos_topic_id", "/tos").await
    }

    async fn privacy_policy_url(&mut self) -> Result<Option<String>, SiteError> {
        self.legal_url("privacy_policy_url", "privacy_topic_id", "/privacy")
            .await
    }

    async fn legal_url(
        &mut self,
        url_setting: &str,
        topic_setting: &str,
        path: &str,
    ) -> Result<Option<String>, SiteError> {
        if let Some(url) = self.setting(url_setting)?.presence() {
            return Ok(Some(url));
        }
        let topic_id = self.setting(topic_setting)?.to_i();
        if topic_id <= 0 {
            return Ok(None);
        }
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM topics WHERE id = $1 AND deleted_at IS NULL)",
        )
        .bind(i32::try_from(topic_id).unwrap_or(0))
        .fetch_one(&mut *self.conn)
        .await?;
        Ok(exists.then(|| format!("{}{path}", self.base_path())))
    }

    fn full_name_requirement(&self) -> Result<String, SiteError> {
        Ok(self.setting("full_name_requirement")?.to_s())
    }

    /// ArchetypeSerializer over `Archetype.list` minus private_message.
    fn archetypes(&self) -> Value {
        json!(
            ARCHETYPES
                .iter()
                .map(|id| json!({
                    "id": id,
                    "name": self.i18n.t(&format!("archetypes.{id}.title")),
                    "options": [],
                }))
                .collect::<Vec<_>>()
        )
    }

    /// UserFieldSerializer over `UserField.order(:position)`.
    async fn user_fields(&mut self) -> Result<Value, SiteError> {
        let mut out = Vec::new();
        for f in crate::user_fields::all(&mut *self.conn).await? {
            out.push(crate::user_fields::serialize(&mut *self.conn, &f).await?);
        }
        Ok(Value::Array(out))
    }

    /// `Discourse.enabled_auth_providers` through AuthProviderSerializer.
    fn auth_providers(&self) -> Result<Value, SiteError> {
        let mut out = Vec::new();
        for provider in crate::auth::enabled(self.settings)? {
            out.push(provider.serialize(self.settings)?);
        }
        Ok(Value::Array(out))
    }
}

use crate::admin::flags::Flag;

impl From<CategoriesError> for SiteError {
    fn from(e: CategoriesError) -> Self {
        match e {
            CategoriesError::Db(e) => SiteError::Db(e),
            CategoriesError::Setting(e) => SiteError::Setting(e),
            CategoriesError::Url(e) => SiteError::Url(e),
            CategoriesError::Unsupported(e) => SiteError::Unsupported(e),
        }
    }
}

impl From<crate::guardian::GuardianError> for SiteError {
    fn from(e: crate::guardian::GuardianError) -> Self {
        match e {
            crate::guardian::GuardianError::Db(e) => SiteError::Db(e),
            crate::guardian::GuardianError::Setting(e) => SiteError::Setting(e),
            crate::guardian::GuardianError::Unsupported(e) => SiteError::Unsupported(e),
        }
    }
}

/// `HashtagAutocompleteService.enabled_data_sources`: (type, icon) of
/// core's category and tag sources, then chat's channel source while
/// chat is on (a filtered register).
pub(crate) fn hashtag_data_sources(
    settings: &SiteSettings,
    tagging: bool,
) -> Result<Vec<(&'static str, &'static str)>, SiteError> {
    let mut sources = vec![("category", "folder")];
    if tagging {
        sources.push(("tag", "tag"));
    }
    if crate::plugins::chat::enabled(settings)?
        && crate::plugins::chat::site_integration::hashtag_source_enabled(settings)?
    {
        sources.push((
            crate::plugins::chat::site_integration::HASHTAG_TYPE,
            crate::plugins::chat::site_integration::HASHTAG_ICON,
        ));
    }
    Ok(sources)
}

/// `HashtagAutocompleteService.contexts_with_ordered_types`: each
/// context of the type priorities (core's, then chat's while it is
/// on), its types by priority without those no enabled source has.
pub(crate) fn hashtag_configurations(
    settings: &SiteSettings,
    tagging: bool,
) -> Result<Value, SiteError> {
    let enabled: Vec<&str> = hashtag_data_sources(settings, tagging)?
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    let mut priorities = vec![
        ("category", "topic-composer", 100),
        ("tag", "topic-composer", 50),
    ];
    if crate::plugins::chat::enabled(settings)? {
        priorities.extend(crate::plugins::chat::site_integration::HASHTAG_TYPE_PRIORITIES);
    }
    let mut contexts: Vec<&str> = Vec::new();
    for (_, context, _) in &priorities {
        if !contexts.contains(context) {
            contexts.push(context);
        }
    }
    let mut out = Map::new();
    for context in contexts {
        let mut of: Vec<(&str, i64)> = priorities
            .iter()
            .filter(|(_, c, _)| *c == context)
            .map(|(t, _, p)| (*t, *p))
            .collect();
        of.sort_by_key(|(_, p)| -p);
        let types: Vec<&str> = of
            .into_iter()
            .map(|(t, _)| t)
            .filter(|t| enabled.contains(t))
            .collect();
        out.insert(context.to_string(), json!(types));
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameterize_matches_rails_for_ascii() {
        assert_eq!(parameterize("Community"), "community");
        assert_eq!(parameterize("My  Links!"), "my-links");
        assert_eq!(parameterize("-a_b-"), "a_b");
    }
}
