//! Tools::ListTopics, ListLatestPosts, GetPostReplies and
//! GetTopicViewStats.

use std::collections::HashMap;

use chrono::NaiveDate;
use serde_json::{Value, json};

use super::{EVIDENCE_COLUMNS, Evidence, Outcome, Reader, evidence_json, iso8601};
use crate::posting::revisions::find_post_with_deleted_in;
use crate::routes::posts::{direct_reply_ids, reply_levels};
use crate::topic_guardian::TopicCtx;
use crate::topic_query::{Filter, TopicQuery, TopicRow};
use crate::url::Urls;

/// The latest topics, as many as the list's first page has at most.
pub async fn latest(reader: &mut Reader<'_>, limit: Option<i64>) -> Outcome {
    let limit = limit.unwrap_or(30).clamp(1, 50) as usize;
    let mut topics = TopicQuery {
        conn: &mut *reader.conn,
        settings: reader.settings,
        guardian: reader.guardian,
        options: Default::default(),
        category: Default::default(),
        tags: Default::default(),
        filter: Default::default(),
        user: Default::default(),
    }
    .list(Filter::Latest)
    .await?
    .topics;
    topics.truncate(limit);

    let ids: Vec<i32> = topics.iter().map(|t| t.id).collect();
    let visible = crate::tags::visible_tags_where(reader.guardian, reader.settings)?;
    let rows: Vec<(i32, String)> = sqlx::query_as(&format!(
        "SELECT tt.topic_id, tags.name FROM tags JOIN topic_tags tt ON tt.tag_id = tags.id \
         WHERE tt.topic_id = ANY($1) AND {visible} ORDER BY tt.id"
    ))
    .bind(&ids)
    .fetch_all(&mut *reader.conn)
    .await?;
    let mut tags: HashMap<i32, Vec<String>> = HashMap::new();
    for (topic, name) in rows {
        tags.entry(topic).or_default().push(name);
    }
    let topics = topics
        .iter()
        .map(|t| topic_json(reader, t, tags.remove(&t.id).unwrap_or_default()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({ "topics": topics }))
}

/// `ToolHelpers.topic_json`
fn topic_json(
    reader: &Reader<'_>,
    topic: &TopicRow,
    tags: Vec<String>,
) -> Result<Value, crate::AppError> {
    let slug = match topic.slug.as_deref().filter(|s| !s.is_empty()) {
        Some(slug) => slug.to_string(),
        None => crate::routes::slugs::slug_for(reader.settings, &topic.title)?,
    };
    let urls = Urls {
        config: reader.config,
        settings: reader.settings,
    };
    let base = urls.base_url()?;
    let url = match slug.as_str() {
        "" => format!("{base}/t/{}", topic.id),
        slug => format!("{base}/t/{slug}/{}", topic.id),
    };
    Ok(json!({
        "id": topic.id,
        "title": topic.title,
        "slug": slug,
        "category_id": topic.category_id,
        "tags": tags,
        "posts_count": topic.posts_count,
        "created_at": iso8601(topic.created_at),
        "last_posted_at": topic.last_posted_at.map(iso8601),
        "closed": topic.closed,
        "archived": topic.archived,
        "url": url,
    }))
}

/// `LatestPostsQuery::PAGE_SIZE`
const PAGE_SIZE: i64 = 50;

/// The newest posts, with an excerpt of each (`include_raw: false`).
pub async fn latest_posts(
    reader: &mut Reader<'_>,
    before_post_id: Option<i64>,
    replies_only: bool,
) -> Outcome {
    let allowed = reader.guardian.allowed_category_ids_sql(reader.settings)?;
    let posts: Vec<Evidence> = sqlx::query_as(&format!(
        "SELECT {EVIDENCE_COLUMNS} FROM posts JOIN topics ON topics.id = posts.topic_id \
         LEFT JOIN users ON users.id = posts.user_id \
         WHERE posts.deleted_at IS NULL AND topics.deleted_at IS NULL \
         AND topics.archetype <> 'private_message' AND topics.visible AND NOT posts.hidden \
         AND posts.post_type = 1 AND topics.category_id IN ({allowed}) \
         AND ($1::bigint IS NULL OR posts.id < $1) ORDER BY posts.id DESC LIMIT $2"
    ))
    .bind(before_post_id)
    .bind(PAGE_SIZE)
    .fetch_all(&mut *reader.conn)
    .await?;
    let returned = posts.len();
    let last = posts.last().map(|p| p.id);
    let rows: Vec<Evidence> = posts
        .into_iter()
        .filter(|p| !replies_only || p.post_number > 1)
        .collect();
    Ok(json!({
        "posts": evidence_json(&rows, reader.settings)?,
        "meta": {
            "before_post_id": before_post_id,
            "upstream_page_size": PAGE_SIZE,
            "upstream_returned": returned,
            "returned": rows.len(),
            "has_more": null,
            "page_was_full": returned as i64 == PAGE_SIZE,
            "next_before_post_id": last,
            "replies_only_projection": replies_only,
            "anonymous_cache_seconds": 60,
        },
    }))
}

const DIRECT_REPLIES_LIMIT: usize = 20;
/// `TopicView.chunk_size`
const CHUNK_SIZE: i64 = 20;

/// The replies around a post, with an excerpt of each
/// (`include_raw: false`).
pub async fn post_replies(
    reader: &mut Reader<'_>,
    post_id: i64,
    mode: &str,
    after_post_number: Option<i64>,
) -> Outcome {
    let guardian = reader.guardian;
    let id = i32::try_from(post_id).unwrap_or(0);
    let found = find_post_with_deleted_in(&mut *reader.conn, reader.settings, guardian, id).await?;
    let Some(post) = found else {
        return Err(reader.refuse("post_not_found"));
    };
    let secured = guardian
        .visible_posts_clause(&mut *reader.conn, reader.settings, "p")
        .await?
        .unwrap_or_else(|| "TRUE".to_string());
    // TopicView keeps whispers from admins too, where they are off.
    let types = guardian.visible_post_types(reader.settings)?;
    let ids = match mode {
        "reply_ids" => {
            let replies =
                reply_levels(&mut *reader.conn, &secured, id, post.topic_id, true).await?;
            let replies: Vec<Value> = replies
                .iter()
                .map(|(id, level)| json!({ "id": id, "level": level }))
                .collect();
            return Ok(json!({
                "post_id": id,
                "mode": mode,
                "replies": replies,
                "meta": {
                    "returned": replies.len(),
                    "exhaustive": false,
                    "upstream_bounded": "recursive descendants up to depth 1000",
                },
            }));
        }
        "direct_replies" => {
            let after = after_post_number.unwrap_or(0).max(1);
            direct_reply_ids(&mut *reader.conn, &secured, id, after).await?
        }
        "reply_history" => reply_history(reader, &secured, &types, id, post.topic_id).await?,
        _ => return Err(reader.refuse("invalid_reply_mode")),
    };
    let posts: Vec<Evidence> = sqlx::query_as(&format!(
        "SELECT {EVIDENCE_COLUMNS} FROM posts JOIN topics ON topics.id = posts.topic_id \
         LEFT JOIN users ON users.id = posts.user_id \
         WHERE posts.id = ANY($1) AND posts.topic_id = $2 AND posts.post_type = ANY($3) \
         ORDER BY array_position($1, posts.id)"
    ))
    .bind(&ids)
    .bind(post.topic_id)
    .bind(&types)
    .fetch_all(&mut *reader.conn)
    .await?;
    let direct = mode == "direct_replies";
    Ok(json!({
        "post_id": id,
        "mode": mode,
        "posts": evidence_json(&posts, reader.settings)?,
        "meta": {
            "returned": posts.len(),
            "has_more": null,
            "page_was_full": direct.then_some(posts.len() == DIRECT_REPLIES_LIMIT),
            "upstream_limit": if direct {
                json!(DIRECT_REPLIES_LIMIT)
            } else {
                json!("site max_reply_history")
            },
        },
    }))
}

/// `TopicView.new(topic, user, reply_history_for:).posts`, those the
/// reader may see: the posts this one answers, and those they answer.
async fn reply_history(
    reader: &mut Reader<'_>,
    secured: &str,
    types: &[i32],
    post_id: i32,
    topic_id: i32,
) -> Result<Vec<i32>, crate::AppError> {
    let most = reader.settings.get("max_reply_history")?.to_i();
    // Those who see deleted posts read a deleted first one.
    let guardian = reader.guardian;
    let deleted = match guardian.can_delete_all_posts_and_topics(reader.settings)? {
        true => "(p.deleted_at IS NULL OR p.post_number = 1)",
        false => "p.deleted_at IS NULL",
    };
    Ok(sqlx::query_scalar(&format!(
        "WITH RECURSIVE breadcrumb(id, reply_to_post_number, topic_id, level) AS ( \
           SELECT id, reply_to_post_number, topic_id, 0 FROM posts WHERE id = $1 \
           UNION \
           SELECT p.id, p.reply_to_post_number, p.topic_id, b.level + 1 FROM posts p, breadcrumb b \
           WHERE b.reply_to_post_number = p.post_number AND b.topic_id = p.topic_id AND b.level < $2 \
         ) \
         SELECT p.id FROM posts p WHERE p.id IN (SELECT id FROM breadcrumb WHERE id <> $1) \
         AND p.topic_id = $3 AND p.post_type = ANY($6) AND {deleted} AND {secured} \
         AND (p.post_number = 1 OR p.user_id IS NULL OR p.user_id NOT IN \
              (SELECT ignored_user_id FROM ignored_users WHERE user_id = $4)) \
         ORDER BY p.sort_order LIMIT $5"
    ))
    .bind(post_id)
    .bind(most)
    .bind(topic_id)
    .bind(reader.guardian.user_id())
    .bind(CHUNK_SIZE)
    .bind(types)
    .fetch_all(&mut *reader.conn)
    .await?)
}

/// `TopicViewStatsQuery::MAX_STATS`
const MAX_STATS: i64 = 300;

pub async fn view_stats(
    reader: &mut Reader<'_>,
    topic_id: i64,
    from: Option<&str>,
    to: Option<&str>,
) -> Outcome {
    let (guardian, settings) = (reader.guardian, reader.settings);
    let id = i32::try_from(topic_id).unwrap_or(0);
    let topic = TopicCtx::load(&mut *reader.conn, settings, guardian, id).await?;
    let secure = guardian
        .secure_category_ids(&mut *reader.conn, settings)
        .await?;
    let seen = match topic.filter(|t| !t.trashed()) {
        Some(topic) => guardian.can_see_topic(settings, &topic, true, &secure)?,
        None => false,
    };
    if !seen {
        return Err(reader.refuse("topic_not_found"));
    }
    let today = crate::clock::now_naive().date();
    let day = |given: Option<&str>, default: NaiveDate| match given {
        Some(text) => parse_date(text).ok_or_else(|| reader.refuse("invalid_date")),
        None => Ok(default),
    };
    let first = day(from, today - chrono::Duration::days(30))?;
    let last = day(to, today)?;
    let mut stats: Vec<(NaiveDate, i64)> = sqlx::query_as(
        "SELECT viewed_at, anonymous_views::bigint + logged_in_views FROM topic_view_stats \
         WHERE topic_id = $1 AND viewed_at BETWEEN $2 AND $3 ORDER BY viewed_at DESC LIMIT $4",
    )
    .bind(id)
    .bind(first)
    .bind(last)
    .bind(MAX_STATS)
    .fetch_all(&mut *reader.conn)
    .await?;
    stats.reverse();
    let rows: Vec<Value> = stats
        .iter()
        .map(|(day, views)| json!({ "viewed_at": day.to_string(), "views": views }))
        .collect();
    let given = from.is_some() || to.is_some();
    Ok(json!({
        "topic_id": id,
        "view_stats": rows,
        "meta": {
            "from": from,
            "to": to,
            "default_range_days": (!given).then_some(30),
            "upstream_max_rows": MAX_STATS,
            "returned": rows.len(),
        },
    }))
}

/// `Date.iso8601(value)`, of the year, month and day that open it (the
/// week and ordinal dates it also reads are not asked for).
fn parse_date(value: &str) -> Option<NaiveDate> {
    let value = value.trim_start();
    let extended = value
        .get(..10)
        .and_then(|day| NaiveDate::parse_from_str(day, "%Y-%m-%d").ok());
    extended.or_else(|| {
        value
            .get(..8)
            .filter(|day| day.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|day| NaiveDate::parse_from_str(day, "%Y%m%d").ok())
    })
}
