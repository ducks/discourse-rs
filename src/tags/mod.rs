//! Tags: lookup (app/models/tag.rb), visibility
//! (lib/discourse_tagging.rb visible_tags / hidden_tags / staff_tag_names)
//! and TagSerializer.

pub mod groups;
pub mod groups_view;
pub mod tagging;
pub mod writes;

use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::guardian::{Guardian, GuardianError};
use crate::site_settings::{SettingError, SiteSettings};

/// `permitted_tags_for_groups`: the tag in `column` is in no permissioned
/// tag group, or in one granting a group of `groups` (SQL for their ids).
fn permitted_for_groups(column: &str, groups: &str) -> String {
    format!(
        "({column} NOT IN ( \
            SELECT tgm.tag_id FROM tag_group_memberships tgm \
            JOIN tag_group_permissions tgp ON tgp.tag_group_id = tgm.tag_group_id) \
          OR {column} IN ( \
            SELECT tgm.tag_id FROM tag_group_permissions tgp \
            JOIN tag_group_memberships tgm ON tgm.tag_group_id = tgp.tag_group_id \
            WHERE tgp.group_id IN ({groups})))"
    )
}

/// `tags_in_accessible_categories`: the tag in `column` is restricted to
/// no category, or to one of `categories` (SQL for their ids).
fn in_categories(column: &str, categories: &str) -> String {
    format!(
        "({column} NOT IN ( \
            SELECT tag_id FROM category_tags \
            UNION SELECT tgm.tag_id FROM tag_group_memberships tgm \
            JOIN category_tag_groups ctg ON ctg.tag_group_id = tgm.tag_group_id) \
          OR {column} IN ( \
            SELECT tag_id FROM category_tags WHERE category_id IN ({categories}) \
            UNION SELECT tgm.tag_id FROM tag_group_memberships tgm \
            JOIN category_tag_groups ctg ON ctg.tag_group_id = tgm.tag_group_id \
            AND ctg.category_id IN ({categories})))"
    )
}

/// `where_row_and_target_in`: `tags` passing, a synonym only with its
/// target (addf3c4b641).
fn with_target(condition: impl Fn(&str) -> String) -> String {
    format!(
        "({} AND (tags.target_tag_id IS NULL OR {}))",
        condition("tags.id"),
        condition("tags.target_tag_id")
    )
}

/// `DiscourseTagging.visible_tags_for_groups(group_ids:, category_ids:)`
/// as a condition on `tags`, each list SQL for its ids.
pub fn visible_tags_for_groups(groups: &str, categories: &str) -> String {
    with_target(|column| {
        format!(
            "{} AND {}",
            permitted_for_groups(column, groups),
            in_categories(column, categories)
        )
    })
}

/// `DiscourseTagging.permitted_group_ids_query`: everyone, and the user's
/// groups.
fn permitted_groups_sql(guardian: &Guardian) -> String {
    match guardian.user_id() {
        Some(id) => format!("SELECT 0 UNION SELECT group_id FROM group_users WHERE user_id = {id}"),
        None => "SELECT 0".to_string(),
    }
}

/// `DiscourseTagging.visible_tags(guardian)` as a WHERE fragment over
/// `tags`: everything for admins; otherwise not in a permissioned tag
/// group unless one grants a permitted group (everyone, or one of the
/// user's), and not restricted to categories outside the allowed ones; a
/// synonym only with its target.
pub fn visible_tags_where(
    guardian: &Guardian,
    settings: &SiteSettings,
) -> Result<String, SettingError> {
    if guardian.is_admin() {
        return Ok("TRUE".to_string());
    }
    Ok(visible_tags_for_groups(
        &permitted_groups_sql(guardian),
        &guardian.allowed_category_ids_sql(settings)?,
    ))
}

/// `DiscourseTagging.hidden_tags(guardian)` as a condition on `tags`: in
/// permissioned tag groups none of which grants a permitted group, or a
/// synonym that isn't visible with its target. None for admins.
pub fn hidden_tags_where(
    guardian: &Guardian,
    settings: &SiteSettings,
) -> Result<String, SettingError> {
    if guardian.is_admin() {
        return Ok("FALSE".to_string());
    }
    let groups = permitted_groups_sql(guardian);
    Ok(format!(
        "(NOT {} OR (tags.target_tag_id IS NOT NULL AND NOT {}))",
        permitted_for_groups("tags.id", &groups),
        visible_tags_for_groups(&groups, &guardian.allowed_category_ids_sql(settings)?)
    ))
}

/// `TagUser.visible_tags_for(user, guardian)` as a condition on `tags`:
/// those `user` sees, and for another viewer who isn't an admin those
/// they see too.
pub fn tag_user_visible_where(
    user: &Guardian,
    viewer: &Guardian,
    settings: &SiteSettings,
) -> Result<String, SettingError> {
    let visible = visible_tags_where(user, settings)?;
    if viewer.user_id() == user.user_id() || viewer.is_admin() {
        return Ok(visible);
    }
    Ok(format!(
        "({visible} AND {})",
        visible_tags_where(viewer, settings)?
    ))
}

/// `TagUser.notification_levels_for(user, guardian:)`: id, name, slug and
/// level of each, in `order`.
pub async fn notification_levels_for(
    conn: &mut PgConnection,
    user: &Guardian,
    viewer: &Guardian,
    settings: &SiteSettings,
    order: &str,
) -> Result<Vec<(i32, String, Option<String>, i32)>, GuardianError> {
    let visible = tag_user_visible_where(user, viewer, settings)?;
    Ok(sqlx::query_as(&format!(
        "SELECT tags.id, tags.name, tags.slug, tag_users.notification_level \
         FROM tag_users JOIN tags ON tags.id = tag_users.tag_id \
         WHERE tag_users.user_id = $1 AND {visible} ORDER BY {order}"
    ))
    .bind(user.user_id())
    .fetch_all(conn)
    .await?)
}

/// `TagGroup.visible(guardian)` as a WHERE fragment over `tag_groups` (its
/// columns unqualified): everything for admins; otherwise the groups
/// restricted to a category the user may see or to none, that a
/// permitted group may see.
pub fn visible_tag_groups_where(
    guardian: &Guardian,
    settings: &SiteSettings,
) -> Result<String, SettingError> {
    if guardian.is_admin() {
        return Ok("TRUE".to_string());
    }
    let allowed = guardian.allowed_category_ids_sql(settings)?;
    let groups = crate::tagging::permitted_group_ids(guardian)
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    Ok(format!(
        "(id IN (SELECT tag_group_id FROM category_tag_groups WHERE category_id IN ({allowed})) \
          OR id NOT IN (SELECT tag_group_id FROM category_tag_groups)) \
         AND id IN (SELECT tag_group_id FROM tag_group_permissions WHERE group_id IN ({groups}))"
    ))
}

/// `DiscourseTagging.visible_tag_ids_resolving_synonyms`: the visible
/// tags named (any case), each synonym as its target, the targets kept
/// only if visible too. `visible` is visible_tags_where's fragment.
pub async fn visible_tag_ids_resolving_synonyms(
    conn: &mut sqlx::PgConnection,
    visible: &str,
    names: &[String],
) -> Result<Vec<i32>, sqlx::Error> {
    let lowered: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
    sqlx::query_scalar(&format!(
        "SELECT tags.id FROM tags WHERE {visible} AND tags.id IN ( \
           SELECT COALESCE(target_tag_id, id) FROM tags WHERE {visible} AND lower(name) = ANY($1)) \
         ORDER BY tags.id"
    ))
    .bind(&lowered)
    .fetch_all(&mut *conn)
    .await
}

/// `tags.id IN (visible tag ids)`, for joins from topic_tags.
pub fn visible_tag_ids_subquery(
    guardian: &Guardian,
    settings: &SiteSettings,
) -> Result<String, SettingError> {
    Ok(format!(
        "(SELECT tags.id FROM tags WHERE {})",
        visible_tags_where(guardian, settings)?
    ))
}
/// `TagUser.lookup(user, :muted).pluck(:tag_id)`: the user's muted tags
/// they can see (`TagUser.visible_for`, 65db4f605a3).
pub async fn muted_tag_ids(
    conn: &mut PgConnection,
    guardian: &Guardian,
    settings: &SiteSettings,
    user_id: i32,
) -> Result<Vec<i32>, GuardianError> {
    Ok(sqlx::query_scalar(&format!(
        "SELECT tag_id FROM tag_users WHERE user_id = $1 AND notification_level = 0 \
         AND tag_id IN {} ORDER BY tag_id",
        visible_tag_ids_subquery(guardian, settings)?
    ))
    .bind(user_id)
    .fetch_all(conn)
    .await?)
}

/// `TopicQuery#remove_muted_tags`' condition on `topics` (65db4f605a3):
/// no muted tag on the topic, or under only_muted a tag that is neither
/// muted nor hidden from the user; with `watched_category` (watched
/// precedence over muted, categories not skipped) a watched category in
/// `category_users`. None when nothing is removed.
pub fn remove_muted_tags_condition(
    guardian: &Guardian,
    settings: &SiteSettings,
    muted_tag_ids: &[i32],
    watched_category: bool,
) -> Result<Option<String>, SettingError> {
    if muted_tag_ids.is_empty() {
        return Ok(None);
    }
    let ids = muted_tag_ids
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut allowed = format!(
        "NOT EXISTS (SELECT 1 FROM topic_tags tt WHERE tt.topic_id = topics.id \
         AND tt.tag_id IN ({ids}))"
    );
    match settings
        .get("remove_muted_tags_from_latest")?
        .to_s()
        .as_str()
    {
        "always" => {}
        "only_muted" => allowed.push_str(&format!(
            " OR EXISTS (SELECT 1 FROM topic_tags tt WHERE tt.topic_id = topics.id \
             AND tt.tag_id NOT IN ({ids}) AND tt.tag_id IN {})",
            visible_tag_ids_subquery(guardian, settings)?
        )),
        _ => return Ok(None),
    }
    if watched_category {
        allowed.push_str(" OR category_users.notification_level >= 3");
    }
    Ok(Some(format!("({allowed})")))
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Tag {
    pub id: i32,
    pub name: String,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub description_cooked: Option<String>,
    pub public_topic_count: i32,
    pub staff_topic_count: i32,
    pub pm_topic_count: i32,
    pub target_tag_id: Option<i32>,
}

/// `DiscourseTagging.filter_visible_in_accessible_categories` as a
/// condition on `tags`.
pub fn in_accessible_categories_where(
    guardian: &Guardian,
    settings: &SiteSettings,
) -> Result<String, GuardianError> {
    if guardian.is_admin() {
        return Ok("TRUE".to_string());
    }
    let allowed = guardian.allowed_category_ids_sql(settings)?;
    Ok(with_target(|column| in_categories(column, &allowed)))
}

const COLUMNS: &str = "id, name, slug, description, description_cooked, public_topic_count, staff_topic_count, pm_topic_count, target_tag_id";

impl Tag {
    /// `Tag.find_by_name`: case-insensitive.
    pub async fn find_by_name(
        conn: &mut PgConnection,
        name: &str,
    ) -> Result<Option<Tag>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM tags WHERE lower(name) = $1 LIMIT 1"
        ))
        .bind(name.to_lowercase())
        .fetch_optional(conn)
        .await
    }

    pub async fn find(conn: &mut PgConnection, id: i32) -> Result<Option<Tag>, sqlx::Error> {
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM tags WHERE id = $1"))
            .bind(id)
            .fetch_optional(conn)
            .await
    }

    /// `Tag.where(id: ids)`, by id.
    pub async fn find_all(conn: &mut PgConnection, ids: &[i32]) -> Result<Vec<Tag>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM tags WHERE id = ANY($1) ORDER BY id"
        ))
        .bind(ids)
        .fetch_all(conn)
        .await
    }

    /// `slug_for_url`
    pub fn slug_for_url(&self) -> String {
        match self.slug.as_deref().filter(|s| !s.is_empty()) {
            Some(s) => s.to_string(),
            None => format!("{}-tag", self.id),
        }
    }

    /// `Tag#url`: `/tag/<slug>/<id>`.
    pub fn url(&self, base_path: &str) -> String {
        format!("{base_path}/tag/{}/{}", self.slug_for_url(), self.id)
    }

    /// `guardian.can_see_tag?`: not among hidden_tag_names. Admins see
    /// every tag.
    pub async fn visible_to(
        &self,
        conn: &mut PgConnection,
        guardian: &Guardian,
        settings: &SiteSettings,
    ) -> Result<bool, GuardianError> {
        let hidden = hidden_tags_where(guardian, settings)?;
        Ok(sqlx::query_scalar(&format!(
            "SELECT EXISTS (SELECT 1 FROM tags WHERE tags.id = $1 AND NOT {hidden})"
        ))
        .bind(self.id)
        .fetch_one(conn)
        .await?)
    }

    /// `Tag#visible_in_accessible_categories?`
    /// (`DiscourseTagging.filter_visible_in_accessible_categories`): not
    /// restricted to any category, or restricted to one the guardian may
    /// see, directly or through a tag group. Admins see every tag.
    pub async fn visible_in_accessible_categories(
        &self,
        conn: &mut PgConnection,
        guardian: &Guardian,
        settings: &SiteSettings,
    ) -> Result<bool, GuardianError> {
        let visible = in_accessible_categories_where(guardian, settings)?;
        Ok(sqlx::query_scalar(&format!(
            "SELECT EXISTS (SELECT 1 FROM tags WHERE tags.id = $1 AND {visible})"
        ))
        .bind(self.id)
        .fetch_one(conn)
        .await?)
    }

    /// `can_edit_tag?`: in edit_tags_allowed_groups, seeing the tag and
    /// one of the categories it is restricted to, if any (cb61730b4bb).
    pub async fn editable_by(
        &self,
        conn: &mut PgConnection,
        guardian: &Guardian,
        settings: &SiteSettings,
    ) -> Result<bool, GuardianError> {
        Ok(settings.get("tagging_enabled")?.truthy()
            && guardian.user_id().is_some()
            && guardian.in_setting_groups(settings, "edit_tags_allowed_groups")?
            && self.visible_to(&mut *conn, guardian, settings).await?
            && self
                .visible_in_accessible_categories(conn, guardian, settings)
                .await?)
    }

    /// `DiscourseTagging.staff_tag_names.include?(name)`: in a group that is
    /// read-only (permission 3) for everyone.
    pub async fn is_staff(&self, conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tag_group_memberships tgm \
             JOIN tag_group_permissions tgp ON tgp.tag_group_id = tgm.tag_group_id \
             WHERE tgm.tag_id = $1 AND tgp.group_id = 0 AND tgp.permission_type = 3)",
        )
        .bind(self.id)
        .fetch_one(conn)
        .await
    }

    /// TagSerializer for anonymous users (public_topic_count).
    /// TagSerializer: `topic_count` is the staff count for staff.
    pub async fn serialize(
        &self,
        conn: &mut PgConnection,
        guardian: &Guardian,
        settings: &SiteSettings,
    ) -> Result<Value, GuardianError> {
        let topic_count = if guardian.tag_count_column(settings)? == "staff_topic_count" {
            self.staff_topic_count
        } else {
            self.public_topic_count
        };
        Ok(json!({
            "id": self.id,
            "name": self.name,
            "slug": self.slug_for_url(),
            "topic_count": topic_count,
            "staff": self.is_staff(conn).await?,
            "description": self.description,
            "description_cooked": self.description_cooked,
        }))
    }

    /// `tag_counts_json` entry on /tags.json for a base tag.
    pub fn counts_json(&self) -> Value {
        json!({
            "id": self.id,
            "text": self.name,
            "name": self.name,
            "slug": self.slug_for_url(),
            "description": self.description,
            "count": self.public_topic_count,
            "pm_only": self.public_topic_count == 0 && self.pm_topic_count > 0,
            "target_tag": null,
        })
    }
}

/// `TopicQuery#filter_by_tags` resolution: visible tags named (case
/// insensitively) in `names`, each mapped to its synonym target or itself,
/// deduplicated.
pub async fn resolve_tag_ids(
    conn: &mut PgConnection,
    guardian: &Guardian,
    settings: &SiteSettings,
    names: &[String],
) -> Result<Vec<i32>, GuardianError> {
    let lowered: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
    let rows: Vec<(i32, Option<i32>)> = sqlx::query_as(&format!(
        "SELECT id, target_tag_id FROM tags WHERE {} AND lower(name) = ANY($1)",
        visible_tags_where(guardian, settings)?
    ))
    .bind(&lowered)
    .fetch_all(conn)
    .await?;
    let mut ids: Vec<i32> = rows
        .into_iter()
        .map(|(id, target)| target.unwrap_or(id))
        .collect();
    let mut seen = Vec::new();
    ids.retain(|id| {
        if seen.contains(id) {
            false
        } else {
            seen.push(*id);
            true
        }
    });
    Ok(ids)
}
