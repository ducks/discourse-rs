//! Port of lib/guardian.rb: who the request runs as and what they may see.
//! Anonymous (Guardian::AnonymousUser) or a logged-in user with their
//! group memberships; the per-object predicates live with the models that
//! need them.

use chrono::NaiveDateTime;
use sqlx::PgConnection;

use crate::Unsupported;
use crate::session::current::SessionUser;
use crate::site_settings::{SettingError, SiteSettings};

/// `Group::AUTO_GROUPS`
pub mod auto_groups {
    pub const EVERYONE: i64 = 0;
    pub const ADMINS: i64 = 1;
    pub const MODERATORS: i64 = 2;
    pub const STAFF: i64 = 3;
    pub const ANONYMOUS_USERS: i64 = 4;
    pub const LOGGED_IN_USERS: i64 = 5;
    pub const TRUST_LEVEL_0: i64 = 10;
}

/// The logged-in half of a guardian.
#[derive(Debug, Clone)]
pub struct GuardianUser {
    pub user: SessionUser,
    /// `belonging_to_group_ids`
    pub group_ids: Vec<i64>,
    pub silenced: bool,
    /// `@secure_category_ids ||=`: read once per request, shared by the
    /// guardian's clones.
    pub secure_category_ids: std::sync::Arc<std::sync::OnceLock<Vec<i32>>>,
    pub setting_groups: SettingGroups,
}

/// site_setting_groups, the group lists that gate upcoming changes: read
/// once per request, shared by the guardian's clones.
#[derive(Debug, Clone, Default)]
pub struct SettingGroups(std::sync::Arc<std::sync::OnceLock<Vec<(String, String)>>>);

impl SettingGroups {
    /// The group list of `name`'s row, None without one.
    pub async fn get(
        &self,
        conn: &mut PgConnection,
        name: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        if self.0.get().is_none() {
            let rows: Vec<(String, String)> =
                sqlx::query_as("SELECT name, group_ids FROM site_setting_groups")
                    .fetch_all(conn)
                    .await?;
            let _ = self.0.set(rows);
        }
        Ok(self
            .0
            .get()
            .and_then(|rows| rows.iter().find(|(n, _)| n == name))
            .map(|(_, groups)| groups.clone()))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Guardian {
    user: Option<GuardianUser>,
    /// The request came with an API key, a user API key or a shared
    /// session key, not a browser's own session.
    delegated: bool,
}

impl Guardian {
    pub fn anonymous() -> Self {
        Guardian::default()
    }

    /// A guardian for a session's user, with the group memberships every
    /// `in_any_groups?` needs loaded once.
    pub async fn for_user(
        conn: &mut PgConnection,
        user: &SessionUser,
    ) -> Result<Guardian, sqlx::Error> {
        // One round-trip: the memberships and the silence in a row.
        let (group_ids, silenced): (Vec<i64>, bool) = sqlx::query_as(
            "SELECT COALESCE((SELECT array_agg(group_id::bigint ORDER BY group_id) FROM group_users WHERE user_id = $1), '{}'), \
                    silenced_till IS NOT NULL AND silenced_till > now() \
             FROM users WHERE id = $1",
        )
        .bind(user.id)
        .fetch_one(&mut *conn)
        .await?;
        Ok(Guardian {
            user: Some(GuardianUser {
                user: user.clone(),
                group_ids,
                silenced,
                secure_category_ids: Default::default(),
                setting_groups: Default::default(),
            }),
            delegated: false,
        })
    }

    /// The guardian of a logged-in half already loaded.
    pub fn from_logged_in(user: GuardianUser) -> Self {
        Guardian {
            user: Some(user),
            delegated: false,
        }
    }

    /// `bot_role_api_request?` or `shared_session_request?`
    pub fn is_delegated(&self) -> bool {
        self.delegated
    }

    pub fn delegated(mut self) -> Self {
        self.delegated = true;
        self
    }

    /// The logged-in half, with what was loaded for it.
    pub fn logged_in(&self) -> Option<&GuardianUser> {
        self.user.as_ref()
    }

    pub fn user(&self) -> Option<&SessionUser> {
        self.user.as_ref().map(|u| &u.user)
    }

    pub fn user_id(&self) -> Option<i32> {
        self.user().map(|u| u.id)
    }

    pub fn is_anonymous(&self) -> bool {
        self.user.is_none()
    }

    pub fn is_authenticated(&self) -> bool {
        self.user.is_some()
    }

    pub fn is_admin(&self) -> bool {
        self.user().is_some_and(|u| u.admin)
    }

    pub fn is_moderator(&self) -> bool {
        self.user().is_some_and(|u| u.moderator)
    }

    pub fn is_staff(&self) -> bool {
        self.is_admin() || self.is_moderator()
    }

    pub fn is_silenced(&self) -> bool {
        self.user.as_ref().is_some_and(|u| u.silenced)
    }

    /// `is_me?`
    pub fn is_me(&self, user_id: i32) -> bool {
        self.user_id() == Some(user_id)
    }

    /// `User#has_trust_level?`
    pub fn has_trust_level(&self, level: i32) -> bool {
        self.user()
            .is_some_and(|u| u.admin || u.moderator || u.staged || u.trust_level >= level)
    }

    /// `can_see_profile_sql`: can_see_profile? as a parenthesized
    /// condition over `users`.
    pub fn can_see_profile_sql(&self, settings: &SiteSettings) -> Result<String, SettingError> {
        if self.is_staff() {
            return Ok("(1 = 1)".into());
        }
        // public_can_see_profiles?
        if settings.get("hide_user_profiles_from_public")?.truthy() && self.is_anonymous() {
            return Ok("(1 = 0)".into());
        }
        let mut conditions: Vec<String> = Vec::new();
        if settings.get("allow_users_to_hide_profile")?.truthy() {
            conditions.push(
                "NOT EXISTS ( SELECT 1 FROM user_options WHERE user_options.user_id = users.id \
                 AND user_options.hide_profile )"
                    .into(),
            );
        }
        if settings.get("hide_new_user_profiles")?.truthy()
            && !settings.get("invite_only")?.truthy()
            && !settings.get("must_approve_users")?.truthy()
        {
            let staff_exempt = "users.admin OR users.moderator OR users.staged";
            if !self.has_trust_level(2) {
                conditions.push(format!(
                    "({staff_exempt} OR users.trust_level >= 2 OR EXISTS ( SELECT 1 FROM user_stats \
                     WHERE user_stats.user_id = users.id AND user_stats.post_count > 0 ))"
                ));
            }
            if !self.has_trust_level(1) {
                conditions.push(format!("({staff_exempt} OR users.trust_level >= 1)"));
            }
        }
        let mut sql = conditions
            .iter()
            .map(|c| format!("({c})"))
            .collect::<Vec<_>>()
            .join(" AND ");
        if sql.is_empty() {
            sql = "1 = 1".into();
        }
        if let Some(id) = self.user_id() {
            sql = format!("({sql}) OR users.id = {id}");
        }
        Ok(format!("({sql})"))
    }

    /// `can_skip_bump?`
    pub fn can_skip_bump(&self) -> bool {
        self.is_staff() || self.has_trust_level(4)
    }

    pub fn group_ids(&self) -> &[i64] {
        self.user
            .as_ref()
            .map(|u| u.group_ids.as_slice())
            .unwrap_or(&[])
    }

    /// `in_any_groups?`: everyone (0) counts for anyone unless the granular
    /// setting is on, logged_in_users (5) for any user, anonymous_users (4)
    /// for anonymous ones; otherwise membership.
    pub fn in_any_groups(
        &self,
        settings: &SiteSettings,
        group_ids: &[i64],
    ) -> Result<bool, SettingError> {
        let granular = settings
            .get("granular_anonymous_and_logged_in_groups_permissions")?
            .truthy();
        if !granular && group_ids.contains(&auto_groups::EVERYONE) {
            return Ok(true);
        }
        match &self.user {
            None => Ok(group_ids.contains(&auto_groups::ANONYMOUS_USERS)),
            Some(u) => Ok(group_ids.contains(&auto_groups::LOGGED_IN_USERS)
                || group_ids.iter().any(|id| u.group_ids.contains(id))),
        }
    }

    /// `in_any_groups?` with a `*_allowed_groups` setting.
    pub fn in_setting_groups(
        &self,
        settings: &SiteSettings,
        setting: &str,
    ) -> Result<bool, SettingError> {
        self.in_any_groups(settings, &settings.group_ids(setting)?)
    }

    /// `secure_category_ids`: categories the user may see despite
    /// read_restricted: every one for admins, group-granted ones otherwise.
    pub async fn secure_category_ids(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
    ) -> Result<Vec<i32>, GuardianError> {
        let Some(u) = &self.user else {
            return Ok(Vec::new());
        };
        if let Some(ids) = u.secure_category_ids.get() {
            return Ok(ids.clone());
        }
        let ids: Vec<i32> = if u.user.admin
            && !settings
                .get("suppress_secured_categories_from_admin")?
                .truthy()
        {
            sqlx::query_scalar("SELECT id FROM categories WHERE read_restricted = TRUE ORDER BY id")
                .fetch_all(conn)
                .await?
        } else {
            sqlx::query_scalar(
                "SELECT DISTINCT categories.id FROM categories \
             INNER JOIN category_groups ON categories.id = category_groups.category_id \
             INNER JOIN groups ON category_groups.group_id = groups.id \
             INNER JOIN group_users ON groups.id = group_users.group_id \
             WHERE group_users.user_id = $1 \
             UNION SELECT category_id FROM category_groups WHERE group_id = 5 ORDER BY 1",
            )
            .bind(u.user.id)
            .fetch_all(conn)
            .await?
        };
        Ok(u.secure_category_ids.get_or_init(|| ids).clone())
    }

    /// `allowed_category_ids` as a subquery, for composing into other SQL.
    pub fn allowed_category_ids_sql(
        &self,
        settings: &SiteSettings,
    ) -> Result<String, SettingError> {
        let public = "SELECT id FROM categories WHERE NOT read_restricted";
        let Some(u) = &self.user else {
            return Ok(public.to_string());
        };
        if u.user.admin
            && !settings
                .get("suppress_secured_categories_from_admin")?
                .truthy()
        {
            return Ok("SELECT id FROM categories".to_string());
        }
        Ok(format!(
            "{public} UNION SELECT categories.id FROM categories \
             INNER JOIN category_groups ON categories.id = category_groups.category_id \
             INNER JOIN group_users ON category_groups.group_id = group_users.group_id \
             WHERE group_users.user_id = {} \
             UNION SELECT category_id FROM category_groups WHERE group_id = 5",
            u.user.id
        ))
    }

    /// `allowed_category_ids`: public categories plus the secure ones.
    pub async fn allowed_category_ids(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
    ) -> Result<Vec<i32>, GuardianError> {
        let mut ids: Vec<i32> =
            sqlx::query_scalar("SELECT id FROM categories WHERE NOT read_restricted")
                .fetch_all(&mut *conn)
                .await?;
        ids.extend(self.secure_category_ids(conn, settings).await?);
        Ok(ids)
    }

    /// The SQL fragment `Topic.secured(guardian)` uses for categories: a
    /// category id list the caller binds.
    pub fn category_clause(&self, allowed: &[i32], column: &str) -> String {
        let list = allowed
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        if list.is_empty() {
            format!("{column} IS NULL")
        } else {
            format!("({column} IS NULL OR {column} IN ({list}))")
        }
    }

    /// `private_message_topic_scope`'s clause for the PMs the user is in,
    /// directly or through a group.
    pub fn private_message_clause(&self) -> Option<String> {
        let uid = self.user_id()?;
        Some(format!(
            "(topics.id IN (SELECT topic_id FROM topic_allowed_users WHERE user_id = {uid}) \
             OR topics.id IN (SELECT tg.topic_id FROM topic_allowed_groups tg \
                JOIN group_users gu ON gu.user_id = {uid} AND gu.group_id = tg.group_id))"
        ))
    }

    /// `private_message_topic_scope(scope)`'s condition on `topics`, past
    /// the scope's own: the PMs the user is in, and for moderators also
    /// official warnings and the topics with a pending flag
    /// (`Topic.has_flag_scope`: ReviewableFlaggedPost
    /// `pending_and_default_visible`, scored at least `min_score`).
    pub fn private_message_topic_clause(&self, min_score: f64) -> Option<String> {
        let pm = self.private_message_clause()?;
        if !self.is_moderator() {
            return Some(pm);
        }
        Some(format!(
            "({pm} OR topics.subtype = 'moderator_warning' \
              OR topics.id IN (SELECT reviewables.topic_id FROM reviewables \
                WHERE reviewables.type IN ('ReviewableFlaggedPost') AND reviewables.status = 0 \
                  AND (score >= {min_score:?})))"
        ))
    }

    /// `category_group_moderation_allowed?`
    pub fn category_group_moderation_allowed(
        &self,
        settings: &SiteSettings,
    ) -> Result<bool, SettingError> {
        Ok(self.is_authenticated() && settings.get("enable_category_group_moderation")?.truthy())
    }

    /// `category_group_moderator_scope` as a category id subquery.
    pub fn category_group_moderator_sql(&self) -> Option<String> {
        let uid = self.user_id()?;
        Some(format!(
            "SELECT categories.id FROM categories \
             INNER JOIN category_moderation_groups ON category_moderation_groups.category_id = categories.id \
             INNER JOIN groups ON groups.id = category_moderation_groups.group_id \
             INNER JOIN group_users ON group_users.group_id = groups.id \
             WHERE group_users.user_id = {uid}"
        ))
    }

    /// `visible_topic_scope(scope, deleted:)`'s condition on `topics`; None
    /// when the scope is left as it is (admins). `include_deleted` is
    /// `deleted: :include`.
    pub async fn visible_topic_clause(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
        include_deleted: bool,
    ) -> Result<Option<String>, GuardianError> {
        let suppress = settings
            .get("suppress_secured_categories_from_admin")?
            .truthy();
        if self.is_admin() && !suppress {
            return Ok(None);
        }
        let mut clauses = Vec::new();
        if !include_deleted && !self.can_delete_all_posts_and_topics(settings)? {
            let mut visible = "topics.deleted_at IS NULL".to_string();
            if self.category_group_moderation_allowed(settings)?
                && let Some(moderated) = self.category_group_moderator_sql()
            {
                visible = format!("({visible} OR topics.category_id IN ({moderated}))");
            }
            clauses.push(visible);
        }
        // secured_regular_topic_scope: Topic.secured, or for a staged user
        // their own topics in categories that take email from strangers.
        let mut secured = format!(
            "(topics.category_id IS NULL OR topics.category_id IN ({}))",
            self.allowed_category_ids_sql(settings)?
        );
        if let Some(u) = self.user().filter(|u| u.staged) {
            secured = format!(
                "({secured} OR topics.id IN (SELECT topics.id FROM topics \
                   INNER JOIN categories ON categories.id = topics.category_id \
                   WHERE categories.read_restricted \
                     AND NULLIF(BTRIM(categories.email_in, E' \\t\\r\\n\\f\\x0B'), '') IS NOT NULL \
                     AND categories.email_in_allow_strangers AND topics.user_id = {}))",
                u.id
            );
        }
        // Shared drafts hide regular topics only, never a participant's PM.
        if !self.can_see_shared_draft(settings)? {
            secured = format!(
                "{secured} AND NOT EXISTS (SELECT 1 FROM shared_drafts WHERE shared_drafts.topic_id = topics.id)"
            );
        }
        let regular = format!("(topics.archetype <> 'private_message' AND {secured})");
        let min_score = if self.is_moderator() {
            crate::reviewables::min_score(&mut *conn, settings).await?
        } else {
            0.0
        };
        clauses.push(match self.private_message_topic_clause(min_score) {
            Some(pm) => format!("({regular} OR (topics.archetype = 'private_message' AND {pm}))"),
            None => regular,
        });
        Ok(Some(clauses.join(" AND ")))
    }

    /// `filter_visible_posts(scope)` (`Post.secured`): `can_see_post?` as a
    /// condition on the posts table or alias `posts`. None for admins, who
    /// are unfiltered. Deleted posts still need the caller's own
    /// `deleted_at IS NULL` where Rails' default scope applies.
    /// `filter_visible_posts(scope, topic:)` is this with the topic id
    /// constrained: visible_topic_scope matches `can_see_topic?`.
    pub async fn visible_posts_clause(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
        posts: &str,
    ) -> Result<Option<String>, GuardianError> {
        let Some(posts_clause) = self.visible_posts_without_topic_check_clause(settings, posts)?
        else {
            return Ok(None);
        };
        let topics = self
            .visible_topic_clause(&mut *conn, settings, false)
            .await?
            .unwrap_or_else(|| "TRUE".to_string());
        Ok(Some(format!(
            "{posts_clause} AND EXISTS (SELECT 1 FROM topics WHERE topics.id = {posts}.topic_id AND {topics})"
        )))
    }

    /// `filter_visible_posts_without_topic_check(scope)` (eed278d3901): the
    /// post type and post state rules of `filter_visible_posts`, the
    /// topic left to the caller. None for admins, who are unfiltered.
    pub fn visible_posts_without_topic_check_clause(
        &self,
        settings: &SiteSettings,
        posts: &str,
    ) -> Result<Option<String>, GuardianError> {
        if self.is_admin() {
            return Ok(None);
        }
        let types = self
            .visible_post_types(settings)?
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let mut clauses = vec![format!("{posts}.post_type IN ({types})")];
        if !self.is_moderator() {
            let rules = self.visible_post_state_sql(settings, posts)?;
            let moderated = if self.category_group_moderation_allowed(settings)? {
                self.category_group_moderator_sql()
            } else {
                None
            };
            clauses.push(match moderated {
                Some(ids) => format!(
                    "(({rules}) OR EXISTS (SELECT 1 FROM topics \
                       WHERE topics.id = {posts}.topic_id AND topics.category_id IN ({ids})))"
                ),
                None => format!("({rules})"),
            });
        }
        Ok(Some(clauses.join(" AND ")))
    }

    /// `visible_post_state_sql`: the deleted and hidden rules of
    /// `can_see_post?` for a viewer who isn't a moderator.
    fn visible_post_state_sql(
        &self,
        settings: &SiteSettings,
        posts: &str,
    ) -> Result<String, GuardianError> {
        let mut deleted = format!("{posts}.deleted_at IS NULL");
        if let Some(u) = self.user()
            && self.has_trust_level(4)
        {
            // TL4 sees what it deleted, unless it is an anonymous-mode
            // shadow (`User#anonymous?`).
            let anonymous = if settings.get("allow_anonymous_mode")?.truthy() && u.trust_level >= 1
            {
                format!(
                    " AND NOT EXISTS (SELECT 1 FROM anonymous_users \
                       WHERE anonymous_users.user_id = {})",
                    u.id
                )
            } else {
                String::new()
            };
            deleted = format!(
                "({deleted} OR ({posts}.deleted_by_id = {}{anonymous}))",
                u.id
            );
        }
        if self.all_hidden_posts_seen(settings)? {
            return Ok(deleted);
        }
        let hidden = match self.user_id() {
            Some(uid) => format!("({posts}.hidden = FALSE OR {posts}.user_id = {uid})"),
            None => format!("{posts}.hidden = FALSE"),
        };
        Ok(format!("{deleted} AND {hidden}"))
    }

    /// `can_see_all_hidden_posts?(nil)`, no category asked about.
    fn all_hidden_posts_seen(&self, settings: &SiteSettings) -> Result<bool, GuardianError> {
        Ok(!(self.is_anonymous()
            && !settings
                .get("granular_anonymous_and_logged_in_groups_permissions")?
                .truthy())
            && self.in_setting_groups(settings, "hidden_post_visible_groups")?)
    }

    /// `filter_hidden_posts(records)` as a condition over `posts` and
    /// `topics`; None where the records are left as they are.
    pub fn hidden_posts_clause(
        &self,
        settings: &SiteSettings,
    ) -> Result<Option<String>, GuardianError> {
        if self.all_hidden_posts_seen(settings)? {
            return Ok(None);
        }
        let Some(uid) = self.user_id() else {
            return Ok(Some("posts.hidden = FALSE".into()));
        };
        let mut seen = format!("posts.hidden = FALSE OR posts.user_id = {uid}");
        if self.category_group_moderation_allowed(settings)?
            && let Some(moderated) = self.category_group_moderator_sql()
        {
            seen.push_str(&format!(" OR topics.category_id IN ({moderated})"));
        }
        Ok(Some(format!("({seen})")))
    }

    /// `can_see_topic_ids(topic_ids:)`: the given ids the guardian may
    /// see (`visible_topic_scope`), in the order given. Admins see all.
    pub async fn can_see_topic_ids(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
        topic_ids: &[i32],
    ) -> Result<Vec<i32>, GuardianError> {
        if topic_ids.is_empty() {
            return Ok(Vec::new());
        }
        let Some(visible) = self
            .visible_topic_clause(&mut *conn, settings, false)
            .await?
        else {
            return Ok(topic_ids.to_vec());
        };
        let ids: Vec<i32> = sqlx::query_scalar(&format!(
            "SELECT topics.id FROM topics WHERE topics.id = ANY($1) AND {visible}"
        ))
        .bind(topic_ids)
        .fetch_all(conn)
        .await?;
        Ok(topic_ids
            .iter()
            .copied()
            .filter(|id| ids.contains(id))
            .collect())
    }

    /// `can_see_shared_draft?`
    pub fn can_see_shared_draft(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        if self.is_anonymous() {
            return Ok(false);
        }
        self.in_setting_groups(settings, "shared_drafts_allowed_groups")
    }

    /// `user.interactive_bot?`
    pub fn is_interactive_bot(&self) -> bool {
        self.user().is_some_and(|u| u.is_interactive_bot())
    }

    /// `can_see_whispers?`: whisperers (and staff within the whisper groups).
    pub fn can_see_whispers(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        self.is_whisperer(settings)
    }

    /// `User#whisperer?`
    pub fn is_whisperer(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        let Some(u) = &self.user else {
            return Ok(false);
        };
        let groups = settings.group_ids("whispers_allowed_groups")?;
        if groups.is_empty() {
            return Ok(false);
        }
        Ok(u.user.admin || groups.iter().any(|g| u.group_ids.contains(g)))
    }

    /// `can_see_deleted_posts?`: staff.
    pub fn can_see_deleted_posts(&self) -> bool {
        self.is_staff()
    }

    /// `can_see_unlisted_topics?`: staff or TL4.
    pub fn can_see_unlisted_topics(&self) -> bool {
        self.is_staff() || self.has_trust_level(4)
    }

    /// `!SpamRule::AutoSilence.prevent_posting?`: silenced users and new
    /// users the flag score would auto-silence cannot post anywhere.
    pub async fn can_create_post_anywhere(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
    ) -> Result<bool, GuardianError> {
        let Some(u) = &self.user else {
            return Ok(false);
        };
        if u.silenced {
            return Ok(false);
        }
        if self.has_trust_level(1) || u.user.staged {
            return Ok(true);
        }
        let needed = settings.get("num_users_to_silence_new_user")?.to_i();
        if needed <= 0 {
            return Ok(true);
        }
        let (total, count): (Option<f64>, i64) = sqlx::query_as(
            "SELECT SUM(rs.score)::float8, COUNT(DISTINCT rs.user_id) FROM reviewables r \
             INNER JOIN reviewable_scores rs ON rs.reviewable_id = r.id \
             WHERE r.target_created_by_id = $1 AND rs.reviewable_score_type = 8 AND rs.status IN (0, 1)",
        )
        .bind(u.user.id)
        .fetch_one(&mut *conn)
        .await?;
        if total.unwrap_or(0.0) > 0.0 && count >= needed {
            return Err(Unsupported("spam auto-silence scoring").into());
        }
        Ok(true)
    }

    /// `can_create_topic?(nil)`: staff, or a member of
    /// create_topic_allowed_groups who may post and has some category
    /// (`Category.topic_create_allowed`) to post in.
    pub async fn can_create_topic(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
    ) -> Result<bool, GuardianError> {
        let Some(u) = &self.user else {
            return Ok(false);
        };
        if self.is_staff() {
            return Ok(true);
        }
        if !self.in_setting_groups(settings, "create_topic_allowed_groups")?
            || !self.can_create_post_anywhere(&mut *conn, settings).await?
        {
            return Ok(false);
        }
        let uncategorized = settings.get("uncategorized_category_id")?.to_i() as i32;
        let exclude_uncategorized = !settings.get("allow_uncategorized_topics")?.truthy();
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM categories \
             WHERE (($2 AND LENGTH(COALESCE(email_in, '')) > 0 AND email_in_allow_strangers) \
                    OR categories.id NOT IN (SELECT category_id FROM category_groups) \
                    OR categories.id IN (SELECT category_id FROM category_groups WHERE permission_type IN (1) \
                        AND (group_id IN (0, 5) OR group_id IN (SELECT group_id FROM group_users WHERE user_id = $1)))) \
             AND (NOT $3 OR categories.id <> $4))",
        )
        .bind(u.user.id)
        .bind(u.user.staged)
        .bind(exclude_uncategorized)
        .bind(uncategorized)
        .fetch_one(conn)
        .await?)
    }

    /// `Category.topic_create_allowed(guardian).pluck(:id)`: none for
    /// anonymous users, every category for admins.
    pub async fn topic_create_allowed_category_ids(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
    ) -> Result<Vec<i32>, GuardianError> {
        let Some(u) = &self.user else {
            return Ok(Vec::new());
        };
        if u.user.admin {
            return Ok(sqlx::query_scalar("SELECT id FROM categories ORDER BY id")
                .fetch_all(conn)
                .await?);
        }
        let uncategorized = settings.get("uncategorized_category_id")?.to_i() as i32;
        let exclude_uncategorized =
            !settings.get("allow_uncategorized_topics")?.truthy() && !self.is_staff();
        Ok(sqlx::query_scalar(
            "SELECT id FROM categories \
             WHERE (($2 AND LENGTH(COALESCE(email_in, '')) > 0 AND email_in_allow_strangers) \
                    OR categories.id NOT IN (SELECT category_id FROM category_groups) \
                    OR categories.id IN (SELECT category_id FROM category_groups WHERE permission_type IN (1) \
                        AND (group_id IN (0, 5) OR group_id IN (SELECT group_id FROM group_users WHERE user_id = $1)))) \
             AND (NOT $3 OR categories.id <> $4) ORDER BY id",
        )
        .bind(u.user.id)
        .bind(u.user.staged)
        .bind(exclude_uncategorized)
        .bind(uncategorized)
        .fetch_all(conn)
        .await?)
    }

    /// `UserOption#treat_as_new_topic_start_date`; None for anonymous.
    pub async fn treat_as_new_topic_start_date(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
    ) -> Result<Option<NaiveDateTime>, GuardianError> {
        let Some(u) = &self.user else {
            return Ok(None);
        };
        treat_as_new_topic_start_date_for(conn, settings, u.user.id).await
    }

    /// `UpcomingChanges.enabled_for_user?(name, user)`: the setting is on
    /// and, when it has a group list in site_setting_groups, the user is
    /// in one of them.
    pub async fn upcoming_change_enabled(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
        name: &str,
    ) -> Result<bool, GuardianError> {
        if !settings.get(name)?.truthy() {
            return Ok(false);
        }
        let groups: Option<String> = match &self.user {
            Some(u) => u.setting_groups.get(conn, name).await?,
            None => {
                sqlx::query_scalar("SELECT group_ids FROM site_setting_groups WHERE name = $1")
                    .bind(name)
                    .fetch_optional(&mut *conn)
                    .await?
            }
        };
        let ids: Vec<i64> = groups
            .unwrap_or_default()
            .split('|')
            .filter(|s| !s.is_empty())
            .map(crate::ruby::to_i)
            .collect();
        match &self.user {
            _ if ids.is_empty() => Ok(true),
            // Anonymous users only when the anonymous users group is listed.
            None => Ok(ids.contains(&auto_groups::ANONYMOUS_USERS)),
            Some(_) => Ok(self.in_any_groups(settings, &ids)?),
        }
    }

    /// `Tag.topic_count_column(guardian)`: the staff count for staff or
    /// when secure categories count for everyone.
    pub fn tag_count_column(&self, settings: &SiteSettings) -> Result<&'static str, SettingError> {
        Ok(
            if self.is_staff()
                || settings
                    .get("include_secure_categories_in_tag_counts")?
                    .truthy()
            {
                "staff_topic_count"
            } else {
                "public_topic_count"
            },
        )
    }

    /// UserGuardian#can_delete_user?: never an admin; oneself unless
    /// DiscourseConnect is on and within delete_user_self_max_post_count;
    /// staff any other (a moderator only by an admin) with few posts or
    /// a first post newer than delete_user_max_post_age days.
    pub async fn can_delete_user(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
        user: &DeletableUser,
    ) -> Result<bool, GuardianError> {
        if user.admin {
            return Ok(false);
        }
        if self.is_me(user.id) {
            if settings.get("enable_discourse_connect")?.truthy() {
                return Ok(false);
            }
            let max = settings.get("delete_user_self_max_post_count")?.to_i();
            return Ok(!user.has_more_posts_than(conn, max).await?);
        }
        if !self.is_staff() || (user.moderator && !self.is_admin()) {
            return Ok(false);
        }
        let Some(first_post) = user.first_post_created_at else {
            return Ok(true);
        };
        if !user
            .has_more_posts_than(conn, MAX_STAFF_DELETE_POST_COUNT)
            .await?
        {
            return Ok(true);
        }
        let days = settings.get("delete_user_max_post_age")?.to_i();
        Ok(first_post > crate::clock::now_naive() - chrono::Duration::days(days))
    }

    /// `can_mute_users?`: staff or TL1+.
    pub fn can_mute_users(&self) -> bool {
        self.user()
            .is_some_and(|u| u.admin || u.moderator || u.trust_level >= 1)
    }

    /// `can_ignore_users?`: staff or ignore_allowed_groups.
    pub fn can_ignore_users(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        if self.is_anonymous() {
            return Ok(false);
        }
        Ok(self.is_staff() || self.in_setting_groups(settings, "ignore_allowed_groups")?)
    }

    /// `can_send_private_messages?`: bots and system aside, members of
    /// personal_message_enabled_groups.
    pub fn can_send_private_messages(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        let Some(u) = self.user() else {
            return Ok(false);
        };
        if u.id < 0 {
            return Ok(true);
        }
        self.in_setting_groups(settings, "personal_message_enabled_groups")
    }

    /// TagGuardian#can_create_tag?
    pub fn can_create_tag(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        Ok(settings.get("tagging_enabled")?.truthy()
            && self.in_any_groups(settings, &settings.group_ids("create_tag_allowed_groups")?)?)
    }

    /// TagGuardian#can_tag_topics?
    pub fn can_tag_topics(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        Ok(settings.get("tagging_enabled")?.truthy()
            && self.in_any_groups(settings, &settings.group_ids("tag_topic_allowed_groups")?)?)
    }

    /// TagGuardian#can_tag_pms?: the system user, else pm_tags_allowed_for_groups.
    pub fn can_tag_pms(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        if self.is_anonymous() {
            return Ok(false);
        }
        if self.user_id() == Some(-1) {
            return Ok(settings.get("tagging_enabled")?.truthy());
        }
        Ok(settings.get("tagging_enabled")?.truthy()
            && self.in_setting_groups(settings, "pm_tags_allowed_for_groups")?)
    }

    /// `can_search?`: `authenticated? || allow_anonymous_search`
    pub fn can_search(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        Ok(self.is_authenticated() || settings.get("allow_anonymous_search")?.truthy())
    }

    /// `can_lazy_load_categories?`
    pub fn can_lazy_load_categories(&self, settings: &SiteSettings) -> Result<bool, SettingError> {
        self.in_any_groups(
            settings,
            &settings.group_ids("lazy_load_categories_groups")?,
        )
    }
}

type NewTopicRow = (
    NaiveDateTime,
    Option<NaiveDateTime>,
    Option<NaiveDateTime>,
    Option<i32>,
);

#[derive(Debug)]
pub enum GuardianError {
    Db(sqlx::Error),
    Setting(SettingError),
    Unsupported(Unsupported),
}

impl std::fmt::Display for GuardianError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuardianError::Db(e) => write!(f, "database: {e}"),
            GuardianError::Setting(e) => e.fmt(f),
            GuardianError::Unsupported(e) => e.fmt(f),
        }
    }
}

impl From<Unsupported> for GuardianError {
    fn from(e: Unsupported) -> Self {
        GuardianError::Unsupported(e)
    }
}

impl std::error::Error for GuardianError {}

impl From<sqlx::Error> for GuardianError {
    fn from(e: sqlx::Error) -> Self {
        GuardianError::Db(e)
    }
}

impl From<SettingError> for GuardianError {
    fn from(e: SettingError) -> Self {
        GuardianError::Setting(e)
    }
}

/// `User::MAX_STAFF_DELETE_POST_COUNT`
pub const MAX_STAFF_DELETE_POST_COUNT: i64 = 5;

/// What `can_delete_user?` reads of the user to delete.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeletableUser {
    pub id: i32,
    pub admin: bool,
    pub moderator: bool,
    /// user_stats' counts; None without a user_stats row.
    pub topic_count: Option<i32>,
    pub post_count: Option<i32>,
    pub first_post_created_at: Option<NaiveDateTime>,
}

impl DeletableUser {
    pub async fn load(conn: &mut PgConnection, id: i32) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as(
            "SELECT u.id, u.admin, u.moderator, s.topic_count, s.post_count, s.first_post_created_at \
             FROM users u LEFT JOIN user_stats s ON s.user_id = u.id WHERE u.id = $1",
        )
        .bind(id)
        .fetch_optional(conn)
        .await
    }

    /// `User#has_more_posts_than?(max)`: the stats' counts, then the live
    /// posts in live topics, a message's only when someone else (or a
    /// group) is in it.
    pub async fn has_more_posts_than(
        &self,
        conn: &mut PgConnection,
        max: i64,
    ) -> Result<bool, sqlx::Error> {
        if let (Some(t), Some(p)) = (self.topic_count, self.post_count)
            && i64::from(t + p) > max
        {
            return Ok(true);
        }
        if max < 0 {
            return Ok(true);
        }
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(1) FROM (SELECT 1 FROM posts p JOIN topics t ON (p.topic_id = t.id) \
               WHERE p.user_id = $1 AND p.deleted_at IS NULL AND t.deleted_at IS NULL AND \
                 (t.archetype <> 'private_message' OR \
                  EXISTS (SELECT 1 FROM topic_allowed_users a \
                          WHERE a.topic_id = t.id AND a.user_id > 0 AND a.user_id <> $1) OR \
                  EXISTS (SELECT 1 FROM topic_allowed_groups g WHERE g.topic_id = p.topic_id)) \
               LIMIT $2) x",
        )
        .bind(self.id)
        .bind(max + 1)
        .fetch_one(conn)
        .await?;
        Ok(n > max)
    }
}

/// `UserOption#treat_as_new_topic_start_date` for a user.
pub async fn treat_as_new_topic_start_date_for(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    user_id: i32,
) -> Result<Option<NaiveDateTime>, GuardianError> {
    let row: Option<NewTopicRow> = sqlx::query_as(
        "SELECT u.created_at, u.previous_visit_at, us.new_since, uo.new_topic_duration_minutes \
         FROM users u LEFT JOIN user_stats us ON us.user_id = u.id \
         LEFT JOIN user_options uo ON uo.user_id = u.id WHERE u.id = $1",
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((created_at, previous_visit_at, new_since, minutes)) = row else {
        return Ok(None);
    };
    let duration = minutes.map(i64::from).unwrap_or(
        settings
            .get("default_other_new_topic_duration_minutes")?
            .to_i(),
    );
    let now = crate::clock::now_naive();
    let base = match duration {
        -1 => created_at,
        -2 => previous_visit_at.or(new_since).unwrap_or(created_at),
        minutes => now - chrono::Duration::minutes(minutes),
    };
    let min_new = chrono::DateTime::from_timestamp(settings.get("min_new_topics_time")?.to_i(), 0)
        .map(|t| t.naive_utc())
        .unwrap_or(created_at);
    Ok(Some(base.max(created_at).max(min_new)))
}
