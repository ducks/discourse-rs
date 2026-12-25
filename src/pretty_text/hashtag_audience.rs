//! Cook-time hashtag audience (Discourse 3a907f44d24): HashtagAudience
//! (app/services/hashtag_audience.rb), the data sources'
//! `visible_ids_for_group_sets` and `PrettyText.filter_hashtags_for_audience`.
//!
//! A hashtag resolves for the editor when the markdown is rendered; cooking
//! then keeps it a link only when the destination's least privileged reader
//! may see what it names. A public topic or channel reads as anonymous (or
//! trust level 0 on a login-required site); a restricted category, a
//! message or a direct message channel as the set of groups each allowed
//! reader is in, every set having to see it. Anything else becomes the
//! plain `<span class="hashtag-raw">#ref</span>` an unknown hashtag cooks to.

use std::collections::HashMap;

use sqlx::PgConnection;

use super::CookError;
use super::cleanup::{attr, has_class, new_element, new_text, replace};
use crate::guardian::{Guardian, auto_groups};
use crate::site_settings::SiteSettings;
use markup5ever_rcdom::Handle;

// The ids here are i64 where the tables' are integers. sqlx keeps prepared
// statements by their text, so a query worded as one that binds an i32
// elsewhere would reuse its parameter types and fail: hence $1::bigint.

/// `HashtagAudience::MAX_GROUP_SETS`
const MAX_GROUP_SETS: usize = 30;

/// `Category::POST_CREATION_PERMISSIONS` as permission types (full,
/// create_post).
const POST_CREATION_PERMISSIONS: [i32; 2] = [1, 2];

/// Where the cooked HTML is read, as `HashtagAudience.for_cook_options`
/// finds it in the options.
#[derive(Debug, Clone, PartialEq)]
pub enum HashtagDestination {
    /// No destination in the options (a direct `PrettyText.cook`): no
    /// filtering.
    Skip,
    /// A destination that has none of its own (`topic_id: nil`, a post
    /// without a topic): the public audience.
    Public,
    /// `topic_id:`
    Topic(i64),
    /// `post_id:`: the post's topic.
    Post(i64),
    /// `hashtag_destination:` a chat channel.
    ChatChannel(i64),
}

/// `HashtagAudience`
#[derive(Debug, Clone, PartialEq)]
pub enum Audience {
    Anonymous,
    /// Every reader may see everything (`unrestricted?`): no group sets.
    Unrestricted,
    /// The group ids of each kind of reader; a resource must be visible to
    /// every set.
    Groups(Vec<Vec<i64>>),
}

/// `HashtagAudience.public_audience`
pub fn public_audience(s: &SiteSettings) -> Result<Audience, CookError> {
    Ok(if s.get("login_required")?.truthy() {
        from_group_sets(s, vec![expand_group(s, auto_groups::TRUST_LEVEL_0)?])?
    } else {
        Audience::Anonymous
    })
}

/// `Group.desired_trust_level_groups(trust_level)`
fn trust_level_groups(trust_level: i64) -> Vec<i64> {
    (auto_groups::TRUST_LEVEL_0..=auto_groups::TRUST_LEVEL_0 + 4)
        .filter(|id| *id == auto_groups::TRUST_LEVEL_0 || trust_level + 10 >= *id)
        .collect()
}

/// `HashtagAudience.expand_group`: the groups a member of the group is in
/// for sure; None for a group whose members see everything (admins, unless
/// secured categories are hidden from them) or nobody's (anonymous users).
pub fn expand_group(s: &SiteSettings, group_id: i64) -> Result<Option<Vec<i64>>, CookError> {
    use auto_groups::*;
    Ok(match group_id {
        ADMINS => s
            .get("suppress_secured_categories_from_admin")?
            .truthy()
            .then(|| vec![ADMINS, STAFF, TRUST_LEVEL_0]),
        STAFF | MODERATORS => Some(vec![MODERATORS, STAFF, TRUST_LEVEL_0]),
        10..=14 => Some(trust_level_groups(group_id - TRUST_LEVEL_0)),
        EVERYONE | LOGGED_IN_USERS => Some(vec![TRUST_LEVEL_0]),
        ANONYMOUS_USERS => None,
        _ => Some(vec![group_id, TRUST_LEVEL_0]),
    })
}

/// `HashtagAudience.from_group_sets`: each set sorted without duplicates,
/// the sets without duplicates; past MAX_GROUP_SETS, trust level 0.
pub fn from_group_sets(
    s: &SiteSettings,
    sets: Vec<Option<Vec<i64>>>,
) -> Result<Audience, CookError> {
    let mut normalized: Vec<Vec<i64>> = Vec::new();
    for mut set in sets.into_iter().flatten() {
        set.sort_unstable();
        set.dedup();
        if !normalized.contains(&set) {
            normalized.push(set);
        }
    }
    if normalized.len() > MAX_GROUP_SETS {
        let tl0 = expand_group(s, auto_groups::TRUST_LEVEL_0)?.unwrap_or_default();
        return Ok(Audience::Groups(vec![tl0]));
    }
    Ok(if normalized.is_empty() {
        Audience::Unrestricted
    } else {
        Audience::Groups(normalized)
    })
}

/// `HashtagAudience.group_set_matches?`: whether a reader in the groups is
/// among the allowed groups (everyone or logged in users let anyone in).
fn group_set_matches(
    s: &SiteSettings,
    group_ids: &[i64],
    allowed: &[i64],
) -> Result<bool, CookError> {
    if allowed.is_empty() {
        return Ok(false);
    }
    let everyone_shortcut = allowed.contains(&auto_groups::EVERYONE)
        && !s
            .get("granular_anonymous_and_logged_in_groups_permissions")?
            .truthy();
    if everyone_shortcut || allowed.contains(&auto_groups::LOGGED_IN_USERS) {
        return Ok(true);
    }
    Ok(group_ids.iter().any(|g| allowed.contains(g)))
}

/// `HashtagAudience.for_category`
pub async fn for_category(
    conn: &mut PgConnection,
    s: &SiteSettings,
    category_id: Option<i32>,
) -> Result<Audience, CookError> {
    let restricted: Option<bool> = match category_id {
        Some(id) => {
            sqlx::query_scalar("SELECT read_restricted FROM categories WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?
        }
        None => None,
    };
    let (Some(id), Some(true)) = (category_id, restricted) else {
        return public_audience(s);
    };
    let group_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT group_id::bigint FROM category_groups WHERE category_id = $1 ORDER BY 1",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    if group_ids.is_empty() {
        return Ok(Audience::Unrestricted);
    }
    if !s.get("login_required")?.truthy()
        && (group_ids.contains(&auto_groups::EVERYONE)
            || group_ids.contains(&auto_groups::ANONYMOUS_USERS))
    {
        return Ok(Audience::Anonymous);
    }
    let sets = group_ids
        .iter()
        .map(|g| expand_group(s, *g))
        .collect::<Result<Vec<_>, _>>()?;
    from_group_sets(s, sets)
}

/// `HashtagAudience.group_sets_for_users`: each user's groups (their
/// memberships, trust level groups and staff groups); none for an admin
/// who sees everything, trust level 0 for a user who is gone.
async fn group_sets_for_users(
    conn: &mut PgConnection,
    s: &SiteSettings,
    user_ids: &[i64],
) -> Result<Vec<Option<Vec<i64>>>, CookError> {
    let mut ids: Vec<i64> = Vec::new();
    for id in user_ids {
        if !ids.contains(id) {
            ids.push(*id);
        }
    }
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let tl0 = expand_group(s, auto_groups::TRUST_LEVEL_0)?;
    if ids.len() > MAX_GROUP_SETS {
        return Ok(vec![tl0]);
    }
    let suppress_admin = s.get("suppress_secured_categories_from_admin")?.truthy();
    let rows: Vec<(i64, bool, bool, i64)> = sqlx::query_as(
        "SELECT id::bigint, admin, moderator, trust_level::bigint FROM users WHERE id = ANY($1::bigint[])",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    let memberships: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT user_id::bigint, group_id::bigint FROM group_users WHERE user_id = ANY($1::bigint[]) ORDER BY id",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::new();
    for uid in ids {
        let Some(&(_, admin, moderator, trust_level)) = rows.iter().find(|r| r.0 == uid) else {
            out.push(tl0.clone());
            continue;
        };
        if admin && !suppress_admin {
            out.push(None);
            continue;
        }
        let mut groups: Vec<i64> = memberships
            .iter()
            .filter(|(u, _)| *u == uid)
            .map(|(_, g)| *g)
            .collect();
        let mut add = |g: i64| {
            if !groups.contains(&g) {
                groups.push(g);
            }
        };
        for g in trust_level_groups(trust_level) {
            add(g);
        }
        if moderator {
            add(auto_groups::MODERATORS);
            add(auto_groups::STAFF);
        }
        if admin {
            add(auto_groups::ADMINS);
            add(auto_groups::STAFF);
        }
        out.push(Some(groups));
    }
    Ok(out)
}

/// `HashtagAudience.for_users`
pub async fn for_users(
    conn: &mut PgConnection,
    s: &SiteSettings,
    user_ids: &[i64],
) -> Result<Audience, CookError> {
    if user_ids.is_empty() {
        return public_audience(s);
    }
    let sets = group_sets_for_users(conn, s, user_ids).await?;
    from_group_sets(s, sets)
}

/// `HashtagAudience.for_topic` (`Topic.with_deleted`): a regular topic's
/// category, or a message's allowed users and groups (moderators too when
/// it has flags or is an official warning).
pub async fn for_topic(
    conn: &mut PgConnection,
    s: &SiteSettings,
    topic_id: Option<i64>,
) -> Result<Audience, CookError> {
    let topic: Option<(String, Option<i32>, Option<String>)> = match topic_id {
        Some(id) => {
            sqlx::query_as(
                "SELECT archetype, category_id, subtype FROM topics WHERE id = $1::bigint",
            )
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
        }
        None => None,
    };
    let (Some(id), Some((archetype, category_id, subtype))) = (topic_id, topic) else {
        return public_audience(s);
    };
    if archetype != "private_message" {
        return for_category(conn, s, category_id).await;
    }
    let user_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT user_id::bigint FROM topic_allowed_users WHERE topic_id = $1::bigint ORDER BY id",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let mut group_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT group_id::bigint FROM topic_allowed_groups WHERE topic_id = $1::bigint ORDER BY id",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    // has_flags?: ReviewableFlaggedPost.pending_and_default_visible.
    let min_score = crate::review::reviewables::min_score(&mut *conn, s).await?;
    let flagged: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM reviewables WHERE topic_id = $1::bigint \
           AND type = 'ReviewableFlaggedPost' AND status = 0 AND score >= $2)",
    )
    .bind(id)
    .bind(min_score)
    .fetch_one(&mut *conn)
    .await?;
    if flagged || subtype.as_deref() == Some("moderator_warning") {
        group_ids.push(auto_groups::MODERATORS);
    }
    if user_ids.is_empty() && group_ids.is_empty() {
        return public_audience(s);
    }
    let mut sets = group_sets_for_users(conn, s, &user_ids).await?;
    for g in group_ids {
        sets.push(expand_group(s, g)?);
    }
    from_group_sets(s, sets)
}

/// `Chat::CategoryChannel#hashtag_audience` and
/// `Chat::DirectMessageChannel#hashtag_audience`: who may read the
/// channel (a category channel's posting groups that may also chat, a
/// direct message's members).
pub async fn for_chat_channel(
    conn: &mut PgConnection,
    s: &SiteSettings,
    channel_id: i64,
) -> Result<Audience, CookError> {
    let channel: Option<(String, i64)> = sqlx::query_as(
        "SELECT chatable_type, chatable_id::bigint FROM chat_channels WHERE id = $1::bigint",
    )
    .bind(channel_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((kind, chatable_id)) = channel else {
        return public_audience(s);
    };
    if kind == "DirectMessage" {
        let user_ids: Vec<i64> = sqlx::query_scalar(
            "SELECT user_id::bigint FROM direct_message_users WHERE direct_message_channel_id = $1::bigint \
             ORDER BY id",
        )
        .bind(chatable_id)
        .fetch_all(&mut *conn)
        .await?;
        return for_users(conn, s, &user_ids).await;
    }
    let restricted: Option<bool> =
        sqlx::query_scalar("SELECT read_restricted FROM categories WHERE id = $1::bigint")
            .bind(chatable_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(restricted) = restricted else {
        return public_audience(s);
    };
    if !restricted
        && crate::plugins::chat::anonymous_public_channel_access_allowed(s)?
        && !s.get("login_required")?.truthy()
    {
        return Ok(Audience::Anonymous);
    }
    let rows: Vec<(i64, i32)> = sqlx::query_as(
        "SELECT group_id::bigint, permission_type FROM category_groups WHERE category_id = $1::bigint \
         ORDER BY id",
    )
    .bind(chatable_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut category_group_ids: Vec<i64> = Vec::new();
    if !rows.is_empty() {
        for (g, permission) in rows {
            if POST_CREATION_PERMISSIONS.contains(&permission) && !category_group_ids.contains(&g) {
                category_group_ids.push(g);
            }
        }
    } else if !restricted {
        category_group_ids.push(auto_groups::EVERYONE);
    }
    if category_group_ids.is_empty() {
        category_group_ids.push(auto_groups::ADMINS);
    }
    let chat_group_ids: Vec<i64> = s
        .group_ids("chat_allowed_groups")?
        .into_iter()
        .filter(|g| *g != auto_groups::ANONYMOUS_USERS)
        .collect();
    if chat_group_ids.is_empty() {
        return public_audience(s);
    }
    let suppress_admin = s.get("suppress_secured_categories_from_admin")?.truthy();
    let mut sets = Vec::new();
    for category_group in &category_group_ids {
        for chat_group in &chat_group_ids {
            if !suppress_admin
                && (*category_group == auto_groups::ADMINS || *chat_group == auto_groups::ADMINS)
            {
                continue;
            }
            let (Some(mut category), Some(chat)) = (
                expand_group(s, *category_group)?,
                expand_group(s, *chat_group)?,
            ) else {
                continue;
            };
            for g in chat {
                if !category.contains(&g) {
                    category.push(g);
                }
            }
            sets.push(Some(category));
        }
    }
    from_group_sets(s, sets)
}

/// `HashtagAudience.for_cook_options`: None when the options name no
/// destination.
pub async fn for_destination(
    conn: &mut PgConnection,
    s: &SiteSettings,
    destination: &HashtagDestination,
) -> Result<Option<Audience>, CookError> {
    Ok(Some(match destination {
        HashtagDestination::Skip => return Ok(None),
        HashtagDestination::Public => public_audience(s)?,
        HashtagDestination::Topic(id) => for_topic(conn, s, Some(*id)).await?,
        HashtagDestination::Post(id) => {
            let topic: Option<Option<i32>> =
                sqlx::query_scalar("SELECT topic_id FROM posts WHERE id = $1::bigint")
                    .bind(id)
                    .fetch_optional(&mut *conn)
                    .await?;
            for_topic(conn, s, topic.flatten().map(i64::from)).await?
        }
        HashtagDestination::ChatChannel(id) => for_chat_channel(conn, s, *id).await?,
    }))
}

/// A list of ids for SQL.
fn id_list(ids: &[i64]) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

/// `Category.readable_by_groups(group_ids)` as a WHERE fragment over
/// `categories`.
fn readable_by_groups(group_ids: &[i64]) -> String {
    let mut all = group_ids.to_vec();
    all.extend([auto_groups::EVERYONE, auto_groups::LOGGED_IN_USERS]);
    format!(
        "(NOT categories.read_restricted OR categories.id IN \
           (SELECT category_id FROM category_groups WHERE group_id IN ({})))",
        id_list(&all)
    )
}

/// `Category.post_create_allowed_for_groups(group_ids)` over `categories`.
fn post_create_allowed_for_groups(group_ids: &[i64]) -> String {
    let mut all = group_ids.to_vec();
    all.extend([auto_groups::EVERYONE, auto_groups::LOGGED_IN_USERS]);
    format!(
        "((NOT categories.read_restricted \
            AND categories.id NOT IN (SELECT category_id FROM category_groups)) \
          OR categories.id IN (SELECT category_id FROM category_groups \
            WHERE permission_type IN (1, 2) AND group_id IN ({})))",
        id_list(&all)
    )
}

/// `DiscourseTagging.visible_tags_for_groups(group_ids:, category_ids:)`
/// for a reader in the groups (everyone added): `column` names a tag that
/// a permitted group may use and that isn't restricted to categories the
/// reader can't read, nor a synonym of such a tag.
fn visible_tag_for_groups(column: &str, group_ids: &[i64]) -> String {
    let mut groups = group_ids.to_vec();
    if !groups.contains(&auto_groups::EVERYONE) {
        groups.push(auto_groups::EVERYONE);
    }
    let cats = format!(
        "SELECT categories.id FROM categories WHERE {}",
        readable_by_groups(group_ids)
    );
    let allowed = format!(
        "SELECT t.id FROM tags t WHERE \
           (t.id NOT IN (SELECT tgm.tag_id FROM tag_group_memberships tgm \
                         JOIN tag_group_permissions tgp ON tgp.tag_group_id = tgm.tag_group_id) \
            OR t.id IN (SELECT tgm.tag_id FROM tag_group_permissions tgp \
                        JOIN tag_group_memberships tgm ON tgm.tag_group_id = tgp.tag_group_id \
                        WHERE tgp.group_id IN ({groups}))) \
           AND (t.id NOT IN (SELECT tag_id FROM category_tags \
                             UNION SELECT tgm.tag_id FROM tag_group_memberships tgm \
                             JOIN category_tag_groups ctg ON ctg.tag_group_id = tgm.tag_group_id) \
                OR t.id IN (SELECT tag_id FROM category_tags WHERE category_id IN ({cats}) \
                            UNION SELECT tgm.tag_id FROM tag_group_memberships tgm \
                            JOIN category_tag_groups ctg ON ctg.tag_group_id = tgm.tag_group_id \
                            AND ctg.category_id IN ({cats})))",
        groups = id_list(&groups),
    );
    format!(
        "({column} IN ({allowed}) AND {column} IN (SELECT id FROM tags WHERE \
           target_tag_id IS NULL OR target_tag_id IN ({allowed})))"
    )
}

/// `HashtagAutocompleteService.visible_ids_for_audience`: of each type's
/// ids, those every reader of the audience may see.
pub async fn visible_ids(
    conn: &mut PgConnection,
    s: &SiteSettings,
    base_path: &str,
    ids_by_type: &[(String, Vec<i64>)],
    audience: &Audience,
) -> Result<HashMap<String, Vec<i64>>, CookError> {
    let mut out: HashMap<String, Vec<i64>> = HashMap::new();
    if ids_by_type.is_empty() {
        return Ok(out);
    }
    let sets = match audience {
        Audience::Unrestricted => {
            return Ok(ids_by_type.iter().cloned().collect());
        }
        Audience::Anonymous => {
            // find_by_ids for an anonymous guardian.
            let guardian = Guardian::anonymous();
            let found = crate::hashtags::Search {
                conn: &mut *conn,
                settings: s,
                guardian: &guardian,
                base_path,
            }
            .find_by_ids(ids_by_type)
            .await
            .map_err(CookError::App)?;
            for (kind, items) in found {
                let ids = items
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item["id"].as_i64())
                    .collect();
                out.insert(kind, ids);
            }
            return Ok(out);
        }
        Audience::Groups(sets) => sets,
    };
    let chat_enabled = crate::plugins::chat::enabled(s)?;
    for (kind, ids) in ids_by_type {
        if ids.is_empty() {
            continue;
        }
        // data_source_types: the enabled ones.
        let sql = match kind.as_str() {
            "category" => {
                let mut sql = format!(
                    "SELECT categories.id::bigint FROM categories WHERE categories.id IN ({})",
                    id_list(ids)
                );
                for set in sets {
                    sql.push_str(&format!(" AND {}", readable_by_groups(set)));
                }
                sql
            }
            "tag" if s.get("tagging_enabled")?.truthy() => {
                let mut sql = format!(
                    "SELECT tags.id::bigint FROM tags WHERE tags.id IN ({})",
                    id_list(ids)
                );
                for set in sets {
                    sql.push_str(&format!(" AND {}", visible_tag_for_groups("tags.id", set)));
                }
                sql
            }
            "channel" if chat_enabled && s.get("enable_public_channels")?.truthy() => {
                let allowed = s.group_ids("chat_allowed_groups")?;
                let mut all = true;
                for set in sets {
                    all &= group_set_matches(s, set, &allowed)?;
                }
                if !all {
                    continue;
                }
                let mut sql = format!(
                    "SELECT chat_channels.id::bigint FROM chat_channels \
                     WHERE chat_channels.id IN ({}) AND chat_channels.chatable_type = 'Category' \
                       AND chat_channels.chatable_id IN (SELECT categories.id FROM categories WHERE TRUE",
                    id_list(ids)
                );
                for set in sets {
                    sql.push_str(&format!(" AND {}", post_create_allowed_for_groups(set)));
                }
                sql.push(')');
                sql
            }
            _ => continue,
        };
        let found: Vec<i64> = sqlx::query_scalar(&sql).fetch_all(&mut *conn).await?;
        if !found.is_empty() {
            out.insert(kind.clone(), found);
        }
    }
    Ok(out)
}

/// The `a.hashtag-cooked[data-type][data-id]` anchors among the elements.
fn hashtag_anchors(elements: &[Handle]) -> Vec<Handle> {
    elements
        .iter()
        .filter(|e| super::cleanup::element_name(e) == Some("a"))
        .filter(|e| has_class(e, "hashtag-cooked"))
        .filter(|e| attr(e, "data-type").is_some() && attr(e, "data-id").is_some())
        .cloned()
        .collect()
}

/// The ids of each type the anchors name (`data-id.to_i`, positive).
fn ids_by_type(elements: &[Handle]) -> Vec<(String, Vec<i64>)> {
    let mut out: Vec<(String, Vec<i64>)> = Vec::new();
    for anchor in hashtag_anchors(elements) {
        let kind = attr(&anchor, "data-type").unwrap_or_default();
        let id = crate::ruby::to_i(&attr(&anchor, "data-id").unwrap_or_default());
        if kind.is_empty() || id <= 0 {
            continue;
        }
        match out.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, ids)) => {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            None => out.push((kind, vec![id])),
        }
    }
    out
}

/// Each anchor whose resource the audience can't see becomes
/// `<span class="hashtag-raw">#ref</span>` (its data-ref, else its
/// data-slug). Whether any did.
pub(super) fn replace_invisible(elements: &[Handle], visible: &HashMap<String, Vec<i64>>) -> bool {
    let mut replaced = false;
    for anchor in hashtag_anchors(elements) {
        let kind = attr(&anchor, "data-type").unwrap_or_default();
        let id = crate::ruby::to_i(&attr(&anchor, "data-id").unwrap_or_default());
        if visible.get(&kind).is_some_and(|ids| ids.contains(&id)) {
            continue;
        }
        let reference = attr(&anchor, "data-ref")
            .filter(|r| !crate::ruby::is_blank(r))
            .or_else(|| attr(&anchor, "data-slug"))
            .unwrap_or_default();
        let span = new_element("span", &[("class", "hashtag-raw")]);
        super::cleanup::append(&span, new_text(&format!("#{reference}")));
        replace(&anchor, span);
        replaced = true;
    }
    replaced
}

/// The hashtags the elements hold, before anything awaits (the document
/// isn't Send): None without any, else the ids of each type.
pub(super) fn wanted(elements: &[Handle]) -> Option<Vec<(String, Vec<i64>)>> {
    if hashtag_anchors(elements).is_empty() {
        return None;
    }
    Some(ids_by_type(elements))
}

/// The audience's visible ids for the hashtags `wanted` found, None when
/// nothing is filtered (no destination, or an unrestricted audience).
pub(super) async fn visible_for(
    conn: &mut PgConnection,
    s: &SiteSettings,
    base_path: &str,
    ids: &[(String, Vec<i64>)],
    destination: &HashtagDestination,
) -> Result<Option<HashMap<String, Vec<i64>>>, CookError> {
    let Some(audience) = for_destination(conn, s, destination).await? else {
        return Ok(None);
    };
    if audience == Audience::Unrestricted {
        return Ok(None);
    }
    Ok(Some(visible_ids(conn, s, base_path, ids, &audience).await?))
}

/// `filter_hashtags_for_audience` over HTML already cooked: the HTML as
/// it was when every hashtag stays, else serialized again.
pub async fn filter_html(
    conn: &mut PgConnection,
    s: &SiteSettings,
    base_path: &str,
    html: &str,
    destination: &HashtagDestination,
) -> Result<String, CookError> {
    if !html.contains("hashtag-cooked") {
        return Ok(html.to_string());
    }
    let ids = {
        let dom = super::cleanup::parse(html);
        wanted(&super::cleanup::all_elements(&dom))
    };
    let Some(ids) = ids else {
        return Ok(html.to_string());
    };
    let Some(visible) = visible_for(conn, s, base_path, &ids, destination).await? else {
        return Ok(html.to_string());
    };
    let dom = super::cleanup::parse(html);
    if !replace_invisible(&super::cleanup::all_elements(&dom), &visible) {
        return Ok(html.to_string());
    }
    Ok(super::cleanup::to_html(&dom))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_level_groups_run_from_zero_up() {
        assert_eq!(trust_level_groups(0), vec![10]);
        assert_eq!(trust_level_groups(2), vec![10, 11, 12]);
        assert_eq!(trust_level_groups(4), vec![10, 11, 12, 13, 14]);
    }
}
