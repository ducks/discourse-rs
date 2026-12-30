//! Tools::ListGroups (over GroupDirectoryQuery), GetGroup,
//! ListGroupMembers and ListGroupPosts. Their arguments have been checked
//! against the schemas.

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};

use super::arguments::date_time;
use super::{EVIDENCE_COLUMNS, Evidence, OperationError, Outcome, Reader, evidence_json, iso8601};
use crate::AppError;
use crate::groups::{
    BASIC_GROUP_COLUMNS, BasicGroup, can_admin_group, can_edit_group, can_see_level,
    members_visible_groups_where, visible_groups_scope,
};
use crate::routes::groups::{member_filter, show_json};

/// `GroupSupport::SAFE_DETAIL_FIELDS`
const SAFE_DETAIL_FIELDS: [&str; 50] = [
    "id",
    "automatic",
    "name",
    "display_name",
    "user_count",
    "mentionable_level",
    "messageable_level",
    "visibility_level",
    "primary_group",
    "title",
    "grant_trust_level",
    "has_messages",
    "flair_url",
    "flair_bg_color",
    "flair_color",
    "bio_raw",
    "bio_cooked",
    "bio_excerpt",
    "public_admission",
    "public_exit",
    "allow_membership_requests",
    "full_name",
    "default_notification_level",
    "membership_request_template",
    "is_group_user",
    "is_group_owner",
    "is_group_owner_display",
    "members_visibility_level",
    "can_see_members",
    "can_admin_group",
    "can_edit_group",
    "publish_read_state",
    "automatic_membership_email_domains",
    "watching_category_ids",
    "tracking_category_ids",
    "watching_first_post_category_ids",
    "regular_category_ids",
    "muted_category_ids",
    "watching_tags",
    "watching_first_post_tags",
    "tracking_tags",
    "regular_tags",
    "muted_tags",
    "mentionable",
    "messageable",
    "flair_icon",
    "flair_type",
    "message_count",
    "allow_unknown_sender_topic_replies",
    "associated_group_ids",
];

fn text<'v>(arguments: &'v Map<String, Value>, name: &str) -> Option<&'v str> {
    let value = arguments.get(name).and_then(Value::as_str);
    value.filter(|v| !crate::ruby::is_blank(v))
}

/// A checked integer: 5.0 is one too.
fn number(arguments: &Map<String, Value>, name: &str) -> Option<i64> {
    let value = arguments.get(name)?;
    value.as_i64().or_else(|| value.as_f64().map(|f| f as i64))
}

fn ascending(arguments: &Map<String, Value>) -> &'static str {
    match arguments.get("ascending") {
        Some(Value::Bool(false)) => "DESC",
        _ => "ASC",
    }
}

/// `GroupSupport.find_visible!`, with the reader's membership.
async fn find_visible(
    reader: &mut Reader<'_>,
    id: Option<i64>,
    name: Option<&str>,
) -> Result<(BasicGroup, Option<bool>), OperationError> {
    if id.is_some() == name.is_some() {
        return Err(reader.refuse("group_not_found"));
    }
    let visible = visible_groups_scope(reader.guardian, "g", false, false);
    let group: Option<BasicGroup> = sqlx::query_as(&format!(
        "SELECT {BASIC_GROUP_COLUMNS} FROM groups g LEFT JOIN uploads u ON u.id = g.flair_upload_id \
         WHERE {visible} AND (g.id = $1 OR LOWER(g.name) = $2) LIMIT 1"
    ))
    .bind(id)
    .bind(name.map(|n| crate::ruby::strip(n).to_lowercase()))
    .fetch_optional(&mut *reader.conn)
    .await?;
    let Some(group) = group else {
        return Err(reader.refuse("group_not_found"));
    };
    let membership =
        crate::groups::membership(&mut *reader.conn, reader.guardian, group.id).await?;
    Ok((group, membership))
}

/// `find_visible!` and `ensure_can_see_group_members!`
async fn find_with_members(
    reader: &mut Reader<'_>,
    arguments: &Map<String, Value>,
) -> Result<(BasicGroup, Option<bool>), OperationError> {
    let (group, membership) = find_visible(reader, None, text(arguments, "name")).await?;
    if !can_see_level(reader.guardian, group.members_visibility_level, membership) {
        return Err(OperationError::InvalidAccess);
    }
    Ok((group, membership))
}

pub async fn read(reader: &mut Reader<'_>, arguments: &Map<String, Value>) -> Outcome {
    let (id, name) = (number(arguments, "id"), text(arguments, "name"));
    let (group, membership) = find_visible(reader, id, name).await?;
    let shown = show_json(
        reader.i18n,
        &mut *reader.conn,
        reader.settings,
        reader.guardian,
        &group,
        membership,
    )
    .await?;
    let mut out = Map::new();
    for field in SAFE_DETAIL_FIELDS {
        if let Some(value) = shown.get(field) {
            out.insert(field.into(), value.clone());
        }
    }
    Ok(json!({ "group": out }))
}

pub async fn list(reader: &mut Reader<'_>, arguments: &Map<String, Value>) -> Outcome {
    let (guardian, settings) = (reader.guardian, reader.settings);
    if !settings.get("enable_group_directory")?.truthy() && !guardian.is_staff() {
        return Err(OperationError::InvalidAccess);
    }
    let member_of =
        |user: i32| format!("g.id IN (SELECT group_id FROM group_users WHERE user_id = {user})");
    let members_visible = members_visible_groups_where(guardian, "g");
    let mut wheres = vec![visible_groups_scope(guardian, "g", false, false)];
    if let Some(username) = text(arguments, "username") {
        let user: Option<i32> =
            sqlx::query_scalar("SELECT id FROM users WHERE username_lower = $1")
                .bind(crate::accounts::normalize_username(username)?)
                .fetch_optional(&mut *reader.conn)
                .await?;
        let Some(user) = user else {
            return Err(reader.refuse("group_not_found"));
        };
        wheres.push(members_visible.clone());
        wheres.push(member_of(user));
    }
    if let Some(filter) = text(arguments, "filter") {
        let like = crate::user_search::quote(&format!("%{filter}%"));
        wheres.push(format!("(g.name ILIKE {like} OR g.full_name ILIKE {like})"));
    }
    if !guardian.is_staff() {
        let moderators = crate::guardian::auto_groups::MODERATORS;
        wheres.push(format!("(NOT g.automatic OR g.id = {moderators})"));
    }
    match (text(arguments, "type"), guardian.user_id()) {
        (None, _) => {}
        (Some("my"), Some(user)) => wheres.push(member_of(user)),
        (Some("owner"), Some(user)) => wheres.push(format!(
            "g.id IN (SELECT group_id FROM group_users WHERE user_id = {user} AND owner)"
        )),
        (Some("public"), _) => wheres.push("g.public_admission AND NOT g.automatic".into()),
        (Some("close"), _) => wheres.push("NOT g.public_admission AND NOT g.automatic".into()),
        (Some("automatic"), _) => wheres.push("g.automatic".into()),
        (Some("non_automatic"), _) => wheres.push("NOT g.automatic".into()),
        (Some(_), _) => return Err(reader.refuse("group_not_found")),
    }
    let wheres = wheres.join(" AND ");

    let direction = ascending(arguments);
    let order = match text(arguments, "order") {
        // Only where every group's members, and so its size, may be seen.
        Some("user_count") => {
            let hidden: bool = sqlx::query_scalar(&format!(
                "SELECT EXISTS (SELECT 1 FROM groups g WHERE {wheres} AND NOT ({members_visible}))"
            ))
            .fetch_one(&mut *reader.conn)
            .await?;
            match hidden {
                true => "g.name ASC".to_string(),
                false => format!("g.user_count {direction}, g.name ASC"),
            }
        }
        Some(_) => format!("g.name {direction}"),
        None => "g.name ASC".into(),
    };
    let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM groups g WHERE {wheres}"))
        .fetch_one(&mut *reader.conn)
        .await?;
    let page = number(arguments, "page").unwrap_or(0);
    let limit = number(arguments, "limit").unwrap_or(36);
    let groups: Vec<BasicGroup> = sqlx::query_as(&format!(
        "SELECT {BASIC_GROUP_COLUMNS} FROM groups g LEFT JOIN uploads u ON u.id = g.flair_upload_id \
         WHERE {wheres} ORDER BY {order} LIMIT $1 OFFSET $2"
    ))
    .bind(limit)
    .bind(page.saturating_mul(limit))
    .fetch_all(&mut *reader.conn)
    .await?;
    let ids: Vec<i32> = groups.iter().map(|g| g.id).collect();
    let mine: Vec<(i32, bool)> = sqlx::query_as(
        "SELECT group_id, owner FROM group_users WHERE user_id = $1 AND group_id = ANY($2)",
    )
    .bind(guardian.user_id())
    .bind(&ids)
    .fetch_all(&mut *reader.conn)
    .await?;
    let groups = groups
        .iter()
        .map(|group| {
            let membership = mine.iter().find(|m| m.0 == group.id).map(|m| m.1);
            group_json(reader, group, membership)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({
        "groups": groups,
        "meta": {
            "page": page,
            "limit": limit,
            "total": total,
            "has_more": page.saturating_add(1).saturating_mul(limit) < total,
        },
    }))
}

/// `GroupSupport.group_json`
fn group_json(
    reader: &Reader<'_>,
    group: &BasicGroup,
    membership: Option<bool>,
) -> Result<Value, AppError> {
    let (guardian, settings) = (reader.guardian, reader.settings);
    let sees_members = can_see_level(guardian, group.members_visibility_level, membership);
    let plugins = crate::excerpt::Plugins::from_settings(settings)?;
    let bio = group.bio_cooked.as_deref();
    let bio = bio
        .filter(|b| !crate::ruby::is_blank(b))
        .map(|bio| crate::excerpt::excerpt(bio, 200, &crate::excerpt::Options::default(), plugins));
    Ok(json!({
        "id": group.id,
        "name": group.name,
        "full_name": group.full_name,
        "title": group.title,
        "automatic": group.automatic,
        "user_count": sees_members.then_some(group.user_count),
        "visibility_level": group.visibility_level,
        "members_visibility_level": group.members_visibility_level,
        "mentionable_level": group.mentionable_level,
        "messageable_level": group.messageable_level,
        "public_admission": group.public_admission,
        "public_exit": group.public_exit,
        "allow_membership_requests": group.allow_membership_requests,
        "bio_excerpt": bio,
        "is_group_user": membership.is_some(),
        "is_group_owner": membership == Some(true),
        "can_see_members": sees_members,
        "can_edit_group": can_edit_group(guardian, settings, group, membership)?,
        "can_admin_group": can_admin_group(guardian, settings, group, membership)?,
    }))
}

#[derive(sqlx::FromRow)]
struct Member {
    id: i32,
    username: String,
    name: Option<String>,
    owner: bool,
    added_at: NaiveDateTime,
    profile_seen: bool,
    last_posted_at: Option<NaiveDateTime>,
    last_seen_at: Option<NaiveDateTime>,
}

pub async fn members(reader: &mut Reader<'_>, arguments: &Map<String, Value>) -> Outcome {
    let (group, membership) = find_with_members(reader, arguments).await?;
    let (guardian, settings) = (reader.guardian, reader.settings);
    // listed_users: no bots, and only staff and owners see who is inactive.
    let mut wheres = format!("gu.group_id = {} AND users.id > 0", group.id);
    if !guardian.is_staff() && !can_edit_group(guardian, settings, &group, membership)? {
        wheres.push_str(" AND users.active");
    }
    if let Some(filter) = text(arguments, "filter") {
        let filter = member_filter(&mut *reader.conn, guardian, filter).await?;
        wheres.push_str(&format!(" AND ({filter})"));
    }
    let direction = ascending(arguments);
    let profile_seen = guardian.can_see_profile_sql(settings)?;
    let order = match text(arguments, "order") {
        // The order does not tell what the profile hides.
        Some(column @ ("last_posted_at" | "last_seen_at")) => {
            format!("CASE WHEN {profile_seen} THEN users.{column} END {direction} NULLS LAST")
        }
        Some("added_at") => format!("gu.created_at {direction}"),
        _ => format!("users.username_lower {direction}"),
    };
    let from = format!("FROM users JOIN group_users gu ON gu.user_id = users.id WHERE {wheres}");
    let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) {from}"))
        .fetch_one(&mut *reader.conn)
        .await?;
    let offset = number(arguments, "offset").unwrap_or(0);
    let limit = number(arguments, "limit").unwrap_or(50);
    let rows: Vec<Member> = sqlx::query_as(&format!(
        "SELECT users.id, users.username, users.name, gu.owner, gu.created_at AS added_at, \
                {profile_seen} AS profile_seen, users.last_posted_at, users.last_seen_at \
         {from} ORDER BY {order}, users.username_lower {direction} LIMIT $1 OFFSET $2"
    ))
    .bind(limit)
    .bind(offset)
    .fetch_all(&mut *reader.conn)
    .await?;
    let names = settings.get("enable_names")?.truthy();
    let members: Vec<Value> = rows
        .iter()
        .map(|member| {
            let mut out = json!({
                "id": member.id,
                "username": member.username,
                "name": member.name.as_ref().filter(|_| names),
                "owner": member.owner,
                "added_at": iso8601(member.added_at),
            });
            if member.profile_seen {
                out["last_posted_at"] = json!(member.last_posted_at.map(iso8601));
                out["last_seen_at"] = json!(member.last_seen_at.map(iso8601));
            }
            out
        })
        .collect();
    Ok(json!({
        "members": members,
        "meta": {
            "offset": offset,
            "limit": limit,
            "total": total,
            "has_more": offset.saturating_add(limit) < total,
        },
    }))
}

pub async fn posts(reader: &mut Reader<'_>, arguments: &Map<String, Value>) -> Outcome {
    let before_post_id = number(arguments, "before_post_id");
    let before = text(arguments, "before");
    if before_post_id.is_some() && before.is_some() {
        return Err(reader.refuse("group_post_single_cursor"));
    }
    let (group, _) = find_with_members(reader, arguments).await?;
    let (guardian, settings) = (reader.guardian, reader.settings);
    let limit = number(arguments, "limit").unwrap_or(20);

    // Group#posts_for
    let mut wheres = vec![
        "posts.deleted_at IS NULL AND topics.deleted_at IS NULL AND topics.visible \
         AND topics.archetype <> 'private_message' AND posts.post_type IN (1, 2)"
            .to_string(),
        format!(
            "posts.user_id IN (SELECT user_id FROM group_users WHERE group_id = {})",
            group.id
        ),
        format!(
            "topics.category_id IN ({})",
            guardian.allowed_category_ids_sql(settings)?
        ),
    ];
    if let Some(category) = number(arguments, "category_id") {
        wheres.push(format!("topics.category_id = {category}"));
    }
    if !guardian.can_see_shared_draft(settings)? {
        wheres.push("topics.id NOT IN (SELECT topic_id FROM shared_drafts)".into());
    }
    if let Some(hidden) = guardian.hidden_posts_clause(settings)? {
        wheres.push(hidden);
    }
    let from = format!(
        "FROM posts JOIN topics ON topics.id = posts.topic_id JOIN users ON users.id = posts.user_id \
         WHERE {}",
        wheres.join(" AND ")
    );
    // The cursor is a post that would itself be listed.
    let cursor = match before_post_id {
        Some(id) => format!(
            "AND (posts.created_at, posts.id) < \
             (SELECT posts.created_at, posts.id {from} AND posts.id = {id})"
        ),
        None => String::new(),
    };
    let mut posts: Vec<Evidence> = sqlx::query_as(&format!(
        "SELECT {EVIDENCE_COLUMNS} {from} {cursor} \
         AND ($1::timestamp IS NULL OR posts.created_at < $1) \
         ORDER BY posts.created_at DESC, posts.id DESC LIMIT $2"
    ))
    .bind(before.and_then(date_time))
    .bind(limit + 1)
    .fetch_all(&mut *reader.conn)
    .await?;
    let has_more = posts.len() as i64 > limit;
    posts.truncate(limit as usize);
    let next = posts.last().map(|p| p.id).filter(|_| has_more);
    Ok(json!({
        "posts": evidence_json(&posts, settings)?,
        "meta": { "limit": limit, "has_more": has_more, "next_before_post_id": next },
    }))
}
