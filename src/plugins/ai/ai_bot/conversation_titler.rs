//! `DiscourseAi::AiBot::ConversationTitler`
//! (lib/ai_bot/conversation_titler.rb): the title a model gives a
//! conversation once its first post is answered.

use serde_json::json;
use sqlx::PgConnection;

use super::playground::historical_bot_user_ids;
use crate::flags::truncate_at_space;
use crate::guardian::Guardian;
use crate::plugins::ai::completions::history_snapshot::Source;
use crate::plugins::ai::completions::prompt::{Message, MessageType, Prompt};
use crate::plugins::ai::completions::prompt_messages_builder::{PostOptions, messages_from_post};
use crate::plugins::ai::completions::{Cx, GenerateOptions, Llm};
use crate::plugins::ai::llm_model::LlmModel;
use crate::posting::{Ctx, revise_topic};
use crate::session::current::SessionUser;
use crate::{AppError, AppState, Unsupported};

const FALLBACK_TITLE_LENGTH: usize = 80;
const MAX_POSTS: i64 = 5;

/// `TITLE_CHANNEL`: the titles of a member's conversations, for the list of
/// them.
pub const TITLES_CHANNEL: &str = "/discourse-ai/ai-bot/topic-titles";

const SYSTEM_PROMPT: &str = "You are titlebot. Given a conversation, you will suggest a title.

- You will never respond with anything but the suggested title.
- You will always match the conversation language in your title suggestion.
- Title will capture the essence of the conversation.";

pub struct ConversationTitler<'a> {
    pub state: &'a AppState,
    pub ctx: &'a Ctx<'a>,
    pub model: &'a LlmModel,
    pub speaker: &'a SessionUser,
    /// `user:`, whom the completion is counted against.
    pub user_id: Option<i32>,
    pub vision: bool,
    /// Leaves a topic alone whose title is no longer this one.
    pub expected_title: Option<&'a str>,
}

impl ConversationTitler<'_> {
    /// `call`, after the reply: a failure is only logged, as Rails rescues
    /// it.
    pub async fn title(&self, reply_id: i32) {
        if let Err(error) = Box::pin(self.call(reply_id)).await {
            tracing::warn!(%error, reply_id, "Discourse AI: Unable to generate title");
        }
    }

    async fn call(&self, reply_id: i32) -> Result<(), AppError> {
        let settings = self.ctx.settings;
        let mut conn = self.state.pool.acquire().await?;
        let source = Source::load(&mut conn, reply_id.into()).await?;
        let mut title = self.generate(&mut conn, &source, reply_id).await?;
        if crate::ruby::is_blank(&title) {
            let cooked: String = sqlx::query_scalar(
                "SELECT cooked FROM posts WHERE topic_id = $1 AND post_number = 1 \
                 AND deleted_at IS NULL",
            )
            .bind(source.topic_id)
            .fetch_one(&mut *conn)
            .await?;
            let options = crate::excerpt::Options {
                strip_links: true,
                text_entities: true,
                ..crate::excerpt::Options::default()
            };
            let plugins = crate::excerpt::Plugins::from_settings(settings)?;
            title = crate::excerpt::excerpt(&cooked, FALLBACK_TITLE_LENGTH, &options, plugins);
        }
        if crate::ruby::is_blank(&title) {
            return Ok(());
        }
        if let Some(expected) = self.expected_title {
            let current: Option<String> =
                sqlx::query_scalar("SELECT title FROM topics WHERE id = $1")
                    .bind(source.topic_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            if current.as_deref() != Some(expected) {
                return Ok(());
            }
        }
        let longest = settings.get("max_topic_title_length")?.to_i().max(0) as usize;
        let fields = revise_topic::TopicFields {
            title: Some(truncate_at_space(&title, longest)),
            ..revise_topic::TopicFields::default()
        };
        let editor = Guardian::for_user(&mut conn, self.speaker).await?;
        drop(conn);
        let opts = revise_topic::Opts {
            bypass_rate_limiter: true,
            ..revise_topic::Opts::default()
        };
        let pool = &self.state.pool;
        let revised =
            revise_topic::revise(pool, self.ctx, &editor, source.topic_id, &fields, opts).await?;
        if matches!(revised, revise_topic::Outcome::Revised) {
            self.publish(source.topic_id).await?;
        }
        Ok(())
    }

    async fn generate(
        &self,
        conn: &mut PgConnection,
        source: &Source,
        reply_id: i32,
    ) -> Result<String, AppError> {
        let state = self.state;
        let cx = Cx {
            pool: &state.pool,
            config: &state.config,
            settings: self.ctx.settings,
            i18n: &state.i18n,
        };
        let conversation = self.conversation(&cx, conn, source, reply_id).await?;
        let instruction = format!(
            "Given the following conversation:\n\n{{{{{{\n{conversation}\n}}}}}}\n\n\
             Reply only with a title that is 7 words or less."
        );
        let mut prompt = Prompt::new(
            Some(SYSTEM_PROMPT),
            vec![Message::new(MessageType::User, instruction)],
        );
        prompt.topic_id = Some(source.topic_id.into());
        let options = GenerateOptions {
            user_id: self.user_id.map(i64::from),
            feature_name: Some("bot_title"),
            ..GenerateOptions::default()
        };
        let llm = Llm::proxy(self.model, state.config.rails_env)
            .ok_or(Unsupported("a title from a model no endpoint takes"))?;
        let answer = llm.generate(&cx, &prompt, &options, None).await??;
        Ok(clean(&answer.text()))
    }

    /// `conversation`: what was said, without the tool calls. An upload is
    /// left out, where Rails writes its id.
    async fn conversation(
        &self,
        cx: &Cx<'_>,
        conn: &mut PgConnection,
        source: &Source,
        reply_id: i32,
    ) -> Result<String, AppError> {
        let mut ids = historical_bot_user_ids(&mut *conn, None).await?;
        ids.push(self.speaker.id);
        let usernames: Vec<String> =
            sqlx::query_scalar("SELECT username FROM users WHERE id = ANY($1) ORDER BY id")
                .bind(&ids)
                .fetch_all(&mut *conn)
                .await?;
        let author: Option<i32> = sqlx::query_scalar("SELECT user_id FROM posts WHERE id = $1")
            .bind(reply_id)
            .fetch_one(&mut *conn)
            .await?;
        let guardian = match author {
            Some(id) => match SessionUser::load(&mut *conn, id).await? {
                Some(user) => Guardian::for_user(&mut *conn, &user).await?,
                None => Guardian::anonymous(),
            },
            None => Guardian::anonymous(),
        };
        let attachment_types = &self.model.allowed_attachment_types;
        let read = PostOptions {
            style: None,
            max_posts: MAX_POSTS,
            bot_usernames: &usernames,
            images: self.vision,
            documents: !attachment_types.is_empty(),
            attachment_types,
        };
        let messages = messages_from_post(cx, conn, source, &guardian, &read, None).await?;
        let mut said = String::new();
        for message in &messages {
            let who = match message.kind {
                MessageType::User => "User",
                MessageType::Model => "Model",
                _ => continue,
            };
            said.push_str(&format!("{who} said:\n{}\n\n", message.content.text()));
        }
        Ok(said)
    }

    async fn publish(&self, topic_id: i32) -> Result<(), AppError> {
        let mut conn = self.state.pool.acquire().await?;
        let title: String = sqlx::query_scalar("SELECT title FROM topics WHERE id = $1")
            .bind(topic_id)
            .fetch_one(&mut *conn)
            .await?;
        let users: Vec<i32> = sqlx::query_scalar(
            "SELECT user_id FROM topic_allowed_users WHERE topic_id = $1 ORDER BY id",
        )
        .bind(topic_id)
        .fetch_all(&mut *conn)
        .await?;
        let tags: Vec<String> = users.iter().map(|id| format!("user:{id}")).collect();
        let bus = &self.state.bus;
        let channel = format!("/discourse-ai/ai-bot/topic/{topic_id}");
        bus.publish(&mut conn, &channel, &json!({ "title": title }), Some(&tags))
            .await?;
        let told = json!({ "title": title, "topic_id": topic_id });
        bus.publish(&mut conn, TITLES_CHANNEL, &told, Some(&tags))
            .await?;
        Ok(())
    }
}

/// The answer's last line, without the quotes around it.
fn clean(answer: &str) -> String {
    let line = answer.trim().lines().last().unwrap_or("");
    let line = line.strip_prefix('"').unwrap_or(line);
    line.strip_suffix('"').unwrap_or(line).to_string()
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn the_last_line_is_the_title() {
        assert_eq!(
            clean("Sure:\n\"A chat about \"rain\"\"\n"),
            "A chat about \"rain\""
        );
        assert_eq!(clean("  Plain  "), "Plain");
        assert_eq!(clean(" \n"), "");
    }
}
