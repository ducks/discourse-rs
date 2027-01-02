//! `DiscourseAi::AiBot::Playground` (lib/ai_bot/playground.rb): an agent's
//! reply as a post, streamed to those reading a message while it is
//! written, and what stands in its place when it fails.
//!
//! Replies in chat are ROADMAP 202b7's.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use tokio::sync::mpsc::UnboundedSender;

use super::conversation_titler::ConversationTitler;
use super::reply_lock::ReplyLock;
use super::{
    POST_AI_AGENT_AUTHORIZATION_USER_ID_FIELD, POST_AI_AGENT_ID_FIELD, POST_AI_LLM_MODEL_ID_FIELD,
    POST_AI_LLM_NAME_FIELD,
};
use crate::guardian::Guardian;
use crate::owned_schema::{cached_del, cached_get, cached_setex};
use crate::plugins::ai::agents::bot::{Bot, Tools, Update};
use crate::plugins::ai::agents::bot_context::BotContext;
use crate::plugins::ai::agents::runtime::Agent;
use crate::plugins::ai::completions::cancel_manager::CancelManager;
use crate::plugins::ai::completions::context_preparation::ContextError;
use crate::plugins::ai::completions::history_snapshot::{Entry, HistorySnapshot, Source, at, put};
use crate::plugins::ai::completions::prompt::Message;
use crate::plugins::ai::completions::prompt_messages_builder::{
    MAX_CONTEXT_MESSAGES, PostOptions, messages_from_post,
};
use crate::plugins::ai::completions::{Cx, GenerateOptions};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::quotas::CreditLimitExceeded;
use crate::plugins::ai::{HISTORICAL_AI_USER_CUSTOM_FIELD, t};
use crate::posting::create::{self, NewPost};
use crate::posting::{Ctx, post_types, revise};
use crate::pretty_text::{self, MarkdownOptions};
use crate::session::current::SessionUser;
use crate::{AppError, AppState};

/// `MAX_STREAM_DELAY_SECONDS`
const MAX_STREAM_DELAY_SECONDS: i64 = 600;
const STREAM_EVERY: Duration = Duration::from_millis(500);
const LOOK_FOR_CANCEL_EVERY: Duration = Duration::from_millis(200);

/// The channel a topic's replies are streamed on, without a slash first as
/// Rails has it.
pub fn reply_channel(topic_id: i32) -> String {
    format!("discourse-ai/ai-bot/topic/{topic_id}")
}

/// The key a streamed reply goes on for as long as it is there.
pub fn cancel_key(post_id: i32) -> String {
    format!("gpt_cancel:{post_id}")
}

/// What Rails raises where the port has no error of its own.
#[derive(Debug)]
pub struct BotReplyError(pub String);

impl std::fmt::Display for BotReplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "discourse-ai: {}", self.0)
    }
}

impl std::error::Error for BotReplyError {}

/// `EntryPoint.historical_bot_user_ids(topic:)`: those who speak, or once
/// spoke, for an agent or a model.
pub async fn historical_bot_user_ids(
    conn: &mut PgConnection,
    topic_id: Option<i32>,
) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT user_id FROM ai_agents WHERE user_id IS NOT NULL \
         UNION SELECT user_id FROM llm_models WHERE user_id IS NOT NULL \
         UNION SELECT user_id FROM user_custom_fields WHERE name = $1 \
         UNION SELECT p.user_id FROM posts p JOIN post_custom_fields f ON f.post_id = p.id \
           WHERE p.topic_id = $2 AND p.deleted_at IS NULL AND p.user_id <= 0 \
             AND f.name IN ($3, $4, $5)",
    )
    .bind(HISTORICAL_AI_USER_CUSTOM_FIELD)
    .bind(topic_id)
    .bind(POST_AI_AGENT_ID_FIELD)
    .bind(POST_AI_LLM_MODEL_ID_FIELD)
    .bind(POST_AI_LLM_NAME_FIELD)
    .fetch_all(conn)
    .await
}

/// `EntryPoint.ai_response?(post)`
pub async fn ai_response(conn: &mut PgConnection, post_id: i32) -> Result<bool, sqlx::Error> {
    let post: Option<(i32, Option<i32>)> =
        sqlx::query_as("SELECT topic_id, user_id FROM posts WHERE id = $1 AND deleted_at IS NULL")
            .bind(post_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((topic_id, Some(user_id))) = post else {
        return Ok(false);
    };
    // The topic's own posts by a bot with the fields are among them.
    Ok(historical_bot_user_ids(conn, Some(topic_id))
        .await?
        .contains(&user_id))
}

/// `reply_to`'s options.
pub struct ReplyOptions<'a> {
    pub existing_reply_post_id: Option<i32>,
    pub authorization_user_id: Option<i32>,
    /// `visibility_user:`, whom the conversation is read as.
    pub visibility_user: &'a SessionUser,
    /// Whom the agent answers, when not who the conversation is read as.
    pub attributed_user: Option<&'a SessionUser>,
    pub custom_instructions: Option<String>,
    /// Turns after the conversation's.
    pub additional_messages: Vec<Message>,
    /// `append_to_existing_reply:`, what is written goes after what the
    /// existing post says.
    pub append: bool,
    /// Whether the speaker joins the message when not in it.
    pub add_user_to_pm: bool,
    pub auto_title: bool,
    /// The block: the answer's text as it comes, without the thinking.
    pub partials: Option<UnboundedSender<String>>,
}

impl ReplyOptions<'_> {
    /// One who no longer listens does not stop the reply.
    fn tell(&self, partial: &str) {
        if let Some(partials) = &self.partials {
            let _ = partials.send(partial.to_string());
        }
    }
}

pub struct Playground<'a> {
    pub state: &'a AppState,
    pub ctx: &'a Ctx<'a>,
    pub agent: &'a Agent,
    pub model: &'a LlmModel,
    pub speaker: &'a SessionUser,
    pub tools: &'a dyn Tools,
}

#[derive(Clone, sqlx::FromRow)]
struct ReplyPost {
    id: i32,
    post_number: i32,
    topic_id: i32,
    user_id: Option<i32>,
    raw: String,
    cooked: String,
}

impl ReplyPost {
    async fn find(conn: &mut PgConnection, id: i32) -> Result<Option<ReplyPost>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, post_number, topic_id, user_id, raw, cooked FROM posts \
             WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(id)
        .fetch_optional(conn)
        .await
    }
}

/// The reply's text as it comes.
#[derive(Default)]
struct Written {
    reply: String,
    thinking: bool,
    /// What a reader is to see next, with what is under way.
    shown: Option<String>,
}

type Shared = Arc<Mutex<Written>>;

fn lock(written: &Shared) -> MutexGuard<'_, Written> {
    written.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Written {
    fn add(&mut self, update: Update, skip_thinking: bool, thinking_title: &str) {
        let (partial, placeholder, answer) = match update {
            Update::Text(text) | Update::CustomRaw(text) => (text, String::new(), true),
            Update::Structured(output) => {
                let output = output.lock();
                if !output.finished() {
                    return;
                }
                (output.raw().to_string(), String::new(), true)
            }
            _ if skip_thinking => return,
            Update::Thinking(text) => (text, String::new(), false),
            Update::ThinkingPlaceholder(text) | Update::PartialInvoke(text) => {
                (String::new(), text, false)
            }
        };
        let blank = crate::ruby::is_blank(&partial) && crate::ruby::is_blank(&placeholder);
        if !skip_thinking && !blank {
            if !self.thinking && !answer {
                if !crate::ruby::is_blank(&self.reply) && !self.reply.ends_with('\n') {
                    self.reply.push_str("\n\n");
                }
                self.reply.push_str(&format!(
                    "<details class='ai-thinking'><summary>{thinking_title}</summary>\n\n"
                ));
                self.thinking = true;
            } else if self.thinking && answer {
                if !self.reply.ends_with('\n') {
                    self.reply.push('\n');
                }
                self.reply.push_str("</details>\n\n");
                self.thinking = false;
            }
        }
        // Only thinking that is done is given as a partial.
        if !answer
            && self.thinking
            && !crate::ruby::is_blank(&partial)
            && !self.reply.ends_with('\n')
        {
            self.reply.push_str("\n\n");
        }
        self.reply.push_str(&partial);
        let mut shown = self.reply.clone();
        if !crate::ruby::is_blank(&placeholder) {
            shown.push_str("\n\n");
            shown.push_str(&placeholder);
        }
        self.shown = Some(shown);
    }

    /// `"#{reply}#{started_thinking ? "\n\n</details>" : ""}\n\n#{message}"`,
    /// after what the post said before when nothing new was written.
    fn failed_with(&self, message: &str, original: Option<&str>) -> String {
        let reply = match original {
            Some(original) if crate::ruby::is_blank(&self.reply) => original,
            _ => &self.reply,
        };
        let close = if self.thinking { "\n\n</details>" } else { "" };
        format!("{reply}{close}\n\n{message}")
    }
}

/// PostStreamer and the cancel manager's monitor, for one reply.
struct Stream {
    task: tokio::task::JoinHandle<()>,
    done: Arc<tokio::sync::Notify>,
}

impl Stream {
    /// Stops it, once what it is doing is done.
    async fn finish(self) {
        self.done.notify_one();
        if let Err(error) = self.task.await {
            tracing::error!(%error, "an AI reply's stream ended badly");
        }
    }
}

/// `publish_update(bot_reply_post, payload:)`
async fn publish_update(
    state: &AppState,
    post: &ReplyPost,
    payload: Map<String, Value>,
) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let users: Vec<i32> = sqlx::query_scalar(
        "SELECT user_id FROM topic_allowed_users WHERE topic_id = $1 \
           AND EXISTS (SELECT 1 FROM topics WHERE id = $1 AND deleted_at IS NULL) ORDER BY user_id",
    )
    .bind(post.topic_id)
    .fetch_all(&mut *conn)
    .await?;
    let groups: Vec<i32> = sqlx::query_scalar(
        "SELECT group_id FROM topic_allowed_groups WHERE topic_id = $1 \
           AND EXISTS (SELECT 1 FROM topics WHERE id = $1 AND deleted_at IS NULL) ORDER BY group_id",
    )
    .bind(post.topic_id)
    .fetch_all(&mut *conn)
    .await?;
    if users.is_empty() && groups.is_empty() {
        return Ok(());
    }
    let mut message = Map::new();
    message.insert("post_id".into(), json!(post.id));
    message.insert("post_number".into(), json!(post.post_number));
    message.extend(payload);
    let tags: Vec<String> = users
        .into_iter()
        .map(crate::bus::user_tag)
        .chain(groups.into_iter().map(crate::bus::group_tag))
        .collect();
    let channel = reply_channel(post.topic_id);
    state
        .bus
        .publish(&mut conn, &channel, &Value::Object(message), Some(&tags))
        .await?;
    Ok(())
}

fn payload(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// `publish_final_update(reply_post)`: the cooked post, then a message with
/// nothing in it, as readers start from the one before the last.
async fn publish_final_update(state: &AppState, post: &ReplyPost) -> Result<(), AppError> {
    let last = json!({ "cooked": post.cooked, "done": true });
    publish_update(state, post, payload(last)).await?;
    publish_update(state, post, payload(json!({ "noop": true }))).await
}

/// `PrettyText.cook(reply)`
pub async fn cook(state: &AppState, raw: &str) -> Result<String, AppError> {
    let host = pretty_text::Host::from_state(state);
    Ok(pretty_text::cook(&host, raw, &MarkdownOptions::default()).await?)
}

/// Shows readers the reply every half a second, and stops it when its key
/// is gone, keeping what was written.
fn stream(state: AppState, post: ReplyPost, written: Shared, cancel: CancelManager) -> Stream {
    let done = Arc::new(tokio::sync::Notify::new());
    let ended = Arc::clone(&done);
    let task = tokio::spawn(async move {
        let key = cancel_key(post.id);
        let mut show = tokio::time::interval(STREAM_EVERY);
        let mut look = tokio::time::interval(LOOK_FOR_CANCEL_EVERY);
        loop {
            let ran = tokio::select! {
                biased;
                () = ended.notified() => return,
                _ = look.tick(), if !cancel.cancelled() => {
                    stop_when_asked(&state, &post, &written, &cancel, &key).await
                }
                _ = show.tick() => {
                    let shown = lock(&written).shown.take();
                    match shown {
                        Some(raw) => show_reply(&state, &post, &key, raw).await,
                        None => Ok(()),
                    }
                }
            };
            if let Err(error) = ran {
                tracing::warn!(post_id = post.id, %error, "streaming an AI reply");
            }
        }
    });
    Stream { task, done }
}

async fn show_reply(
    state: &AppState,
    post: &ReplyPost,
    key: &str,
    raw: String,
) -> Result<(), AppError> {
    // EXPIRE: a key already gone stays gone.
    sqlx::query(
        "UPDATE discourse_rs.cached_values \
         SET expires_at = clock_timestamp() + make_interval(secs => $2) \
         WHERE key = $1 AND expires_at > clock_timestamp()",
    )
    .bind(key)
    .bind(MAX_STREAM_DELAY_SECONDS as f64)
    .execute(&state.pool)
    .await?;
    publish_update(state, post, payload(json!({ "raw": raw }))).await
}

async fn stop_when_asked(
    state: &AppState,
    post: &ReplyPost,
    written: &Shared,
    cancel: &CancelManager,
    key: &str,
) -> Result<(), AppError> {
    let going = cached_get(&mut *state.pool.acquire().await?, key).await?;
    if going.is_some() {
        return Ok(());
    }
    cancel.cancel();
    let reply = lock(written).reply.clone();
    let cooked = cook(state, &reply).await?;
    sqlx::query(
        "UPDATE posts SET raw = $2, cooked = $3, updated_at = clock_timestamp() WHERE id = $1",
    )
    .bind(post.id)
    .bind(&reply)
    .bind(&cooked)
    .execute(&state.pool)
    .await?;
    Ok(())
}

impl Playground<'_> {
    /// `reply_to(post)`: the reply's post, None when there is none to show.
    pub async fn reply_to(
        &self,
        post_id: i32,
        options: &ReplyOptions<'_>,
    ) -> Result<Option<i32>, AppError> {
        let pool = &self.state.pool;
        let topic_id: i32 = sqlx::query_scalar("SELECT topic_id FROM posts WHERE id = $1")
            .bind(post_id)
            .fetch_one(pool)
            .await?;
        let key = format!("discourse_ai:reply:topic:{topic_id}");
        let held = ReplyLock::acquire(pool, key).await?;
        let replied = Box::pin(self.reply_unlocked(post_id, options)).await;
        held.release().await?;
        replied
    }

    /// `available_bot_usernames`
    async fn bot_usernames(&self, conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
        let mut ids = historical_bot_user_ids(&mut *conn, None).await?;
        ids.push(self.speaker.id);
        sqlx::query_scalar("SELECT username FROM users WHERE id = ANY($1) ORDER BY id")
            .bind(&ids)
            .fetch_all(conn)
            .await
    }

    /// `ai_custom_fields`
    pub(super) fn custom_fields(
        &self,
        authorization_user_id: Option<i32>,
    ) -> Vec<(String, String)> {
        let mut fields = vec![
            (
                POST_AI_LLM_NAME_FIELD.to_string(),
                self.model.display_name.clone().unwrap_or_default(),
            ),
            (
                POST_AI_LLM_MODEL_ID_FIELD.to_string(),
                self.model.id.to_string(),
            ),
            (
                POST_AI_AGENT_ID_FIELD.to_string(),
                self.agent.row.id.to_string(),
            ),
        ];
        if let Some(id) = authorization_user_id {
            fields.push((
                POST_AI_AGENT_AUTHORIZATION_USER_ID_FIELD.to_string(),
                id.to_string(),
            ));
        }
        fields
    }

    async fn save_custom_fields(
        &self,
        post_id: i32,
        fields: &[(String, String)],
    ) -> Result<(), AppError> {
        let mut tx = self.state.pool.begin().await?;
        for (name, value) in fields {
            let kept: Vec<Option<String>> = sqlx::query_scalar(
                "SELECT value FROM post_custom_fields WHERE post_id = $1 AND name = $2",
            )
            .bind(post_id)
            .bind(name)
            .fetch_all(&mut *tx)
            .await?;
            if kept.len() == 1 && kept[0].as_deref() == Some(value) {
                continue;
            }
            sqlx::query("DELETE FROM post_custom_fields WHERE post_id = $1 AND name = $2")
                .bind(post_id)
                .bind(name)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO post_custom_fields (post_id, name, value, created_at, updated_at) \
                 VALUES ($1, $2, $3, clock_timestamp(), clock_timestamp())",
            )
            .bind(post_id)
            .bind(name)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn create_post(
        &self,
        author: &SessionUser,
        source: &Source,
        raw: String,
        options: &ReplyOptions<'_>,
        skip_jobs: bool,
    ) -> Result<ReplyPost, AppError> {
        let pool = &self.state.pool;
        let guardian = Guardian::for_user(&mut *pool.acquire().await?, author).await?;
        let args = NewPost {
            raw,
            topic_id: Some(source.topic_id),
            whisper: source.post_type == post_types::WHISPER,
            skip_validations: true,
            skip_guardian: true,
            skip_jobs,
            custom_fields: self.custom_fields(options.authorization_user_id),
            ..NewPost::default()
        };
        let id = match Box::pin(create::create(pool, self.ctx, &guardian, args)).await? {
            create::Outcome::Created { post_id } => post_id,
            other => return Err(BotReplyError(format!("the reply was refused: {other:?}")).into()),
        };
        self.reload(id).await
    }

    async fn reload(&self, id: i32) -> Result<ReplyPost, AppError> {
        ReplyPost::find(&mut *self.state.pool.acquire().await?, id)
            .await?
            .ok_or_else(|| BotReplyError("the reply is gone".into()).into())
    }

    /// `reply_post.revise(bot.bot_user, { raw: }, skip_validations: true)`
    async fn revise(&self, id: i32, raw: String, new_version: bool) -> Result<(), AppError> {
        let pool = &self.state.pool;
        let editor = Guardian::for_user(&mut *pool.acquire().await?, self.speaker).await?;
        let changes = revise::Changes {
            raw: Some(raw),
            skip_validations: true,
            skip_revision: !new_version,
            force_new_version: new_version,
            ..revise::Changes::default()
        };
        match Box::pin(revise::revise(pool, self.ctx, &editor, id, changes)).await? {
            revise::Outcome::Revised => Ok(()),
            other => Err(BotReplyError(format!("the reply was not revised: {other:?}")).into()),
        }
    }

    async fn reply_unlocked(
        &self,
        post_id: i32,
        options: &ReplyOptions<'_>,
    ) -> Result<Option<i32>, AppError> {
        let state = self.state;
        let pool = &state.pool;
        let cx = Cx {
            pool,
            config: &state.config,
            settings: self.ctx.settings,
            i18n: &state.i18n,
        };
        let mut conn = pool.acquire().await?;
        let source = Source::load(&mut conn, post_id.into()).await?;
        let guardian = Guardian::for_user(&mut conn, options.visibility_user).await?;
        let usernames = self.bot_usernames(&mut conn).await?;

        let mut reply_user = self.speaker.clone();
        if let Some(id) = self.agent.row.user_id
            && let Some(user) = SessionUser::load(&mut conn, id).await?
        {
            reply_user = user;
        }
        let mut existing = None;
        if let Some(id) = options.existing_reply_post_id {
            let post = ReplyPost::find(&mut conn, id).await?;
            let post = post.filter(|p| p.topic_id == source.topic_id);
            if post.is_none() || !ai_response(&mut conn, id).await? {
                return Err(BotReplyError("reply_post_id is not a reply here".into()).into());
            }
            if let Some(user_id) = post.as_ref().and_then(|p| p.user_id)
                && let Some(user) = SessionUser::load(&mut conn, user_id).await?
            {
                reply_user = user;
            }
            existing = post;
        }

        // What reads the conversation may already refuse it.
        let mut snapshot = HistorySnapshot::post(
            &mut conn,
            self.ctx.settings,
            source.clone(),
            guardian.clone(),
            &usernames,
            true,
        )
        .await?;
        let attachment_types = &self.model.allowed_attachment_types;
        let read = PostOptions {
            style: None,
            max_posts: MAX_CONTEXT_MESSAGES,
            bot_usernames: &usernames,
            images: self.agent.row.vision_enabled,
            documents: !attachment_types.is_empty(),
            attachment_types,
        };
        let messages = messages_from_post(
            &cx,
            &mut conn,
            &source,
            &guardian,
            &read,
            Some(&mut snapshot),
        )
        .await;
        let mut run = Run {
            playground: self,
            source: &source,
            options,
            original: existing.as_ref().map(|p| p.raw.clone()),
            earlier: Vec::new(),
            reply_post: None,
            written: Shared::default(),
            streams: false,
            told_last: false,
        };
        let mut whisper = source.post_type == post_types::WHISPER;
        if let Some(post) = &existing {
            whisper = sqlx::query_scalar("SELECT post_type = $2 FROM posts WHERE id = $1")
                .bind(post.id)
                .bind(post_types::WHISPER)
                .fetch_one(&mut *conn)
                .await?;
        }
        let messages = match messages {
            Ok(messages) => messages,
            Err(error) => {
                drop(conn);
                let failed = run.fail(error, Vec::new()).await;
                run.settle().await?;
                return failed;
            }
        };
        let mut context = BotContext::for_post(&mut conn, source.id).await?;
        let attributed = options.attributed_user.unwrap_or(options.visibility_user);
        context.user = Some(attributed.clone());
        context.guardian = Some(guardian);
        context.messages = messages;
        context
            .messages
            .extend(options.additional_messages.iter().cloned());
        context.allow_tool_discovery = true;
        context.user_turn_count = Some(snapshot.user_turn_count(&mut conn).await?);
        context.protected_message_count = Some(options.additional_messages.len() + 1);
        context.skip_show_thinking = Some(!self.agent.row.show_thinking);
        context.whisper_reply = whisper;
        context
            .custom_instructions
            .clone_from(&options.custom_instructions);

        if source.private_message && options.add_user_to_pm {
            add_to_private_message(&mut conn, source.topic_id, reply_user.id).await?;
        }
        if let Some(post) = existing.as_ref().filter(|_| options.append) {
            lock(&run.written).reply = format!("{}\n\n", post.raw);
            let prompt: Option<Option<Value>> = sqlx::query_scalar(
                "SELECT custom_prompt::jsonb FROM post_custom_prompts WHERE post_id = $1",
            )
            .bind(post.id)
            .fetch_optional(&mut *conn)
            .await?;
            run.earlier = prompt
                .flatten()
                .and_then(|p| serde_json::from_value(p).ok())
                .filter(|entries: &Vec<Entry>| !entries.is_empty())
                .unwrap_or_else(|| vec![vec![json!(post.raw), json!(reply_user.username)]]);
        }
        drop(conn);

        run.reply_post = existing.clone();
        run.streams = source.private_message;
        let replied = run
            .answer(&cx, &mut context, &mut snapshot, &reply_user)
            .await;
        let settled = run.settle().await;
        let replied = replied?;
        settled?;
        if let Some(id) = replied
            && options.auto_title
            && source.private_message
            && source.post_number == 1
            && !context.cancel.cancelled()
        {
            let author: Option<i32> = sqlx::query_scalar("SELECT user_id FROM posts WHERE id = $1")
                .bind(post_id)
                .fetch_one(pool)
                .await?;
            let titler = ConversationTitler {
                state,
                ctx: self.ctx,
                model: self.model,
                speaker: self.speaker,
                user_id: author,
                vision: self.agent.row.vision_enabled,
                expected_title: None,
            };
            titler.title(id).await;
        }
        Ok(replied)
    }
}

/// `add_agent_to_private_message!`: whether the user was added.
pub async fn add_to_private_message(
    conn: &mut PgConnection,
    topic_id: i32,
    user_id: i32,
) -> Result<bool, sqlx::Error> {
    let added = sqlx::query(
        "INSERT INTO topic_allowed_users (user_id, topic_id, created_at, updated_at) \
         SELECT $1, $2, clock_timestamp(), clock_timestamp() \
         WHERE NOT EXISTS (SELECT 1 FROM topic_allowed_users WHERE user_id = $1 AND topic_id = $2) \
         ON CONFLICT DO NOTHING",
    )
    .bind(user_id)
    .bind(topic_id)
    .execute(conn)
    .await?;
    Ok(added.rows_affected() > 0)
}

/// One reply under way.
struct Run<'r> {
    playground: &'r Playground<'r>,
    source: &'r Source,
    options: &'r ReplyOptions<'r>,
    /// What the post said, when it is one written again.
    original: Option<String>,
    /// The turns kept with the post that is written on.
    earlier: Vec<Entry>,
    reply_post: Option<ReplyPost>,
    written: Shared,
    streams: bool,
    told_last: bool,
}

impl Run<'_> {
    async fn answer(
        &mut self,
        cx: &Cx<'_>,
        context: &mut BotContext,
        snapshot: &mut HistorySnapshot<'_>,
        reply_user: &SessionUser,
    ) -> Result<Option<i32>, AppError> {
        let playground = self.playground;
        let state = playground.state;
        let fields = playground.custom_fields(self.options.authorization_user_id);
        let mut streaming = None;
        if self.streams {
            let post = match self.reply_post.clone() {
                Some(post) => post,
                None => {
                    playground
                        .create_post(reply_user, self.source, String::new(), self.options, true)
                        .await?
                }
            };
            self.reply_post = Some(post.clone());
            playground.save_custom_fields(post.id, &fields).await?;
            let said = lock(&self.written).reply.clone();
            publish_update(state, &post, payload(json!({ "raw": said }))).await?;
            let key = cancel_key(post.id);
            let mut conn = state.pool.acquire().await?;
            cached_setex(&mut conn, &key, MAX_STREAM_DELAY_SECONDS, "1").await?;
            drop(conn);
            context.cancel = CancelManager::new(None);
            streaming = Some(stream(
                state.clone(),
                post,
                Arc::clone(&self.written),
                context.cancel.clone(),
            ));
        }

        let thinking_title = t(cx.i18n, "discourse_ai.ai_bot.thinking", &[]);
        let skip_thinking = context.skip_show_thinking == Some(true);
        let written = Arc::clone(&self.written);
        let options = self.options;
        let mut update = move |update: Update| {
            match &update {
                Update::Text(text) | Update::CustomRaw(text) => options.tell(text),
                Update::Structured(output) => {
                    let output = output.lock();
                    if output.finished() {
                        options.tell(output.raw());
                    }
                }
                Update::Thinking(_) | Update::ThinkingPlaceholder(_) | Update::PartialInvoke(_) => {
                }
            }
            lock(&written).add(update, skip_thinking, &thinking_title);
        };
        let bot = Bot {
            agent: playground.agent,
            model: playground.model,
            username: Some(&playground.speaker.username),
            user_id: playground.speaker.id,
            tools: playground.tools,
        };
        let replied = bot
            .reply(
                cx,
                context,
                Some(snapshot),
                &GenerateOptions::default(),
                &mut update,
            )
            .await;
        let failed = replied.is_err();
        if let Some(streaming) = streaming {
            streaming.finish().await;
        }
        let entries = match replied {
            Ok(entries) => entries,
            Err(failure) => {
                // What was still to be shown is, ahead of the failure.
                let shown = lock(&self.written).shown.take();
                if let (true, true, Some(raw), Some(post)) =
                    (failed, self.streams, shown, &self.reply_post)
                {
                    publish_update(state, post, payload(json!({ "raw": raw }))).await?;
                }
                return self.fail(failure.error, failure.raw_context).await;
            }
        };
        let reply = {
            let mut written = lock(&self.written);
            if crate::ruby::is_blank(&written.reply) {
                return Ok(None);
            }
            if written.thinking {
                written.reply.push_str("\n\n</details>");
                written.thinking = false;
            }
            written.reply.clone()
        };
        match self.save(reply, entries, reply_user, &fields).await {
            Ok(id) => Ok(Some(id)),
            Err(error) => self.fail(error, Vec::new()).await,
        }
    }

    async fn save(
        &mut self,
        reply: String,
        entries: Vec<Entry>,
        reply_user: &SessionUser,
        fields: &[(String, String)],
    ) -> Result<i32, AppError> {
        let playground = self.playground;
        let id = match self.reply_post.clone() {
            Some(mut post) if self.streams => {
                // Readers get it before it is saved, so the two do not clash.
                post.cooked = cook(playground.state, &reply).await?;
                publish_final_update(playground.state, &post).await?;
                self.told_last = true;
                playground.revise(post.id, reply, false).await?;
                post.id
            }
            Some(post) => {
                playground.revise(post.id, reply, true).await?;
                playground.save_custom_fields(post.id, fields).await?;
                post.id
            }
            None => {
                let post = playground
                    .create_post(reply_user, self.source, reply, self.options, false)
                    .await?;
                let id = post.id;
                self.reply_post = Some(post);
                id
            }
        };
        let thought = entries.iter().any(|entry| !blank(at(entry, 4)));
        if thought || entries.len() > 1 || !self.earlier.is_empty() {
            let mut kept = std::mem::take(&mut self.earlier);
            kept.extend(entries);
            save_custom_prompt(&playground.state.pool, id, &kept).await?;
        } else {
            sqlx::query("DELETE FROM post_custom_prompts WHERE post_id = $1")
                .bind(id)
                .execute(&playground.state.pool)
                .await?;
        }
        Ok(id)
    }

    /// What Rails rescues: the failure told in the reply, or in one of its
    /// own, with the turns there were.
    async fn fail(
        &mut self,
        error: AppError,
        entries: Vec<Entry>,
    ) -> Result<Option<i32>, AppError> {
        let playground = self.playground;
        let i18n = &playground.state.i18n;
        let (message, raises) = if let Some(refused) = error.downcast_ref::<ContextError>() {
            if refused.reason == "cancelled" {
                return Ok(None);
            }
            (refused.message(i18n), false)
        } else if error.downcast_ref::<CreditLimitExceeded>().is_some() {
            (self.credits_message().await?, false)
        } else {
            let details = error.to_string();
            let args = [("details", details.as_str())];
            (t(i18n, "discourse_ai.ai_bot.reply_error", &args), true)
        };
        let told = lock(&self.written).failed_with(&message, self.original.as_deref());
        match &self.reply_post {
            Some(post) => playground.revise(post.id, told, false).await?,
            // An error of the port's or the provider's before anything was
            // written is only raised.
            None if raises && entries.is_empty() => return Err(error),
            None => {
                let post = playground
                    .create_post(
                        playground.speaker,
                        self.source,
                        told.trim().to_string(),
                        self.options,
                        false,
                    )
                    .await?;
                self.reply_post = Some(post);
            }
        }
        if let Some(post) = &self.reply_post
            && !entries.is_empty()
        {
            let raw = playground.reload(post.id).await?.raw;
            let mut kept = std::mem::take(&mut self.earlier);
            kept.extend(with_failure(entries, &raw, &playground.speaker.username));
            save_custom_prompt(&playground.state.pool, post.id, &kept).await?;
        }
        if error.downcast_ref::<ContextError>().is_some() {
            self.options.tell(&message);
        }
        if raises { Err(error) } else { Ok(None) }
    }

    async fn credits_message(&self) -> Result<String, AppError> {
        let admin: Option<bool> = sqlx::query_scalar(
            "SELECT u.admin FROM posts p JOIN users u ON u.id = p.user_id WHERE p.id = $1",
        )
        .bind(self.source.id)
        .fetch_optional(&self.playground.state.pool)
        .await?;
        let who = if admin == Some(true) { "admin" } else { "user" };
        // next_reset_at: tomorrow's start, in UTC, as `I18n.l` has it long.
        let tomorrow = crate::clock::now().date_naive() + chrono::Duration::days(1);
        let reset = tomorrow.format("%B %-d, %Y, 12:00am").to_string();
        Ok(t(
            &self.playground.state.i18n,
            &format!("discourse_ai.llm_credit_allocation.limit_exceeded_{who}"),
            &[("reset_time", &reset)],
        ))
    }

    /// The `ensure`: the participants of a message counted, and readers
    /// told that it is over.
    async fn settle(&mut self) -> Result<(), AppError> {
        let Some(post) = &self.reply_post else {
            return Ok(());
        };
        let state = self.playground.state;
        sqlx::query(
            "UPDATE topics SET participant_count = 2, updated_at = clock_timestamp() \
             WHERE id = $1 AND archetype = 'private_message' AND participant_count < 2",
        )
        .bind(post.topic_id)
        .execute(&state.pool)
        .await?;
        if self.streams {
            let mut conn = state.pool.acquire().await?;
            cached_del(&mut conn, &cancel_key(post.id)).await?;
            drop(conn);
            if !self.told_last {
                let post = self.playground.reload(post.id).await?;
                publish_final_update(state, &post).await?;
                self.told_last = true;
            }
        }
        Ok(())
    }
}

fn blank(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => crate::ruby::is_blank(s),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// `persist_failure_evidence`: the turns, the last of the model's with the
/// failure told in it.
fn with_failure(mut entries: Vec<Entry>, raw: &str, username: &str) -> Vec<Entry> {
    let first = entries.first().map(|e| at(e, 7).clone());
    match entries.last_mut() {
        Some(last) if at(last, 2).is_null() || at(last, 2) == "model" => {
            let text = match at(last, 0) {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            put(last, 0, json!(format!("{text}\n\n{raw}")));
        }
        _ => entries.push(vec![
            json!(raw),
            json!(username),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            first.unwrap_or_default(),
        ]),
    }
    entries
}

pub(super) async fn save_custom_prompt(
    pool: &sqlx::PgPool,
    post_id: i32,
    entries: &[Entry],
) -> Result<(), AppError> {
    let mut tx = pool.begin().await?;
    let saved = sqlx::query(
        "UPDATE post_custom_prompts SET custom_prompt = $2, updated_at = clock_timestamp() \
         WHERE post_id = $1",
    )
    .bind(post_id)
    .bind(sqlx::types::Json(entries))
    .execute(&mut *tx)
    .await?;
    if saved.rows_affected() == 0 {
        sqlx::query(
            "INSERT INTO post_custom_prompts (post_id, custom_prompt, created_at, updated_at) \
             VALUES ($1, $2, clock_timestamp(), clock_timestamp())",
        )
        .bind(post_id)
        .bind(sqlx::types::Json(entries))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(updates: Vec<Update>, skip: bool) -> Written {
        let mut written = Written::default();
        for update in updates {
            written.add(update, skip, "Thinking");
        }
        written
    }

    #[test]
    fn thinking_is_folded_away_ahead_of_the_answer() {
        let updates = vec![
            Update::ThinkingPlaceholder("hm".into()),
            Update::Thinking("hmm".into()),
            Update::Thinking("so".into()),
            Update::Text("Yes".into()),
            Update::Text(".".into()),
        ];
        assert_eq!(
            written(updates.clone(), false).reply,
            "<details class='ai-thinking'><summary>Thinking</summary>\n\nhmm\n\nso\n</details>\n\nYes."
        );
        assert_eq!(written(updates, true).reply, "Yes.");
    }

    #[test]
    fn what_is_under_way_is_shown_but_not_kept() {
        let w = written(
            vec![
                Update::Text("A".into()),
                Update::PartialInvoke("looking".into()),
            ],
            false,
        );
        let head = "A\n\n<details class='ai-thinking'><summary>Thinking</summary>\n\n";
        assert_eq!(w.reply, head);
        assert_eq!(w.shown, Some(format!("{head}\n\nlooking")));
        assert_eq!(
            w.failed_with("Sorry", None),
            format!("{head}\n\n</details>\n\nSorry")
        );
    }

    #[test]
    fn a_failure_joins_the_models_last_turn_or_follows_a_tools() {
        let answer = vec![vec![json!("a"), json!("bot")]];
        assert_eq!(with_failure(answer, "no", "bot")[0][0], "a\n\nno");
        let tool = vec![vec![json!("{}"), json!("id"), json!("tool")]];
        let kept = with_failure(tool, "no", "bot");
        assert_eq!((kept.len(), &kept[1][0]), (2, &json!("no")));
    }
}
