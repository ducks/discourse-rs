//! Tools::Search, over DiscourseAi::Utils::Search.perform_search.
//!
//! Semantic results are not mixed in yet (ROADMAP 202e): where the site
//! has them on, the search answers with its keyword ones, as Rails' does
//! when the embeddings' provider fails.

use std::collections::{BTreeSet, HashMap};

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};

use super::{
    OnProgress, category_breadcrumb, counted, flag, forum_guardian, int, post_url, record_reads,
    slug, visible_topic_tags,
};
use crate::AppError;
use crate::guardian::Guardian;
use crate::plugins::ai::agents::bot::{Found, Invocation, Progress, integer};
use crate::plugins::ai::agents::bot_context::BotContext;
use crate::plugins::ai::completions::Cx;
use crate::search::{SearchArgs, SearchError, SearchLogCache};
use crate::url::Urls;

/// What a search may be narrowed by, as `search_args` orders them and as
/// `perform_search` does.
const TERMS: [&str; 8] = [
    "category",
    "user",
    "order",
    "max_posts",
    "tags",
    "before",
    "after",
    "status",
];

#[derive(sqlx::FromRow)]
struct Row {
    id: i32,
    topic_id: i32,
    post_number: i32,
    username: Option<String>,
    cooked: String,
    created_at: NaiveDateTime,
    like_count: i32,
    title: String,
    slug: Option<String>,
    category_id: Option<i32>,
    archetype: String,
    views: i32,
    topic_likes: i32,
    posts_count: i32,
}

pub(super) async fn search(
    cx: &Cx<'_>,
    call: &Invocation,
    context: &mut BotContext,
    progress: OnProgress<'_>,
) -> Result<Found, AppError> {
    let guardian = {
        let mut conn = cx.pool.acquire().await?;
        forum_guardian(&mut conn, context, flag(call, "search_private")).await?
    };
    let mut parameters = call.parameters.clone();
    if parameters.get("max_posts") == Some(&json!(0)) {
        parameters.remove("max_posts");
    }
    if flag(call, "ignore_user_filter") {
        parameters.remove("user");
    }
    let base = call.options["base_query"].as_str().unwrap_or_default();
    let asked = parameters.get("search_query").and_then(Value::as_str);
    let mut narrowed = Vec::new();
    for key in TERMS {
        let text = match parameters.get(key) {
            Some(Value::String(s)) if !crate::ruby::is_blank(s) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => continue,
        };
        narrowed.push(format!("{key}:{text}"));
    }
    let present = |s: &&str| !crate::ruby::is_blank(s);
    let last_query = [Some(base), asked]
        .into_iter()
        .flatten()
        .filter(present)
        .map(String::from)
        .chain(narrowed.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    progress(Progress::Text(&crate::plugins::ai::t(
        cx.i18n,
        "discourse_ai.ai_bot.searching",
        &[("query", &last_query)],
    )));

    let mut max_results = max_results(call);
    let wanted = int(&parameters, "max_results");
    if wanted > 0 {
        max_results = max_results.min(wanted);
    }
    let query = match (call.options["base_query"].as_str(), asked) {
        (Some(base), Some(asked)) => format!("{base} {asked}"),
        (base, asked) => base.or(asked).unwrap_or_default().to_string(),
    };
    let query = crate::ruby::strip(&query);
    let mut args = Map::new();
    args.insert("search_query".into(), json!(query));
    for key in TERMS {
        if let Some(value) = parameters.get(key).filter(|v| !v.is_null()) {
            args.insert(key.into(), value.clone());
        }
    }
    args.insert("max_results".into(), json!(max_results));

    let mut terms = narrowed;
    if !crate::ruby::is_blank(query) {
        terms.insert(0, query.to_string());
    }
    let mut result = perform_search(
        cx,
        context,
        &guardian,
        query,
        terms.join(" "),
        max_results,
        args,
    )
    .await?;
    let count = result["rows"].as_array().map_or(0, Vec::len);
    if flag(call, "absolute_urls") {
        make_urls_absolute(cx, &mut result)?;
    }
    let url = format!(
        "{}/search?q={}",
        cx.config.globals.relative_url_root(),
        crate::ruby::cgi_escape(&last_query)
    );
    Ok(Found {
        result,
        details: counted(cx, call, count, &[("query", &last_query), ("url", &url)]),
        ..Found::default()
    })
}

/// `calculate_max_results(llm)`
fn max_results(call: &Invocation) -> i64 {
    match integer(&call.options["max_results"]) {
        most if most > 0 => most.min(100),
        _ if call.max_prompt_tokens > 30_000 => 60,
        _ if call.max_prompt_tokens > 10_000 => 40,
        _ => 20,
    }
}

async fn perform_search(
    cx: &Cx<'_>,
    context: &mut BotContext,
    guardian: &Guardian,
    query: &str,
    term: String,
    max_results: i64,
    args: Map<String, Value>,
) -> Result<Value, AppError> {
    let mut conn = cx.pool.acquire().await?;
    let urls = Urls {
        config: cx.config,
        settings: cx.settings,
    };
    let found = crate::search::Search {
        conn: &mut conn,
        settings: cx.settings,
        i18n: cx.i18n,
        guardian,
        urls: &urls,
        base_path: cx.config.globals.relative_url_root(),
        log_cache: &SearchLogCache::default(),
    }
    .execute(&SearchArgs {
        term,
        type_filter: None,
        full_page: true,
        page: 1,
        blurb_length: crate::search::BLURB_LENGTH,
        // `SearchLog.log` keeps no search without an address.
        ip_address: String::new(),
        user_agent: None,
        session_id: None,
        log: false,
        context: None,
        search_for_id: false,
        restrict_to_archetype: None,
    })
    .await;
    let found = match found {
        Err(SearchError::InvalidAccess) => {
            return Ok(json!({
                "args": args,
                "rows": [],
                "instruction": crate::plugins::ai::t(cx.i18n, "invalid_access", &[]),
                "error": "Discourse::InvalidAccess",
            }));
        }
        found => found?,
    };
    let searched = !crate::ruby::is_blank(query);
    if searched
        && cx.settings.get("ai_embeddings_enabled")?.truthy()
        && cx
            .settings
            .get("ai_embeddings_semantic_search_enabled")?
            .truthy()
    {
        tracing::warn!(
            "DiscourseAi: semantic search is not ported (ROADMAP 202e): keyword results only"
        );
    }

    let mut ids: Vec<i32> = Vec::new();
    let mut blurbs: HashMap<i32, String> = HashMap::new();
    let posts = found.as_ref().and_then(|f| f["posts"].as_array());
    for post in posts.into_iter().flatten().take(max_results as usize) {
        let Some(id) = post["id"].as_i64().and_then(|id| i32::try_from(id).ok()) else {
            continue;
        };
        ids.push(id);
        if searched {
            blurbs.insert(id, post["blurb"].as_str().unwrap_or_default().to_string());
        }
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT p.id, p.topic_id, p.post_number, u.username, p.cooked, p.created_at, \
                p.like_count, t.title, t.slug, t.category_id, t.archetype, t.views, \
                t.like_count AS topic_likes, t.posts_count \
         FROM posts p JOIN topics t ON t.id = p.topic_id LEFT JOIN users u ON u.id = p.user_id \
         WHERE p.id = ANY($1) ORDER BY array_position($1, p.id)",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(json!({
            "args": args,
            "rows": [],
            "instruction": "nothing was found, expand your search",
        }));
    }

    let base = cx.config.globals.relative_url_root();
    let (mut tags_read, mut messages_read) = (BTreeSet::new(), BTreeSet::new());
    let mut any_tags = false;
    let mut out = Vec::new();
    for row in rows {
        let private_message = row.archetype == "private_message";
        let tags =
            visible_topic_tags(&mut conn, cx, guardian, row.topic_id, private_message).await?;
        if private_message && !tags.is_empty() {
            messages_read.insert(row.topic_id);
        }
        tags_read.extend(tags.iter().map(|t| t.0));
        let category = category_breadcrumb(&mut conn, cx, guardian, row.category_id, " > ").await?;
        let slug = slug(cx, row.slug, &row.title)?;
        let blurb = blurbs.remove(&row.id);
        let excerpt = match blurb.filter(|b| !crate::ruby::is_blank(b)) {
            Some(blurb) => blurb,
            None => excerpt(cx, &row.cooked, row.topic_id, row.post_number)?,
        };
        let mut cells = vec![
            json!(row.title),
            json!(format!(
                "{base}{}",
                post_url(&slug, row.topic_id, row.post_number)
            )),
            json!(row.username),
            json!(excerpt),
            json!(crate::topic_list::time_json(row.created_at)),
            json!(category),
            json!(row.like_count),
            json!(row.views),
            json!(row.topic_likes),
            json!(row.posts_count - 1),
        ];
        if !tags.is_empty() {
            any_tags = true;
            let names: Vec<String> = tags.into_iter().map(|t| t.1).collect();
            cells.push(json!(names.join(", ")));
        }
        out.push(Value::Array(cells));
    }
    record_reads(context, guardian, tags_read, messages_read, None);
    let mut columns = vec![
        "title",
        "url",
        "username",
        "excerpt",
        "created",
        "category",
        "likes",
        "topic_views",
        "topic_likes",
        "topic_replies",
    ];
    if any_tags {
        columns.push("tags");
    }
    Ok(json!({ "rows": out, "column_names": columns, "args": args }))
}

/// `post.excerpt`
fn excerpt(cx: &Cx<'_>, cooked: &str, topic_id: i32, post_number: i32) -> Result<String, AppError> {
    let most = cx.settings.get("post_excerpt_maxlength")?.to_i().max(0) as usize;
    let options = crate::excerpt::Options {
        post_url: Some(format!("/t/{topic_id}/{post_number}")),
        ..Default::default()
    };
    let plugins = crate::excerpt::Plugins::from_settings(cx.settings)?;
    Ok(crate::excerpt::excerpt(cooked, most, &options, plugins))
}

/// `make_result_urls_absolute!`
fn make_urls_absolute(cx: &Cx<'_>, result: &mut Value) -> Result<(), AppError> {
    let urls = Urls {
        config: cx.config,
        settings: cx.settings,
    };
    let host = urls.base_url_no_prefix()?;
    for row in result["rows"].as_array_mut().into_iter().flatten() {
        if let Some(url) = row.get_mut(1)
            && let Some(path) = url.as_str().filter(|u| u.starts_with('/'))
        {
            *url = json!(format!("{host}{path}"));
        }
    }
    Ok(())
}
