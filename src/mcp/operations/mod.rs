//! What core's MCP tools do (lib/discourse_mcp/tools/), as the AI bot's
//! tools of the same names run them. Ported so far: the topic, group,
//! tag group and user readers. The MCP server itself is ROADMAP 202f.

pub mod arguments;
pub mod groups;
pub mod tag_groups;
pub mod topics;
pub mod users;

use chrono::NaiveDateTime;
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::AppError;
use crate::config::Config;
use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::site_settings::SiteSettings;

/// Who reads, and from what site.
pub struct Reader<'a> {
    pub conn: &'a mut PgConnection,
    pub config: &'a Config,
    pub settings: &'a SiteSettings,
    pub i18n: &'a I18n,
    pub guardian: &'a Guardian,
}

pub enum OperationError {
    /// `DiscourseMcp::ToolError`: said to who called it.
    Tool(String),
    /// `Discourse::InvalidAccess`
    InvalidAccess,
    App(AppError),
}

impl<E: Into<AppError>> From<E> for OperationError {
    fn from(e: E) -> Self {
        OperationError::App(e.into())
    }
}

pub type Outcome = Result<Value, OperationError>;

impl Reader<'_> {
    /// `ToolError` with core's text under `mcp.errors`.
    fn refuse(&self, key: &str) -> OperationError {
        let key = format!("mcp.errors.{key}");
        OperationError::Tool(self.i18n.t(&key).unwrap_or(&key).to_string())
    }
}

/// `time.iso8601`
fn iso8601(at: NaiveDateTime) -> Value {
    json!(at.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// `ToolHelpers.evidence_post_json(post, excerpt:)`, of the columns
/// `EVIDENCE_COLUMNS` reads.
#[derive(sqlx::FromRow)]
struct Evidence {
    id: i32,
    topic_id: i32,
    post_number: i32,
    post_type: i32,
    user_id: Option<i32>,
    username: Option<String>,
    name: Option<String>,
    admin: Option<bool>,
    moderator: Option<bool>,
    created_at: NaiveDateTime,
    updated_at: NaiveDateTime,
    cooked: String,
    reply_to_post_number: Option<i32>,
    reply_count: i32,
    like_count: i32,
    category_id: Option<i32>,
    topic_slug: Option<String>,
    topic_title: Option<String>,
    hidden: bool,
    deleted_at: Option<NaiveDateTime>,
}

const EVIDENCE_COLUMNS: &str = "posts.id, posts.topic_id, posts.post_number, posts.post_type, \
    posts.user_id, users.username, users.name, users.admin, users.moderator, posts.created_at, \
    posts.updated_at, posts.cooked, posts.reply_to_post_number, posts.reply_count, \
    posts.like_count, topics.category_id, topics.slug AS topic_slug, topics.title AS topic_title, \
    posts.hidden, posts.deleted_at";

impl Evidence {
    fn json(&self, settings: &SiteSettings) -> Result<Value, AppError> {
        let slug = match (&self.topic_slug, &self.topic_title) {
            (_, None) => None,
            (Some(slug), _) if !slug.is_empty() => Some(slug.clone()),
            (_, Some(title)) => Some(crate::routes::slugs::slug_for(settings, title)?),
        };
        let names = settings.get("enable_names")?.truthy();
        let staff = self.admin.zip(self.moderator).map(|(a, m)| a || m);
        Ok(json!({
            "id": self.id,
            "topic_id": self.topic_id,
            "post_number": self.post_number,
            "post_type": self.post_type,
            "username": self.username,
            "user_id": self.user_id,
            "name": self.name.as_ref().filter(|_| names),
            "created_at": iso8601(self.created_at),
            "updated_at": iso8601(self.updated_at),
            "excerpt": self.excerpt(settings)?,
            "reply_to_post_number": self.reply_to_post_number,
            "reply_count": self.reply_count,
            "like_count": self.like_count,
            "category_id": self.category_id,
            "topic_slug": slug,
            "topic_title": self.topic_title,
            "staff": staff,
            "moderator": self.moderator,
            "admin": self.admin,
            "hidden": self.hidden,
            "deleted_at": self.deleted_at.map(iso8601),
        }))
    }

    /// `ToolHelpers.post_excerpt(post, guardian)`
    fn excerpt(&self, settings: &SiteSettings) -> Result<String, AppError> {
        let most = settings.get("post_excerpt_maxlength")?.to_i().max(0) as usize;
        let options = crate::excerpt::Options {
            post_url: Some(format!("/t/{}/{}", self.topic_id, self.post_number)),
            ..Default::default()
        };
        let plugins = crate::excerpt::Plugins::from_settings(settings)?;
        Ok(crate::excerpt::excerpt(
            &self.cooked,
            most,
            &options,
            plugins,
        ))
    }
}

fn evidence_json(posts: &[Evidence], settings: &SiteSettings) -> Result<Vec<Value>, AppError> {
    posts.iter().map(|post| post.json(settings)).collect()
}
