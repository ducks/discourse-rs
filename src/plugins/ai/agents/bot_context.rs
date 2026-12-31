//! `DiscourseAi::Agents::BotContext` (lib/agents/bot_context.rb): what an
//! agent answers about and for whom. Approvals and subagents come with
//! the tools (ROADMAP 202b6), MCP sessions with 202f.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;

use super::runtime::RuntimeTool;
use super::tool_discovery::ToolDiscovery;
use crate::AppError;
use crate::guardian::Guardian;
use crate::plugins::ai::completions::cancel_manager::CancelManager;
use crate::plugins::ai::completions::execution_context::ExecutionContext;
use crate::plugins::ai::completions::prompt::Message;
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;

/// What the tools read of the forum as a user, which the reply's history is
/// to be marked with (`HistorySnapshot#record_forum_reads`).
#[derive(Debug, Clone, Default)]
pub struct ForumReads {
    pub reader: Option<i64>,
    pub tags: BTreeSet<i64>,
    pub pm_topics: BTreeSet<i64>,
    pub categories: BTreeSet<i64>,
}

#[derive(Debug, Clone)]
pub struct BotContext {
    pub messages: Vec<Message>,
    pub topic_id: Option<i64>,
    pub post_id: Option<i64>,
    pub channel_id: Option<i64>,
    pub private_message: bool,
    pub user: Option<SessionUser>,
    /// Who reads for the agent, when it is not the user themself.
    pub guardian: Option<Guardian>,
    pub custom_instructions: Option<String>,
    /// The usernames in a personal message.
    pub participants: Option<String>,
    pub site_url: Option<String>,
    pub site_title: Option<String>,
    pub site_description: Option<String>,
    pub time: DateTime<Utc>,
    pub resource_url: Option<String>,
    pub inferred_concepts: String,
    pub user_language: Option<String>,
    pub temporal_context: Option<String>,
    pub format_dates: bool,
    pub feature_name: String,
    pub feature_context: Option<Value>,
    /// The site's own tools may run.
    pub server_owned_tools: bool,
    pub allow_tool_discovery: bool,
    pub tool_discovery: Option<ToolDiscovery>,
    /// The tools the model was last given, and the model.
    pub runtime_tools: Vec<RuntimeTool>,
    pub runtime_tools_llm_model_id: Option<i64>,
    /// `authorized_image_upload_ids`: the images named to a model that
    /// cannot see them, which it may ask about.
    pub image_upload_ids: BTreeSet<i64>,
    /// Whether the reply leaves thinking out; None when nobody said.
    pub skip_show_thinking: Option<bool>,
    /// The answer is not to be in the agent's `response_format`.
    pub bypass_response_format: bool,
    pub cancel: CancelManager,
    pub execution_context: Option<Arc<ExecutionContext>>,
    pub turn_token_budget: Option<i64>,
    /// The user's turns in the conversation, those not in `messages` too.
    pub user_turn_count: Option<i64>,
    /// `messages`' last ones, that are the current request.
    pub protected_message_count: Option<usize>,
    pub completion_limit_reached: bool,
    /// The forced tools the model was already told to call.
    pub chosen_tools: Vec<String>,
    pub tool_invocations: HashMap<String, i64>,
    pub forum_reads: ForumReads,
    /// The reply is a whisper.
    pub whisper_reply: bool,
}

impl Default for BotContext {
    fn default() -> BotContext {
        BotContext {
            messages: Vec::new(),
            topic_id: None,
            post_id: None,
            channel_id: None,
            private_message: false,
            user: None,
            guardian: None,
            custom_instructions: None,
            participants: None,
            site_url: None,
            site_title: None,
            site_description: None,
            time: crate::clock::now(),
            resource_url: None,
            // `[].to_s`
            inferred_concepts: "[]".into(),
            user_language: None,
            temporal_context: None,
            format_dates: false,
            feature_name: "bot".into(),
            feature_context: None,
            server_owned_tools: true,
            allow_tool_discovery: false,
            tool_discovery: None,
            runtime_tools: Vec::new(),
            runtime_tools_llm_model_id: None,
            image_upload_ids: BTreeSet::new(),
            skip_show_thinking: None,
            bypass_response_format: false,
            cancel: CancelManager::default(),
            execution_context: None,
            turn_token_budget: None,
            user_turn_count: None,
            protected_message_count: None,
            completion_limit_reached: false,
            chosen_tools: Vec::new(),
            tool_invocations: HashMap::new(),
            forum_reads: ForumReads::default(),
            whisper_reply: false,
        }
    }
}

impl BotContext {
    /// `BotContext.new(post:)`: about the post's topic, for its author
    /// unless another user is given after.
    pub async fn for_post(conn: &mut PgConnection, post_id: i64) -> Result<BotContext, AppError> {
        let (topic_id, user_id, private): (i32, Option<i32>, bool) = sqlx::query_as(
            "SELECT p.topic_id, p.user_id, t.archetype = 'private_message' \
             FROM posts p JOIN topics t ON t.id = p.topic_id WHERE p.id = $1",
        )
        .bind(post_id)
        .fetch_one(&mut *conn)
        .await?;
        let mut context = BotContext {
            post_id: Some(post_id),
            ..BotContext::for_topic_row(conn, topic_id, private).await?
        };
        if let Some(id) = user_id {
            context.user = SessionUser::load(conn, id).await?;
        }
        Ok(context)
    }

    async fn for_topic_row(
        conn: &mut PgConnection,
        topic_id: i32,
        private_message: bool,
    ) -> Result<BotContext, AppError> {
        let participants = if private_message {
            let names: Vec<String> = sqlx::query_scalar(
                "SELECT u.username FROM topic_allowed_users a JOIN users u ON u.id = a.user_id \
                 WHERE a.topic_id = $1 ORDER BY a.id",
            )
            .bind(topic_id)
            .fetch_all(conn)
            .await?;
            Some(names.join(", "))
        } else {
            None
        };
        Ok(BotContext {
            topic_id: Some(topic_id.into()),
            private_message,
            participants,
            ..BotContext::default()
        })
    }

    /// `reserve_tool_invocation(name, limit:)`
    pub fn reserve_tool_invocation(&mut self, name: &str, limit: i64) -> bool {
        let count = self.tool_invocations.entry(name.to_string()).or_default();
        if *count >= limit {
            return false;
        }
        *count += 1;
        true
    }

    pub fn tool_invocations(&self, name: &str) -> i64 {
        self.tool_invocations.get(name).copied().unwrap_or(0)
    }

    /// `image_guardian`
    pub async fn image_guardian(&self, conn: &mut PgConnection) -> Result<Guardian, AppError> {
        match (&self.guardian, &self.user) {
            (Some(g), _) => Ok(g.clone()),
            (None, Some(user)) => Ok(Guardian::for_user(conn, user).await?),
            (None, None) => Ok(Guardian::anonymous()),
        }
    }

    /// `lookup_template_param(key)`: what `{key}` in a prompt stands for,
    /// None for what is not known, which is left as it is.
    pub async fn template_param(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
        base_url: &str,
        key: &str,
    ) -> Result<Option<String>, AppError> {
        let setting = |own: &Option<String>, name: &str| -> Result<Option<String>, AppError> {
            Ok(match own {
                Some(value) => Some(value.clone()),
                None => Some(settings.get(name)?.to_s()),
            })
        };
        Ok(match key {
            "date" => Some(self.time.format("%B %d, %Y").to_string()),
            "time" => Some(self.time.format("%Y-%m-%d %H:%M:%S UTC").to_string()),
            "site_url" => Some(self.site_url.clone().unwrap_or_else(|| base_url.into())),
            "site_title" => setting(&self.site_title, "title")?,
            "site_description" => setting(&self.site_description, "site_description")?,
            "participants" => self.participants.clone(),
            "username" => self.user.as_ref().map(|u| u.username.clone()),
            "resource_url" => self.resource_url.clone(),
            "inferred_concepts" => Some(self.inferred_concepts.clone()),
            "user_language" => self.user_language.clone(),
            "temporal_context" => self.temporal_context.clone(),
            "top_categories" => {
                let names: Vec<String> = sqlx::query_scalar(
                    "SELECT name FROM categories WHERE NOT read_restricted \
                     ORDER BY posts_year DESC LIMIT 10",
                )
                .fetch_all(conn)
                .await?;
                Some(names.join(", "))
            }
            _ => None,
        })
    }
}
