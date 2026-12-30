//! Tools::Read, Tools::ListCategories and Tools::ListTags.

use serde_json::{Value, json};

use super::{
    category_breadcrumb, counted, details, flag, forum_guardian, int, record_reads, slug,
    visible_topic_tags,
};
use crate::AppError;
use crate::guardian::Guardian;
use crate::plugins::ai::agents::bot::{Found, Invocation, integer};
use crate::plugins::ai::agents::bot_context::BotContext;
use crate::plugins::ai::completions::Cx;
use crate::topic_guardian::TopicCtx;

const MAX_POSTS: i64 = 100;
const MAX_LISTED: i64 = 100;

/// A topic, or the posts of it asked for, as text.
pub(super) async fn read(
    cx: &Cx<'_>,
    call: &Invocation,
    context: &mut BotContext,
) -> Result<Found, AppError> {
    let mut conn = cx.pool.acquire().await?;
    let guardian = forum_guardian(&mut conn, context, flag(call, "read_private")).await?;
    let asked = call.parameters.get("topic_id").cloned();
    let topic_id = i32::try_from(int(&call.parameters, "topic_id")).unwrap_or(0);
    let topic = TopicCtx::load(&mut conn, cx.settings, &guardian, topic_id).await?;
    let secure = guardian.secure_category_ids(&mut conn, cx.settings).await?;
    let topic = match topic.filter(|t| !t.trashed()) {
        Some(topic) if guardian.can_see_topic(cx.settings, &topic, true, &secure)? => topic,
        _ => {
            return Ok(Found {
                result: json!({ "topic_id": asked, "description": "Topic not found" }),
                details: details(cx, call, &[("title", ""), ("url", "")]),
                ..Found::default()
            });
        }
    };
    let private_message = topic.private_message();
    let (title, stored): (String, Option<String>) =
        sqlx::query_as("SELECT title, slug FROM topics WHERE id = $1")
            .bind(topic_id)
            .fetch_one(&mut *conn)
            .await?;

    let given = call
        .parameters
        .get("post_numbers")
        .and_then(Value::as_array);
    let numbers: Option<Vec<i32>> = given.filter(|n| !n.is_empty()).map(|numbers| {
        let numbers = numbers.iter().map(integer);
        numbers.filter_map(|n| i32::try_from(n).ok()).collect()
    });
    let base = cx.config.globals.relative_url_root();
    let mut url = match slug(cx, stored, &title)?.as_str() {
        "" => format!("{base}/t/{topic_id}"),
        slug => format!("{base}/t/{slug}/{topic_id}"),
    };
    if let Some(number) = numbers.as_ref().and_then(|n| n.first()).filter(|n| **n > 1) {
        url.push_str(&format!("/{number}"));
    }

    let mut content = format!("title: {title}");
    let category = category_breadcrumb(&mut conn, cx, &guardian, topic.category_id, " ").await?;
    if !crate::ruby::is_blank(&category) {
        content.push_str(&format!("\ncategories: {category}"));
    }
    let tags = visible_topic_tags(&mut conn, cx, &guardian, topic_id, private_message).await?;
    if !tags.is_empty() {
        let (ids, names): (Vec<i32>, Vec<String>) = tags.into_iter().unzip();
        let message = private_message.then_some(topic_id);
        record_reads(context, &guardian, ids, message, None);
        content.push_str(&format!("\ntags: {}\n\n", names.join(", ")));
    }

    let visible = guardian.visible_posts_without_topic_check_clause(cx.settings, "posts")?;
    let posts: Vec<(Option<String>, Option<String>, String)> = sqlx::query_as(&format!(
        "SELECT users.name, users.username, posts.raw FROM posts \
         LEFT JOIN users ON users.id = posts.user_id \
         WHERE posts.topic_id = $1 AND posts.deleted_at IS NULL AND {} \
         AND ($2::int[] IS NULL OR posts.post_number = ANY($2)) \
         ORDER BY posts.post_number LIMIT $3",
        visible.as_deref().unwrap_or("TRUE"),
    ))
    .bind(topic_id)
    .bind(&numbers)
    .bind(MAX_POSTS)
    .fetch_all(&mut *conn)
    .await?;
    drop(conn);
    let names = cx.settings.get("enable_names")?.truthy();
    for (name, username, raw) in posts {
        let username = username.unwrap_or_default();
        let author = if names {
            format!("{}({username})", name.unwrap_or_default())
        } else {
            username
        };
        content.push_str(&format!("\n\n{author} said:\n\n{raw}"));
    }

    // truncate(content, max_length: 20_000, percent_length: 0.3)
    let most = ((call.max_prompt_tokens as f64 * 0.3) as i64).min(20_000);
    let strict = cx.settings.get("ai_strict_token_counting")?.truthy();
    let content = call.tokenizer.truncate(&content, most as f64, strict);
    let mut result = json!({
        "topic_id": asked,
        "content": crate::search::squish(&content),
    });
    if numbers.is_some() {
        result["post_numbers"] = json!(given);
    }
    Ok(Found {
        result,
        details: details(cx, call, &[("title", &title), ("url", &url)]),
        ..Found::default()
    })
}

type CategoryRow = (
    String,
    String,
    Option<String>,
    i32,
    i32,
    i32,
    i32,
    Option<i32>,
);

pub(super) async fn categories(
    cx: &Cx<'_>,
    call: &Invocation,
    context: &mut BotContext,
) -> Result<Found, AppError> {
    let mut conn = cx.pool.acquire().await?;
    let guardian = forum_guardian(&mut conn, context, flag(call, "read_private")).await?;
    let allowed = guardian.allowed_category_ids_sql(cx.settings)?;
    // A parent the reader may not see is not named by its id either.
    let rows: Vec<CategoryRow> = sqlx::query_as(&format!(
        "SELECT name, slug, description, posts_year, posts_month, posts_week, id, \
                CASE WHEN parent_category_id IN ({allowed}) THEN parent_category_id END \
         FROM categories WHERE id IN ({allowed}) ORDER BY id LIMIT $1"
    ))
    .bind(MAX_LISTED)
    .fetch_all(&mut *conn)
    .await?;
    let shown = rows.iter().flat_map(|row| [Some(row.6), row.7]).flatten();
    record_reads(context, &guardian, None, None, shown);
    Ok(Found {
        details: counted(cx, call, rows.len(), &[]),
        result: json!({
            "rows": rows,
            "column_names": [
                "Name", "Slug", "Description", "Posts Year", "Posts Month", "Posts Week",
                "id", "parent_category_id",
            ],
        }),
        ..Found::default()
    })
}

pub(super) async fn tags(
    cx: &Cx<'_>,
    call: &Invocation,
    context: &mut BotContext,
) -> Result<Found, AppError> {
    let mut conn = cx.pool.acquire().await?;
    let guardian = forum_guardian(&mut conn, context, flag(call, "read_private")).await?;
    let visible = crate::tags::visible_tags_where(&guardian, cx.settings)?;
    let sql = if guardian.is_anonymous() {
        format!(
            "SELECT tags.id, tags.name, tags.public_topic_count::bigint FROM tags \
             WHERE tags.public_topic_count > 0 AND {visible} \
             ORDER BY tags.public_topic_count DESC, tags.id LIMIT $1"
        )
    } else {
        private_tags(cx, &guardian, &visible)?
    };
    let tags: Vec<(i32, String, i64)> = sqlx::query_as(&sql)
        .bind(MAX_LISTED)
        .fetch_all(&mut *conn)
        .await?;
    record_reads(context, &guardian, tags.iter().map(|t| t.0), None, None);
    let rows: Vec<Value> = tags
        .iter()
        .map(|(_, name, count)| json!([name, count]))
        .collect();
    Ok(Found {
        details: counted(cx, call, rows.len(), &[]),
        result: json!({ "column_names": ["Name", "Topic Count"], "rows": rows }),
        ..Found::default()
    })
}

/// `private_tags(guardian)`: counted over the categories they may read,
/// without the shared drafts the categories' counters include.
fn private_tags(cx: &Cx<'_>, guardian: &Guardian, visible: &str) -> Result<String, AppError> {
    let allowed = guardian.allowed_category_ids_sql(cx.settings)?;
    let suppressed = cx
        .settings
        .get("suppress_secured_categories_from_admin")?
        .truthy();
    let drafts_too =
        guardian.is_admin() && !suppressed || guardian.can_see_shared_draft(cx.settings)?;
    let (join, less) = if drafts_too {
        (String::new(), "")
    } else {
        (
            format!(
                "LEFT JOIN (SELECT tt.tag_id, COUNT(*) AS draft_count FROM topic_tags tt \
                   JOIN topics t ON t.id = tt.topic_id AND t.deleted_at IS NULL \
                   WHERE tt.topic_id IN (SELECT topic_id FROM shared_drafts) \
                   AND t.category_id IN ({allowed}) GROUP BY tt.tag_id) drafts \
                 ON drafts.tag_id = stats.tag_id"
            ),
            " - COALESCE(MAX(drafts.draft_count), 0)",
        )
    };
    Ok(format!(
        "SELECT tags.id, tags.name, counts.total FROM tags \
         JOIN (SELECT stats.tag_id, (SUM(stats.topic_count){less})::bigint AS total \
               FROM category_tag_stats stats {join} \
               WHERE stats.category_id IN ({allowed}) AND stats.topic_count > 0 \
               GROUP BY stats.tag_id) counts ON counts.tag_id = tags.id \
         WHERE counts.total > 0 AND {visible} ORDER BY counts.total DESC, tags.id LIMIT $1"
    ))
}
