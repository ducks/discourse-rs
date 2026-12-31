//! Tools::GetUser, GetUserSummary, ListUserPosts, ListUserActions and
//! ListDirectoryItems (lib/discourse_mcp/tools/users.rb). Their arguments
//! have been checked against the schemas.

use serde_json::{Map, Value, json};

use super::{Outcome, Reader, iso8601};
use crate::AppError;
use crate::directory::{self, AUTOMATIC_COLUMNS, PAGE_SIZE};
use crate::url::Urls;
use crate::users::{
    ActionQuery, ActionRow, NEW_TOPIC, PRIVATE_TYPES, PUBLIC_TYPES, REPLY, User, Users,
};

/// `ListUserActions::ACTION_TYPES`
const ACTION_TYPES: [(&str, i32); 13] = [
    ("likes", 1),
    ("was_liked", 2),
    ("topics", 4),
    ("replies", 5),
    ("responses", 6),
    ("mentions", 7),
    ("quotes", 9),
    ("edits", 11),
    ("private_messages_sent", 12),
    ("private_messages_received", 13),
    ("solved", 15),
    ("assigned", 16),
    ("linked", 17),
];

/// `GetUserSummary::METRICS`, and the lists after them.
const METRICS: [&str; 12] = [
    "likes_given",
    "likes_received",
    "topics_entered",
    "posts_read_count",
    "days_visited",
    "topic_count",
    "post_count",
    "time_read",
    "recent_time_read",
    "bookmark_count",
    "can_see_summary_stats",
    "can_see_user_actions",
];
const LISTS: [(&str, &str); 7] = [
    ("top_replies", "replies"),
    ("top_links", "links"),
    ("most_liked_by_users", "most_liked_by_users"),
    ("most_liked_users", "most_liked_users"),
    ("most_replied_to_users", "most_replied_to_users"),
    ("top_categories", "top_categories"),
    ("badges", "badges"),
];

fn text<'v>(arguments: &'v Map<String, Value>, name: &str) -> Option<&'v str> {
    arguments.get(name).and_then(Value::as_str)
}

fn number(arguments: &Map<String, Value>, name: &str) -> Option<i64> {
    let value = arguments.get(name)?;
    // 5.0 is an integer to the schema.
    value.as_i64().or(value.as_f64().map(|f| f as i64))
}

fn strings(arguments: &Map<String, Value>, name: &str) -> Vec<String> {
    let list = arguments.get(name).and_then(Value::as_array);
    let list = list.into_iter().flatten().filter_map(Value::as_str);
    list.map(str::to_string).collect()
}

impl Reader<'_> {
    /// `ToolHelpers.visible_user!(username, guardian)`
    async fn visible_user(
        &mut self,
        arguments: &Map<String, Value>,
    ) -> Result<User, super::OperationError> {
        let username = text(arguments, "username").unwrap_or_default();
        match User::find_any(&mut *self.conn, username).await? {
            Some(user) if user.visible_to(self.settings, self.guardian)? => Ok(user),
            _ => Err(self.refuse("user_not_found")),
        }
    }

    fn urls(&self) -> Urls<'_> {
        Urls {
            config: self.config,
            settings: self.settings,
        }
    }
}

/// Run something of the profile's, for the reader.
macro_rules! users {
    ($reader:ident, $urls:ident) => {
        Users {
            conn: &mut *$reader.conn,
            settings: $reader.settings,
            i18n: $reader.i18n,
            guardian: $reader.guardian,
            urls: &$urls,
            base_path: $reader.config.globals.relative_url_root(),
            auth_token: None,
        }
    };
}

/// `GetUser.read!`
pub async fn read(reader: &mut Reader<'_>, arguments: &Map<String, Value>) -> Outcome {
    let user = reader.visible_user(arguments).await?;
    let names = reader.settings.get("enable_names")?.truthy();
    let bio = user.bio_raw.as_deref().unwrap_or_default();
    Ok(json!({
        "id": user.id,
        "username": user.username,
        "name": user.name.as_ref().filter(|_| names),
        "trust_level": user.trust_level,
        "created_at": iso8601(user.created_at),
        "bio": bio.chars().take(500).collect::<String>(),
        "admin": user.admin,
        "moderator": user.moderator,
    }))
}

/// `GetUserSummary.read!`
pub async fn summary(reader: &mut Reader<'_>, arguments: &Map<String, Value>) -> Outcome {
    let user = reader.visible_user(arguments).await?;
    let urls = Urls {
        config: reader.config,
        settings: reader.settings,
    };
    let document = users!(reader, urls).summary(&user).await?;
    let summary = &document["user_summary"];
    let mut out = Map::new();
    out.insert("username".into(), json!(user.username));
    for metric in METRICS {
        out.insert(metric.into(), summary[metric].clone());
    }
    // The serializer embeds the topics as ids, under another key: Rails
    // never finds any here.
    out.insert("top_topics".into(), json!([]));
    for (name, key) in LISTS {
        let list = summary.get(key).cloned().unwrap_or(json!([]));
        out.insert(name.into(), list);
    }
    Ok(Value::Object(out))
}

/// `ToolHelpers.user_post_json(action)`
fn post_json(reader: &Reader<'_>, action: &ActionRow) -> Result<Map<String, Value>, AppError> {
    let title = action.title.as_deref().unwrap_or_default();
    let slug = crate::routes::slugs::slug_for(reader.settings, title)?;
    let slug = if slug.is_empty() { "topic" } else { &slug };
    let excerpt = match action.cooked.as_deref() {
        Some(cooked) if !crate::ruby::is_blank(cooked) => Some(crate::excerpt::excerpt(
            cooked,
            300,
            &crate::excerpt::Options {
                keep_emoji_images: true,
                ..Default::default()
            },
            crate::excerpt::Plugins::from_settings(reader.settings)?,
        )),
        _ => None,
    };
    let json = json!({
        "id": action.post_id.unwrap_or(action.id),
        "topic_id": action.topic_id,
        "post_number": action.post_number,
        "slug": slug,
        "title": action.title,
        "created_at": iso8601(action.created_at),
        "excerpt": excerpt,
        "category_id": action.category_id,
    });
    match json {
        Value::Object(json) => Ok(json),
        _ => unreachable!("written as an object"),
    }
}

/// `ListUserPosts.list!`
pub async fn posts(reader: &mut Reader<'_>, arguments: &Map<String, Value>) -> Outcome {
    let user = reader.visible_user(arguments).await?;
    let page = number(arguments, "page").unwrap_or(0);
    let limit = number(arguments, "limit").unwrap_or(30);
    let query = ActionQuery {
        action_types: &[NEW_TOPIC, REPLY],
        offset: page.saturating_mul(limit),
        limit: limit + 1,
        acting_username: None,
        private_messages: false,
    };
    let Some(actions) = stream(reader, &user, query.action_types, &query).await? else {
        return Err(reader.refuse("user_not_found"));
    };
    let posts = actions.iter().take(limit as usize);
    let posts = posts
        .map(|action| post_json(reader, action))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({
        "posts": posts,
        "meta": { "page": page, "limit": limit, "has_more": actions.len() as i64 > limit },
    }))
}

/// `UserAction.stream`, when the reader may see actions of the types asked
/// for.
async fn stream(
    reader: &mut Reader<'_>,
    user: &User,
    asked: &[i32],
    query: &ActionQuery<'_>,
) -> Result<Option<Vec<ActionRow>>, AppError> {
    let urls = Urls {
        config: reader.config,
        settings: reader.settings,
    };
    let mut users = users!(reader, urls);
    if !users.can_see_actions(user, asked)? {
        return Ok(None);
    }
    Ok(Some(users.stream(user, query).await?))
}

/// `ListUserActions.list!` as the agent's tool calls it, without a block:
/// activity in personal messages is never listed.
pub async fn actions(reader: &mut Reader<'_>, arguments: &Map<String, Value>) -> Outcome {
    let user = reader.visible_user(arguments).await?;
    let asked = strings(arguments, "action_types");
    let asked: Vec<i32> = asked
        .iter()
        .filter_map(|name| ACTION_TYPES.iter().find(|(n, _)| n == name))
        .map(|(_, id)| *id)
        .collect();
    let urls = Urls {
        config: reader.config,
        settings: reader.settings,
    };
    let sees_private = users!(reader, urls).can_see_actions(&user, PRIVATE_TYPES)?;
    let types = match asked.is_empty() && !sees_private {
        true => PUBLIC_TYPES,
        false => &asked,
    };
    let offset = number(arguments, "offset").unwrap_or(0);
    let limit = number(arguments, "limit").unwrap_or(30);
    let query = ActionQuery {
        action_types: types,
        offset,
        limit: limit + 1,
        acting_username: text(arguments, "acting_username"),
        private_messages: false,
    };
    let Some(mut found) = stream(reader, &user, &asked, &query).await? else {
        return Err(reader.refuse("user_not_found"));
    };
    let more = found.len() as i64 > limit;
    found.truncate(limit as usize);
    let mut rows = Vec::new();
    for action in &found {
        let mut row = post_json(reader, action)?;
        let name = ACTION_TYPES
            .iter()
            .find(|(_, id)| *id == action.action_type);
        row.insert("id".into(), json!(action.id));
        for (key, value) in [
            ("action_type", json!(name.map_or("unknown", |(n, _)| *n))),
            ("action_type_id", json!(action.action_type)),
            ("post_id", json!(action.post_id)),
            ("username", json!(action.username)),
            ("acting_username", json!(action.acting_username)),
            ("target_username", json!(action.target_username)),
        ] {
            row.insert(key.into(), value);
        }
        rows.push(row);
    }
    let returned = rows.len() as i64;
    Ok(json!({
        "actions": rows,
        "categories": categories(reader, &found).await?,
        "meta": {
            "offset": offset,
            "limit": limit,
            "returned": returned,
            "has_more": more,
            "next_offset": more.then_some(offset + returned),
        },
    }))
}

/// `categories_json`: the actions' categories and their parents, those the
/// reader may see.
async fn categories(reader: &mut Reader<'_>, found: &[ActionRow]) -> Result<Vec<Value>, AppError> {
    let ids: Vec<i32> = found.iter().filter_map(|a| a.category_id).collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let guardian = reader.guardian;
    let secure = guardian
        .secure_category_ids(&mut *reader.conn, reader.settings)
        .await?;
    let rows: Vec<(i32, String, String, Option<i32>)> = sqlx::query_as(
        "SELECT id, name, slug, parent_category_id FROM categories \
         WHERE (NOT read_restricted OR id = ANY($2)) \
         AND (id = ANY($1) OR id IN (SELECT parent_category_id FROM categories WHERE id = ANY($1))) \
         ORDER BY id",
    )
    .bind(&ids)
    .bind(&secure)
    .fetch_all(&mut *reader.conn)
    .await?;
    let json = |(id, name, slug, parent)| json!({ "id": id, "name": name, "slug": slug, "parent_category_id": parent });
    Ok(rows.into_iter().map(json).collect())
}

/// `ListDirectoryItems.list!`
pub async fn directory_items(reader: &mut Reader<'_>, arguments: &Map<String, Value>) -> Outcome {
    if !reader.settings.get("enable_user_directory")?.truthy() {
        return Err(reader.refuse("user_directory_disabled"));
    }
    let page = number(arguments, "page").unwrap_or(0);
    let limit = number(arguments, "limit").unwrap_or(PAGE_SIZE);
    let owned = |name| text(arguments, name).map(str::to_string);
    let query = directory::Query {
        period: owned("period").unwrap_or_default(),
        group: owned("group"),
        exclude_groups: strings(arguments, "exclude_groups"),
        exclude_usernames: strings(arguments, "exclude_usernames"),
        order: owned("order"),
        ascending: arguments.get("ascending") == Some(&json!(true)),
        name: owned("name"),
        username: owned("username"),
        page,
        limit,
        prioritize_user: false,
        user_field_ids: None,
    };
    let found =
        directory::find(&mut *reader.conn, reader.settings, reader.guardian, &query).await?;
    let Ok(found) = found else {
        return Err(reader.refuse("group_not_found"));
    };
    let mut rows = Vec::new();
    for (item, _) in &found.items {
        rows.push(item_json(reader, *item, &query.period, &found.active).await?);
    }
    let more = (page + 1) * limit < found.total;
    Ok(json!({
        "directory_items": rows,
        "meta": {
            "page": page,
            "limit": limit,
            "returned": rows.len(),
            "total": found.total,
            "has_more": more,
            "next_page": more.then_some(page + 1),
            "last_updated_at": found.last_updated_at.map(iso8601),
        },
    }))
}

async fn item_json(
    reader: &mut Reader<'_>,
    item: i32,
    period: &str,
    active: &[String],
) -> Result<Value, AppError> {
    type Row = (
        i32,
        String,
        Option<String>,
        Option<i32>,
        Option<String>,
        Option<i32>,
        Value,
    );
    let (id, username, name, avatar, group, time_read, stats): Row = sqlx::query_as(
        "SELECT u.id, u.username, u.name, u.uploaded_avatar_id, g.name, us.time_read, to_jsonb(di) \
         FROM directory_items di JOIN users u ON u.id = di.user_id \
         LEFT JOIN groups g ON g.id = u.primary_group_id \
         LEFT JOIN user_stats us ON us.user_id = u.id WHERE di.id = $1",
    )
    .bind(item)
    .fetch_one(&mut *reader.conn)
    .await?;
    let names = reader.settings.get("enable_names")?.truthy();
    let template = crate::avatar::avatar_template(&reader.urls(), id, &username, avatar, None)?;
    let mut out = Map::new();
    out.insert("id".into(), json!(id));
    let user = json!({
        "id": id,
        "username": username,
        "name": name.filter(|_| names),
        "avatar_template": template,
        "primary_group_name": group,
    });
    out.insert("user".into(), user);
    out.insert(
        "time_read".into(),
        json!(time_read.filter(|_| period == "all")),
    );
    for column in AUTOMATIC_COLUMNS {
        let value = match active.iter().any(|a| a == column) {
            true => stats[column].clone(),
            false => Value::Null,
        };
        out.insert(column.into(), value);
    }
    Ok(Value::Object(out))
}
