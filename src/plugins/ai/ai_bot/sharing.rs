//! `SharedAiConversation` (app/models/shared_ai_conversation.rb): a copy of
//! a member's conversation with the bot, which its share key opens to
//! anyone while the conversation is still theirs to share. Also who may
//! share one (GuardianExtensions, `EntryPoint.ai_share_error`), a member's
//! shares (SharedConversationsQuery) and the job that follows a change
//! (SharedConversationAdjustUploadSecurity).

use base64::Engine;
use chrono::{DateTime, NaiveDateTime};
use markup5ever_rcdom::Handle;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::playground::historical_bot_user_ids;
use super::{POST_AI_AGENT_ID_FIELD, POST_AI_LLM_NAME_FIELD};
use crate::email::notification::html_escape;
use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::plugins::ai::t;
use crate::plugins::post_voting::votes::can_see_post;
use crate::pretty_text::cleanup::{attr, element_name, fragment_root, has_class, parse, to_html};
use crate::site_settings::SiteSettings;
use crate::themes::json_time;
use crate::topic_guardian::PostCtx;
use crate::url::Urls;
use crate::{AppError, AppState, Unsupported};

/// `Jobs::SharedConversationAdjustUploadSecurity`
pub const ADJUST_UPLOAD_SECURITY: &str = "shared_conversation_adjust_upload_security";
/// The shares' controller.
pub const PATH: &str = "/discourse-ai/ai-bot/shared-ai-conversations";
const DEFAULT_MAX_POSTS: i64 = 100;
/// `SharedConversationsQuery::PAGE_SIZE`
const PAGE_SIZE: usize = 20;

/// Why a topic can't be shared, its key under discourse_ai.share_ai.errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareError {
    NotAllowed,
    OtherPeople,
    OtherContent,
}

impl ShareError {
    pub fn key(self) -> &'static str {
        match self {
            ShareError::NotAllowed => "discourse_ai.share_ai.errors.not_allowed",
            ShareError::OtherPeople => "discourse_ai.share_ai.errors.other_people_in_pm",
            ShareError::OtherContent => "discourse_ai.share_ai.errors.other_content_in_pm",
        }
    }
}

/// `require_site_settings!`: the bot is on and some group may share.
pub fn enabled(settings: &SiteSettings) -> Result<bool, AppError> {
    Ok(crate::plugins::ai::enabled(settings)?
        && settings.get("ai_bot_enabled")?.truthy()
        && !settings
            .get("ai_bot_public_sharing_allowed_groups")?
            .to_s()
            .is_empty())
}

/// A topic as sharing reads it.
#[derive(sqlx::FromRow)]
pub struct Target {
    pub id: i32,
    title: String,
    archetype: String,
}

impl Target {
    /// `Topic.find_by(id:)`: none for a deleted one.
    pub async fn find(conn: &mut PgConnection, id: i32) -> Result<Option<Target>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, title, archetype FROM topics WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(id)
        .fetch_optional(conn)
        .await
    }
}

async fn others_posted(
    conn: &mut PgConnection,
    topic_id: i32,
    user_id: i32,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM posts WHERE topic_id = $1 AND deleted_at IS NULL \
                          AND user_id > 0 AND user_id <> $2)",
    )
    .bind(topic_id)
    .bind(user_id)
    .fetch_one(conn)
    .await
}

/// `guardian.can_share_ai_bot_conversation?(topic)`
async fn can_share(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    topic: &Target,
) -> Result<bool, AppError> {
    let Some(user_id) = guardian.user_id() else {
        return Ok(false);
    };
    if !enabled(settings)?
        || !guardian.in_setting_groups(settings, "ai_bot_public_sharing_allowed_groups")?
        || topic.archetype != "private_message"
    {
        return Ok(false);
    }
    let groups: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM topic_allowed_groups WHERE topic_id = $1)",
    )
    .bind(topic.id)
    .fetch_one(&mut *conn)
    .await?;
    if groups {
        return Ok(false);
    }
    let allowed: Vec<i32> =
        sqlx::query_scalar("SELECT user_id FROM topic_allowed_users WHERE topic_id = $1")
            .bind(topic.id)
            .fetch_all(&mut *conn)
            .await?;
    if !allowed.contains(&user_id) || allowed.iter().any(|id| *id > 0 && *id != user_id) {
        return Ok(false);
    }
    let bots = historical_bot_user_ids(&mut *conn, None).await?;
    if !allowed.iter().any(|id| bots.contains(id)) {
        return Ok(false);
    }
    Ok(!others_posted(conn, topic.id, user_id).await?)
}

/// `EntryPoint.ai_share_error(topic, guardian)`: what is wrong is told
/// only to one who sees the message.
pub async fn share_error(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    topic: &Target,
) -> Result<Option<ShareError>, AppError> {
    if can_share(conn, settings, guardian, topic).await? {
        return Ok(None);
    }
    let Some(user_id) = guardian.user_id() else {
        return Ok(Some(ShareError::NotAllowed));
    };
    if !crate::onebox::can_see_topic(conn, settings, guardian, topic.id).await? {
        return Ok(Some(ShareError::NotAllowed));
    }
    let others: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM topic_allowed_users \
                        WHERE topic_id = $1 AND user_id > 0 AND user_id <> $2)",
    )
    .bind(topic.id)
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Some(if others {
        ShareError::OtherPeople
    } else if others_posted(conn, topic.id, user_id).await? {
        ShareError::OtherContent
    } else {
        ShareError::NotAllowed
    }))
}

/// `AiArtifact.enabled?`'s modes: `ARTIFACT_SECURITY_MODES`.
fn artifacts_shown(settings: &SiteSettings) -> Result<bool, AppError> {
    Ok(matches!(
        settings.get("ai_artifact_security")?.to_s().as_str(),
        "lax" | "hybrid" | "strict"
    ))
}

/// The `div.ai-artifact`s of a fragment, in order.
fn artifact_nodes(node: &Handle, out: &mut Vec<Handle>) {
    for child in node.children.borrow().iter() {
        if element_name(child) == Some("div") && has_class(child, "ai-artifact") {
            out.push(child.clone());
        }
        artifact_nodes(child, out);
    }
}

fn artifact_id(node: &Handle) -> i64 {
    attr(node, "data-ai-artifact-id").map_or(0, |id| crate::ruby::to_i(&id))
}

/// `AiArtifact.iframe_for(id, version)`
fn iframe_for(i18n: &I18n, base_url: &str, id: i64, version: Option<i64>) -> String {
    let mut url = format!("{base_url}/discourse-ai/ai-bot/artifacts/{id}");
    let mut version_attr = String::new();
    if let Some(version) = version {
        url.push_str(&format!("/{version}"));
        version_attr = format!("data-artifact-version='{version}'");
    }
    let link = t(i18n, "discourse_ai.ai_artifact.link", &[]);
    let copy = t(i18n, "discourse_ai.ai_artifact.copy_embed", &[]);
    format!(
        "<div class='ai-artifact'>\n  <iframe src='{url}' frameborder=\"0\" height=\"100%\" width=\"100%\"></iframe>\n  \
         <div class='ai-artifact-controls'>\n    <a href='{url}' class='link-artifact' target='_blank'>{link}</a>\n    \
         <a href class='copy-embed' data-artifact-id=\"{id}\" {version_attr} data-url=\"{url}\">{copy}</a>\n  </div>\n</div>\n"
    )
}

/// `cook_artifacts(post, artifact_ids:)`: each artifact in a frame, with
/// the artifacts' ids.
fn cook_artifacts(i18n: &I18n, base_url: &str, cooked: &str) -> (String, Vec<i64>) {
    let dom = parse(cooked);
    let mut nodes = Vec::new();
    artifact_nodes(&dom.document, &mut nodes);
    let mut ids = Vec::new();
    for node in nodes {
        let id = artifact_id(&node);
        if id <= 0 {
            continue;
        }
        let version = attr(&node, "data-ai-artifact-version").map(|v| crate::ruby::to_i(&v));
        ids.push(id);
        let frame = parse(&iframe_for(i18n, base_url, id, version));
        let children = std::mem::take(&mut *fragment_root(&frame).children.borrow_mut());
        crate::onebox::replace_node(&node, children);
    }
    (to_html(&dom), ids)
}

#[derive(sqlx::FromRow)]
struct ConversationPost {
    id: i32,
    user_id: Option<i32>,
    created_at: NaiveDateTime,
    cooked: String,
    post_number: i32,
    username: Option<String>,
    name: Option<String>,
    llm_name: Option<String>,
    agent_id: Option<String>,
}

/// `conversation_posts(topic)`, with their authors and the bot's fields.
async fn conversation_posts(
    conn: &mut PgConnection,
    topic_id: i32,
) -> Result<Vec<ConversationPost>, sqlx::Error> {
    sqlx::query_as(
        "SELECT p.id, p.user_id, p.created_at, p.cooked, p.post_number, u.username, u.name, \
                (SELECT value FROM post_custom_fields WHERE post_id = p.id AND name = $2 ORDER BY id DESC LIMIT 1) AS llm_name, \
                (SELECT value FROM post_custom_fields WHERE post_id = p.id AND name = $3 ORDER BY id DESC LIMIT 1) AS agent_id \
         FROM posts p LEFT JOIN users u ON u.id = p.user_id \
         WHERE p.topic_id = $1 AND p.post_type = 1 AND p.cooked IS NOT NULL AND p.deleted_at IS NULL \
         ORDER BY p.post_number LIMIT $4",
    )
    .bind(topic_id)
    .bind(POST_AI_LLM_NAME_FIELD)
    .bind(POST_AI_AGENT_ID_FIELD)
    .bind(DEFAULT_MAX_POSTS)
    .fetch_all(conn)
    .await
}

/// `ActiveSupport::Inflector.humanize` of a model's name, which lowers the
/// words it joins.
fn humanize(name: &str) -> String {
    let lower = name.trim_start_matches('_').to_lowercase();
    crate::plugins::ai::agents::errors::humanize(&lower)
}

/// What a share keeps: `build_conversation_data`.
pub struct Conversation {
    pub llm_name: String,
    pub title: String,
    pub excerpt: String,
    pub context: Vec<Value>,
}

/// `build_conversation_data(topic, include_usernames:)`
pub async fn build(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    urls: &Urls<'_>,
    topic: &Target,
    include_usernames: bool,
) -> Result<Conversation, AppError> {
    let legacy: Option<(i32, String)> = sqlx::query_as(
        "SELECT m.user_id, m.name FROM llm_models m \
         WHERE m.user_id IN (SELECT user_id FROM topic_allowed_users WHERE topic_id = $1) \
         ORDER BY m.id DESC LIMIT 1",
    )
    .bind(topic.id)
    .fetch_optional(&mut *conn)
    .await?;
    let posts = conversation_posts(&mut *conn, topic.id).await?;
    let agents: std::collections::HashMap<i64, String> =
        sqlx::query_as("SELECT id, name FROM ai_agents")
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    let bots = historical_bot_user_ids(&mut *conn, Some(topic.id)).await?;
    let unknown = t(i18n, "discourse_ai.unknown_model", &[]);
    let shown = artifacts_shown(settings)?;
    let base_url = urls.base_url()?;

    let mut mapped = Vec::with_capacity(posts.len());
    let mut names: Vec<String> = Vec::new();
    let mut referenced: Vec<Vec<i64>> = Vec::new();
    for post in &posts {
        let by_bot = post.user_id.is_some_and(|id| bots.contains(&id));
        let agent_id = post
            .agent_id
            .as_deref()
            .filter(|id| !crate::ruby::is_blank(id))
            .map(crate::ruby::to_i);
        let llm_name = by_bot
            .then(|| {
                post.llm_name
                    .clone()
                    .filter(|name| !crate::ruby::is_blank(name))
                    .or_else(|| {
                        legacy
                            .as_ref()
                            .filter(|(id, _)| Some(*id) == post.user_id)
                            .map(|(_, name)| humanize(name))
                    })
                    .or_else(|| agent_id.is_none().then(|| unknown.clone()))
            })
            .flatten();
        let agent = agent_id
            .filter(|_| by_bot)
            .and_then(|id| agents.get(&id).cloned());
        let (cooked, ids) = if shown {
            cook_artifacts(i18n, &base_url, &post.cooked)
        } else {
            (post.cooked.clone(), Vec::new())
        };
        let mut entry = Map::new();
        entry.insert("id".into(), json!(post.id));
        if let Some(user_id) = post.user_id {
            entry.insert("user_id".into(), json!(user_id));
        }
        entry.insert("created_at".into(), json!(json_time(post.created_at)));
        entry.insert("cooked".into(), json!(cooked));
        entry.insert("artifact_ids".into(), json!([]));
        if let Some(agent) = agent {
            entry.insert("agent".into(), json!(agent));
        }
        if let Some(name) = llm_name {
            if !names.contains(&name) {
                names.push(name.clone());
            }
            entry.insert("llm_name".into(), json!(name));
        }
        if let Some(username) = post.username.as_ref().filter(|_| include_usernames) {
            entry.insert("username".into(), json!(username));
        }
        referenced.push(ids);
        mapped.push(entry);
    }
    // Only the topic's own artifacts are published with it.
    let publishable: Vec<i64> = sqlx::query_scalar(
        "SELECT a.id FROM ai_artifacts a JOIN posts p ON p.id = a.post_id \
         WHERE a.id = ANY($1) AND p.topic_id = $2 AND p.deleted_at IS NULL",
    )
    .bind(referenced.concat())
    .bind(topic.id)
    .fetch_all(&mut *conn)
    .await?;
    for (entry, ids) in mapped.iter_mut().zip(&referenced) {
        let mut kept: Vec<i64> = Vec::new();
        for id in ids {
            if publishable.contains(id) && !kept.contains(id) {
                kept.push(*id);
            }
        }
        entry.insert("artifact_ids".into(), json!(kept));
    }
    let llm_name = match names.as_slice() {
        [] => unknown,
        [name] => name.clone(),
        _ => t(i18n, "discourse_ai.multiple_models", &[]),
    };
    Ok(Conversation {
        llm_name,
        title: topic.title.clone(),
        excerpt: excerpt(settings, topic, &posts)?,
        context: mapped.into_iter().map(Value::Object).collect(),
    })
}

/// `SharedAiConversation.excerpt(posts)`
fn excerpt(
    settings: &SiteSettings,
    topic: &Target,
    posts: &[ConversationPost],
) -> Result<String, AppError> {
    let usernames = !settings.get("enable_names")?.truthy()
        || settings.get("prioritize_username_in_ux")?.truthy();
    let plugins = crate::excerpt::Plugins::from_settings(settings)?;
    let mut out = String::new();
    for post in posts {
        let username = post.username.as_deref().unwrap_or_default();
        let name = post
            .name
            .as_deref()
            .filter(|name| !usernames && !crate::ruby::is_blank(name))
            .unwrap_or(username);
        let options = crate::excerpt::Options {
            post_url: Some(format!("/t/{}/{}", topic.id, post.post_number)),
            ..Default::default()
        };
        let text = crate::excerpt::excerpt(&post.cooked, 100, &options, plugins);
        out.push_str(&format!("{name}: {text} "));
        if out.chars().count() > 1000 {
            break;
        }
    }
    Ok(out)
}

/// A row of shared_ai_conversations.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Shared {
    pub id: i64,
    pub user_id: i32,
    pub target_id: i32,
    pub target_type: String,
    pub title: String,
    pub llm_name: String,
    pub context: Value,
    pub share_key: String,
    pub excerpt: String,
    pub created_at: NaiveDateTime,
}

const COLUMNS: &str =
    "id, user_id, target_id, target_type, title, llm_name, context, share_key, excerpt, created_at";

/// A post of a share, as its page shows it.
pub struct SharedPost {
    pub id: i64,
    pub username: String,
    pub created_at: DateTime<chrono::FixedOffset>,
    pub cooked: String,
    pub agent: Option<String>,
    pub llm_name: Option<String>,
}

impl Shared {
    pub async fn by_key(conn: &mut PgConnection, key: &str) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM shared_ai_conversations WHERE share_key = $1"
        ))
        .bind(key)
        .fetch_optional(conn)
        .await
    }

    pub async fn key_of(
        conn: &mut PgConnection,
        topic_id: i32,
    ) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT share_key FROM shared_ai_conversations \
             WHERE target_id = $1 AND target_type = 'Topic'",
        )
        .bind(topic_id)
        .fetch_optional(conn)
        .await
    }

    /// `url`: `Discourse.base_uri` is the base path, so it has no host.
    pub fn url(&self, base_path: &str) -> String {
        format!("{base_path}{PATH}/{}", self.share_key)
    }

    fn posts(&self) -> &[Value] {
        self.context.as_array().map_or(&[], Vec::as_slice)
    }

    /// `publicly_visible?`: its owner could still share the conversation,
    /// and sees every post that was copied.
    pub async fn publicly_visible(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
    ) -> Result<bool, AppError> {
        if self.target_type != "Topic" {
            return Ok(false);
        }
        let Some(topic) = Target::find(&mut *conn, self.target_id).await? else {
            return Ok(false);
        };
        let owner = crate::onebox::guardian_for(&mut *conn, Some(self.user_id)).await?;
        if share_error(&mut *conn, settings, &owner, &topic)
            .await?
            .is_some()
        {
            return Ok(false);
        }
        let ids: Vec<i64> = self
            .posts()
            .iter()
            .filter_map(|post| post["id"].as_i64())
            .collect();
        if ids.is_empty() {
            return Ok(false);
        }
        for id in ids {
            let Ok(id) = i32::try_from(id) else {
                return Ok(false);
            };
            let topic_id: Option<i32> = sqlx::query_scalar(
                "SELECT topic_id FROM posts WHERE id = $1 AND deleted_at IS NULL",
            )
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
            if topic_id != Some(topic.id) {
                return Ok(false);
            }
            let Some(post) = PostCtx::load(&mut *conn, id).await? else {
                return Ok(false);
            };
            let seen = can_see_post(&mut *conn, settings, &owner, &post, topic.id).await?;
            if !seen.is_some_and(|(_, can_see)| can_see) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `populated_context`
    pub async fn populated(&self, conn: &mut PgConnection) -> Result<Vec<SharedPost>, AppError> {
        let ids: Vec<i32> = self
            .posts()
            .iter()
            .filter_map(|post| post["user_id"].as_i64())
            .filter_map(|id| i32::try_from(id).ok())
            .collect();
        let users: std::collections::HashMap<i32, String> =
            sqlx::query_as("SELECT id, username FROM users WHERE id = ANY($1)")
                .bind(ids)
                .fetch_all(conn)
                .await?
                .into_iter()
                .collect();
        let text = |post: &Value, key: &str| post[key].as_str().map(str::to_string);
        self.posts()
            .iter()
            .map(|post| {
                let created_at = post["created_at"].as_str().unwrap_or_default();
                Ok(SharedPost {
                    id: post["id"].as_i64().unwrap_or_default(),
                    username: post["user_id"]
                        .as_i64()
                        .and_then(|id| users.get(&(id as i32)).cloned())
                        .unwrap_or_default(),
                    created_at: DateTime::parse_from_rfc3339(created_at)
                        .map_err(|_| Unsupported("a shared conversation's post without a time"))?,
                    cooked: text(post, "cooked").unwrap_or_default(),
                    agent: text(post, "agent"),
                    llm_name: text(post, "llm_name"),
                })
            })
            .collect()
    }

    /// `to_json`, after success_json.
    pub fn to_json(&self, posts: &[SharedPost]) -> Value {
        let posts: Vec<Value> = posts
            .iter()
            .map(|post| {
                let mut entry = Map::new();
                entry.insert("id".into(), json!(post.id));
                entry.insert("cooked".into(), json!(post.cooked));
                entry.insert("username".into(), json!(post.username));
                entry.insert(
                    "created_at".into(),
                    json!(
                        post.created_at
                            .format("%Y-%m-%dT%H:%M:%S%.3f%:z")
                            .to_string()
                    ),
                );
                if let Some(agent) = &post.agent {
                    entry.insert("agent".into(), json!(agent));
                }
                if let Some(name) = &post.llm_name {
                    entry.insert("llm_name".into(), json!(name));
                }
                Value::Object(entry)
            })
            .collect();
        json!({
            "success": "OK",
            "llm_name": self.llm_name,
            "share_key": self.share_key,
            "title": self.title,
            "posts": posts,
        })
    }

    /// `onebox_title`
    fn onebox_title(&self, i18n: &I18n) -> String {
        let mut agents: Vec<&str> = Vec::new();
        for post in self.posts() {
            if let Some(agent) = post["agent"].as_str()
                && !crate::ruby::is_blank(agent)
                && !agents.contains(&agent)
            {
                agents.push(agent);
            }
        }
        match agents.as_slice() {
            [agent] => t(
                i18n,
                "discourse_ai.share_ai.conversation_with_agent",
                &[("agent_name", agent)],
            ),
            _ => t(i18n, "discourse_ai.share_ai.conversation", &[]),
        }
    }

    /// `formatted_excerpt`
    pub fn formatted_excerpt(&self, i18n: &I18n) -> String {
        t(
            i18n,
            "discourse_ai.share_ai.conversation_excerpt",
            &[
                ("conversation", &self.onebox_title(i18n)),
                ("excerpt", &self.excerpt),
            ],
        )
    }

    /// `onebox`
    pub async fn onebox(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
        i18n: &I18n,
        base_path: &str,
    ) -> Result<String, AppError> {
        let url = self.url(base_path);
        let options = crate::excerpt::Options {
            strip_links: true,
            strip_details: true,
            ..Default::default()
        };
        let plugins = crate::excerpt::Plugins::from_settings(settings)?;
        let mut html = String::new();
        for post in self.populated(conn).await? {
            let text = crate::excerpt::excerpt(&post.cooked, 400, &options, plugins);
            html.push_str(&format!(
                "<p><b>{}</b>: {text}</p>",
                html_escape(&post.username)
            ));
            if html.chars().count() > 1000 {
                html.push_str("<p>...</p>");
                break;
            }
        }
        let read_more = t(i18n, "discourse_ai.share_ai.read_more", &[]);
        Ok(format!(
            "<div>\n  <aside class=\"onebox allowlistedgeneric\" data-onebox-src=\"{url}\">\n  <header class=\"source\">\n    \
             <span class=\"onebox-ai-llm-title\">{}</span>\n    \
             <a href=\"{url}\" target=\"_blank\" rel=\"nofollow ugc noopener\" tabindex=\"-1\">{base_path}</a>\n  </header>\n  \
             <article class=\"onebox-body\">\n  \
             <h3><a href=\"{url}\" rel=\"nofollow ugc noopener\" tabindex=\"-1\">{}</a></h3>\n\
             {html}<a href='{url}'>{read_more}</a>\n</article>\n<div style=\"clear: both\"></div>\n</aside>\n</div>\n",
            html_escape(&self.onebox_title(i18n)),
            html_escape(&self.title),
        ))
    }
}

/// `share_conversation(user, topic)`: its share key, the copy made again
/// when it was shared before; None when there is nothing to share.
pub async fn share(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    urls: &Urls<'_>,
    user_id: i32,
    topic: &Target,
) -> Result<Option<String>, AppError> {
    let data = build(&mut *conn, settings, i18n, urls, topic, false).await?;
    let existing: Option<(i64, String)> = sqlx::query_as(
        "SELECT id, share_key FROM shared_ai_conversations \
         WHERE user_id = $1 AND target_id = $2 AND target_type = 'Topic' FOR UPDATE",
    )
    .bind(user_id)
    .bind(topic.id)
    .fetch_optional(&mut *conn)
    .await?;
    if data.context.is_empty() {
        return Ok(existing.map(|(_, key)| key));
    }
    let context = Value::Array(data.context);
    let (id, key) = match existing {
        Some((id, key)) => {
            sqlx::query(
                "UPDATE shared_ai_conversations \
                 SET llm_name = $2, title = $3, excerpt = $4, context = $5, updated_at = clock_timestamp() \
                 WHERE id = $1 AND (llm_name, title, excerpt, context) IS DISTINCT FROM ($2, $3, $4, $5)",
            )
            .bind(id)
            .bind(&data.llm_name)
            .bind(&data.title)
            .bind(&data.excerpt)
            .bind(&context)
            .execute(&mut *conn)
            .await?;
            (id, key)
        }
        None => {
            let bytes: [u8; 16] = rand::random();
            let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO shared_ai_conversations \
                   (user_id, target_id, target_type, title, llm_name, context, share_key, excerpt, created_at, updated_at) \
                 SELECT $1, $2, 'Topic', $3, $4, $5, $6, $7, now, now FROM clock_timestamp() AS now RETURNING id",
            )
            .bind(user_id)
            .bind(topic.id)
            .bind(&data.title)
            .bind(&data.llm_name)
            .bind(&context)
            .bind(&key)
            .bind(&data.excerpt)
            .fetch_one(&mut *conn)
            .await?;
            (id, key)
        }
    };
    share_artifacts(&mut *conn, settings, topic.id).await?;
    crate::jobs::enqueue(
        conn,
        ADJUST_UPLOAD_SECURITY,
        json!({ "conversation_id": id }),
    )
    .await?;
    Ok(Some(key))
}

/// `share_artifacts(topic)`: the topic's own artifacts its posts show.
async fn share_artifacts(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    topic_id: i32,
) -> Result<(), AppError> {
    if !artifacts_shown(settings)? {
        return Ok(());
    }
    let mut ids: Vec<i64> = Vec::new();
    for post in conversation_posts(&mut *conn, topic_id).await? {
        let dom = parse(&post.cooked);
        let mut nodes = Vec::new();
        artifact_nodes(&dom.document, &mut nodes);
        ids.extend(nodes.iter().map(artifact_id).filter(|id| *id > 0));
    }
    sqlx::query(
        "UPDATE ai_artifacts a \
         SET metadata = COALESCE(a.metadata, '{}') || '{\"public\": true}', updated_at = clock_timestamp() \
         FROM posts p WHERE p.id = a.post_id AND p.deleted_at IS NULL AND p.topic_id = $2 \
           AND a.id = ANY($1) AND a.metadata -> 'public' IS DISTINCT FROM 'true'::jsonb",
    )
    .bind(ids)
    .bind(topic_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// `destroy_conversation(conversation)`: its artifacts are private again.
pub async fn destroy(conn: &mut PgConnection, shared: &Shared) -> Result<(), AppError> {
    sqlx::query("DELETE FROM shared_ai_conversations WHERE id = $1")
        .bind(shared.id)
        .execute(&mut *conn)
        .await?;
    if shared.target_type == "Topic" {
        sqlx::query(
            "UPDATE ai_artifacts SET metadata = jsonb_set(COALESCE(metadata, '{}'), '{public}', 'false') \
             WHERE post_id IN (SELECT p.id FROM posts p JOIN topics t ON t.id = p.topic_id WHERE t.id = $1)",
        )
        .bind(shared.target_id)
        .execute(&mut *conn)
        .await?;
    }
    crate::jobs::enqueue(
        conn,
        ADJUST_UPLOAD_SECURITY,
        json!({ "target_id": shared.target_id, "target_type": shared.target_type }),
    )
    .await?;
    Ok(())
}

/// Where a page of shares ends: `position(row)`.
pub struct Cursor {
    created_at: NaiveDateTime,
    id: i64,
}

/// `parse_cursor(raw)`: None when it is not one of `order`'s.
pub fn parse_cursor(raw: &str, order: &str) -> Option<Cursor> {
    if raw.len() > 512 {
        return None;
    }
    let value: Map<String, Value> = serde_json::from_str(raw).ok()?;
    let id = value.get("id")?.as_i64().filter(|id| *id >= 1)?;
    let created_at = value.get("created_at")?.as_str()?;
    if value.len() != 3 || value.get("order")?.as_str()? != order {
        return None;
    }
    // `\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{6}Z`
    if created_at.len() != 27 {
        return None;
    }
    let created_at = NaiveDateTime::parse_from_str(created_at, "%Y-%m-%dT%H:%M:%S%.6fZ").ok()?;
    Some(Cursor { created_at, id })
}

/// `SharedConversationsQuery#call`: a member's shares, `newest` or
/// `oldest` first. Another's (`published_only`) are those still open to
/// anyone, without their keys.
pub async fn list(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    base_path: &str,
    user_id: i32,
    newest: bool,
    cursor: Option<Cursor>,
    published_only: bool,
) -> Result<Value, AppError> {
    let (operator, direction) = if newest { ("<", "DESC") } else { (">", "ASC") };
    let (time, id) = cursor.map_or((None, None), |c| (Some(c.created_at), Some(c.id)));
    let mut rows: Vec<Shared> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM shared_ai_conversations \
         WHERE user_id = $1 AND target_type = 'Topic' \
           AND ($2::timestamp IS NULL OR (created_at, id) {operator} ($2, $3)) \
         ORDER BY created_at {direction}, id {direction} LIMIT $4"
    ))
    .bind(user_id)
    .bind(time)
    .bind(id)
    .bind(PAGE_SIZE as i64 + 1)
    .fetch_all(&mut *conn)
    .await?;
    let has_more = rows.len() > PAGE_SIZE;
    rows.truncate(PAGE_SIZE);
    let next_cursor = rows.last().filter(|_| has_more).map(|row| {
        json!({
            "order": if newest { "newest" } else { "oldest" },
            "created_at": row.created_at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
            "id": row.id,
        })
    });
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let available = row.publicly_visible(&mut *conn, settings).await?;
        if published_only && !available {
            continue;
        }
        let mut item = Map::new();
        item.insert("id".into(), json!(row.id));
        if !published_only {
            item.insert("share_key".into(), json!(row.share_key));
        }
        item.insert("title".into(), json!(row.title));
        item.insert("url".into(), json!(row.url(base_path)));
        item.insert("created_at".into(), json!(json_time(row.created_at)));
        item.insert("available".into(), json!(available));
        items.push(Value::Object(item));
    }
    Ok(json!({ "items": items, "has_more": has_more, "next_cursor": next_cursor }))
}

/// `Jobs::SharedConversationAdjustUploadSecurity`: secure uploads aren't
/// ported, so there is nothing to change unless the site has some.
pub async fn adjust_upload_security(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let topic_id: Option<i32> = match args["conversation_id"].as_i64() {
        Some(id) => sqlx::query_scalar(
            "SELECT target_id FROM shared_ai_conversations WHERE id = $1 AND target_type = 'Topic'",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?,
        None => args["target_id"]
            .as_i64()
            .filter(|_| args["target_type"] == "Topic")
            .and_then(|id| i32::try_from(id).ok()),
    };
    let Some(topic_id) = topic_id else {
        return Ok(());
    };
    let secure: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM uploads u JOIN posts p ON p.id = u.access_control_post_id \
                        WHERE p.topic_id = $1 AND u.secure)",
    )
    .bind(topic_id)
    .fetch_one(&mut *conn)
    .await?;
    if secure || settings.get("secure_uploads")?.truthy() {
        return Err(Unsupported("secure uploads in a shared conversation").into());
    }
    Ok(())
}

/// `currentUser.can_share_ai_bot_conversations`
pub fn may_share(settings: &SiteSettings, guardian: &Guardian) -> Result<bool, AppError> {
    Ok(guardian.is_authenticated()
        && guardian.in_setting_groups(settings, "ai_bot_public_sharing_allowed_groups")?)
}

/// What static/js/ai-share.js reads: the dialogs' strings, and whether the
/// member may share a conversation publicly. A topic page with the
/// conversations panel has it twice, so it goes by its class.
pub fn dialogs_config(i18n: &I18n, may_share: bool) -> String {
    let strings: Map<String, Value> = [
        "ai_bot.conversation_shared",
        "ai_bot.ai_label",
        "ai_bot.ai_title",
        "ai_bot.share_modal.title",
        "ai_bot.share_modal.copy",
        "ai_bot.share_modal.context",
        "ai_bot.share_modal.share_tip",
        "ai_bot.share_full_topic_modal.title",
        "ai_bot.share_full_topic_modal.share",
        "ai_bot.share_full_topic_modal.update",
        "ai_bot.share_full_topic_modal.delete",
        "ai_artifact.confirm_revoke_conversation_title",
        "ai_artifact.confirm_revoke_conversation_message",
        "ai_artifact.revoke_conversation",
        "ai_artifact.copied",
        "ai_artifact.copy_link",
        "ai_artifact.newest_first",
        "ai_artifact.oldest_first",
        "ai_artifact.retry_loading",
        "shared_ai_conversations.title",
        "shared_ai_conversations.empty",
        "shared_ai_conversations.unavailable",
    ]
    .into_iter()
    .map(|key| {
        let text = i18n
            .t(&format!("js.discourse_ai.{key}"))
            .unwrap_or(key)
            .to_string();
        (key.to_string(), json!(text))
    })
    .collect();
    format!(
        "<script type=\"application/json\" class=\"ai-share-config\">{}</script>",
        json!({ "may_share": may_share, "strings": strings })
            .to_string()
            .replace('<', "\\u003c")
    )
}
