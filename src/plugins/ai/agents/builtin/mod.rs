//! What discourse-ai's built-in tools do when the model calls them
//! (lib/agents/tools/). Ported so far: those that read the forum, some by
//! an MCP operation, the clock and the random picker, and in actions.rs
//! those that change topics and posts. The others are refused
//! (ROADMAP 202b6), as the custom ones are (202b8).

pub mod actions;
mod forum;
mod operations;
mod read_post;
mod search;
mod small;
mod users;

use chrono::NaiveDateTime;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::bot::{Found, Invocation, Progress, Tools, integer};
use super::bot_context::BotContext;
use super::runtime::RuntimeTool;
use crate::guardian::Guardian;
use crate::plugins::ai::completions::Cx;
use crate::{AppError, Unsupported};

type OnProgress<'t> = &'t mut (dyn for<'p> FnMut(Progress<'p>) + Send);

/// The site's own tools.
pub struct Builtin;

impl Tools for Builtin {
    fn summary(&self, cx: &Cx<'_>, call: &Invocation) -> String {
        match call.tool {
            RuntimeTool::Recorded(_) => super::catalog::t_or_missing(
                cx.i18n,
                &format!("discourse_ai.ai_bot.tool_summary.{}", call.name),
            ),
            RuntimeTool::Custom(_) => call.name.clone(),
        }
    }

    fn invoke<'t>(
        &'t self,
        cx: &'t Cx<'_>,
        call: &'t Invocation,
        context: &'t mut BotContext,
        progress: OnProgress<'t>,
    ) -> BoxFuture<'t, Result<Found, AppError>> {
        Box::pin(async move {
            let RuntimeTool::Recorded(tool) = &call.tool else {
                return Err(Unsupported("a custom tool called by the bot (ROADMAP 202b8)").into());
            };
            let class = tool.class.strip_prefix("DiscourseAi::Agents::Tools::");
            match class.unwrap_or_default() {
                "ListCategories" => forum::categories(cx, call, context).await,
                "ListTags" => forum::tags(cx, call, context).await,
                "RandomPicker" => Ok(small::random_picker(cx, call)),
                "Read" => forum::read(cx, call, context).await,
                "ReadPost" => read_post::read_post(cx, call, context).await,
                "Search" => search::search(cx, call, context, progress).await,
                "Time" => Ok(small::time(cx, call)),
                "ListUsers" => users::users(cx, call, context).await,
                class @ ("GetGroup" | "GetPostReplies" | "GetTopicViewStats" | "GetUser"
                | "GetUserSummary" | "ListDirectoryItems" | "ListGroupMembers"
                | "ListGroupPosts" | "ListGroups" | "ListLatestPosts" | "ListTopics"
                | "ListUserActions" | "ListUserPosts" | "SearchTagGroups") => operations::run(cx, call, context, class).await,
                _ => Err(Unsupported(
                    "a built-in agent tool that is not ported yet, called by the bot (ROADMAP 202b6)",
                )
                .into()),
            }
        })
    }
}

/// `details`: the tool's description, filled in.
fn details(cx: &Cx<'_>, call: &Invocation, args: &[(&str, &str)]) -> String {
    let key = format!("discourse_ai.ai_bot.tool_description.{}", call.name);
    crate::plugins::ai::t(cx.i18n, &key, args)
}

/// The same, of a description that counts.
fn counted(cx: &Cx<'_>, call: &Invocation, count: usize, args: &[(&str, &str)]) -> String {
    let key = format!("discourse_ai.ai_bot.tool_description.{}", call.name);
    crate::plugins::ai::t_count(cx.i18n, &key, count as i64, args)
}

/// `options[name]` of a boolean option.
fn flag(call: &Invocation, name: &str) -> bool {
    match &call.options[name] {
        Value::Bool(on) => *on,
        Value::String(s) => s == "true",
        _ => false,
    }
}

fn int(parameters: &Map<String, Value>, name: &str) -> i64 {
    parameters.get(name).map_or(0, integer)
}

/// `forum_guardian(private_access:)`: anonymous, unless the agent may read
/// what the user it answers can.
async fn forum_guardian(
    conn: &mut PgConnection,
    context: &mut BotContext,
    private_access: bool,
) -> Result<Guardian, AppError> {
    let (true, Some(user)) = (private_access, &context.user) else {
        return Ok(Guardian::anonymous());
    };
    let guardian = match &context.guardian {
        Some(guardian) => guardian.clone(),
        None => Guardian::for_user(conn, user).await?,
    };
    if guardian.is_anonymous() {
        return Ok(guardian);
    }
    context.forum_reads.reader = guardian.user_id().map(i64::from);
    Ok(guardian)
}

/// `record_forum_reads`: anonymous reads do not depend on who asks, so
/// they need not be checked again.
fn record_reads(
    context: &mut BotContext,
    guardian: &Guardian,
    tags: impl IntoIterator<Item = i32>,
    pm_topics: impl IntoIterator<Item = i32>,
    categories: impl IntoIterator<Item = i32>,
) {
    if guardian.is_anonymous() {
        return;
    }
    let reads = &mut context.forum_reads;
    reads.tags.extend(tags.into_iter().map(i64::from));
    reads.pm_topics.extend(pm_topics.into_iter().map(i64::from));
    reads
        .categories
        .extend(categories.into_iter().map(i64::from));
}

/// `category_breadcrumb(category, guardian, separator:)`
async fn category_breadcrumb(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    guardian: &Guardian,
    category_id: Option<i32>,
    separator: &str,
) -> Result<String, AppError> {
    let allowed = guardian.allowed_category_ids_sql(cx.settings)?;
    let names: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT c.name FROM categories own \
         JOIN categories c ON c.id IN (own.id, own.parent_category_id) \
         WHERE own.id = $1 AND c.id IN ({allowed}) ORDER BY c.id = own.id"
    ))
    .bind(category_id)
    .fetch_all(conn)
    .await?;
    Ok(names.join(separator))
}

/// `topic.tags` the guardian may see: none where `can_see_tags?(topic)` is
/// false.
async fn visible_topic_tags(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    guardian: &Guardian,
    topic_id: i32,
    private_message: bool,
) -> Result<Vec<(i32, String)>, AppError> {
    if !cx.settings.get("tagging_enabled")?.truthy()
        || private_message && !guardian.can_tag_pms(cx.settings)?
    {
        return Ok(Vec::new());
    }
    let visible = crate::tags::visible_tags_where(guardian, cx.settings)?;
    Ok(sqlx::query_as(&format!(
        "SELECT tags.id, tags.name FROM tags JOIN topic_tags tt ON tt.tag_id = tags.id \
         WHERE tt.topic_id = $1 AND {visible} ORDER BY tt.id"
    ))
    .bind(topic_id)
    .fetch_all(conn)
    .await?)
}

/// `topic.slug`, made of the title when none is stored.
fn slug(cx: &Cx<'_>, stored: Option<String>, title: &str) -> Result<String, AppError> {
    match stored.filter(|s| !s.is_empty()) {
        Some(slug) => Ok(slug),
        None => crate::routes::slugs::slug_for(cx.settings, title),
    }
}

/// `post.url`, without the base path.
fn post_url(slug: &str, topic_id: i32, post_number: i32) -> String {
    if slug.is_empty() {
        format!("/t/{topic_id}/{post_number}")
    } else {
        format!("/t/{slug}/{topic_id}/{post_number}")
    }
}

/// `time.iso8601`
fn iso8601(at: NaiveDateTime) -> Value {
    json!(at.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}
