//! `DiscourseAi::AiBot::ResponseHttpStreamer`
//! (lib/ai_bot/response_http_streamer.rb): a question asked over the API
//! in a user's name, posted, and the agent's answer sent as it is written,
//! each piece JSON with a blank line after it. Who no longer listens still
//! gets the reply as a post, where Rails fails it on the closed socket.
//!
//! With tools that the caller runs it is stream_reply_tools.rs's to answer.

use axum::body::Bytes;
use serde_json::{Value, json};
use sqlx::PgConnection;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::playground::{BotReplyError, Playground, ReplyOptions};
use super::stream_reply_tools::{self, ProtocolError, Resume};
use super::{BYPASS_AI_REPLY_CUSTOM_FIELD, TOPIC_AI_AGENT_ID_FIELD, TOPIC_AI_LLM_MODEL_ID_FIELD};
use crate::guardian::Guardian;
use crate::plugins::ai::agents::ai_agent::AiAgent;
use crate::plugins::ai::agents::builtin::actions::Acting;
use crate::plugins::ai::agents::runtime::Agent;
use crate::plugins::ai::completions::Cx;
use crate::plugins::ai::completions::context_preparation::ContextError;
use crate::plugins::ai::completions::prompt::rails_json;
use crate::plugins::ai::completions::tool_definition::ToolDefinition;
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::t;
use crate::posting::Ctx;
use crate::posting::create::{self, NewPost, Outcome};
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

/// `POOL_SIZE`: the replies streamed at once, the others waiting.
static POOL: Semaphore = Semaphore::const_new(10);

/// What `queue_streamed_reply` is given.
pub struct Question {
    pub agent: AiAgent,
    pub model: LlmModel,
    pub speaker_id: i32,
    pub user_id: i32,
    /// The conversation it goes on in, else a new one.
    pub topic_id: Option<i32>,
    pub query: String,
    pub custom_instructions: String,
    /// `current_user:`, who asks in the user's name.
    pub authorization_user_id: i32,
    /// `custom_tools:`, those the caller runs.
    pub tools: Vec<ToolDefinition>,
}

pub enum Asked {
    Question(Box<Question>),
    /// The results of the tools a reply waits for.
    Resume(Resume),
}

/// An error cuts the response short, as Rails closes the socket.
pub type Chunk = Result<Bytes, std::io::Error>;

/// `StreamReplyParticipation.bot_membership_id`: the bot's place in a
/// message that both the user and the bot are in.
pub async fn bot_membership_id(
    conn: &mut PgConnection,
    topic_id: i32,
    user_id: i32,
    bot_user_id: i32,
) -> Result<Option<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT b.id FROM topic_allowed_users b JOIN topics t ON t.id = b.topic_id \
         WHERE b.topic_id = $1 AND b.user_id = $3 \
           AND t.archetype = 'private_message' AND t.deleted_at IS NULL \
           AND EXISTS (SELECT 1 FROM topic_allowed_users u WHERE u.topic_id = $1 AND u.user_id = $2)",
    )
    .bind(topic_id)
    .bind(user_id)
    .bind(bot_user_id)
    .fetch_optional(conn)
    .await
}

/// `queue_streamed_reply`: the reply under way in a task of its own.
pub fn queue(state: AppState, asked: Asked) -> UnboundedReceiver<Chunk> {
    let (chunks, body) = unbounded_channel();
    tokio::spawn(async move {
        let Ok(_place) = POOL.acquire().await else {
            return;
        };
        if let Err(error) = Box::pin(answer(&state, &asked, &chunks)).await {
            tracing::error!(%error, "Discourse AI: Unable to stream reply");
            let _ = chunks.send(Err(std::io::Error::other(error.to_string())));
        }
    });
    body
}

/// `write_chunk`
pub(super) fn write(chunks: &UnboundedSender<Chunk>, payload: &Value) {
    let _ = chunks.send(Ok(Bytes::from(rails_json(payload) + "\n\n")));
}

pub(super) async fn load_user(conn: &mut PgConnection, id: i32) -> Result<SessionUser, AppError> {
    SessionUser::load(conn, id)
        .await?
        .ok_or_else(|| BotReplyError(format!("user {id} is gone")).into())
}

async fn answer(
    state: &AppState,
    asked: &Asked,
    chunks: &UnboundedSender<Chunk>,
) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    drop(conn);
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = Ctx {
        host: &host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let answered = match asked {
        Asked::Question(question) if question.tools.is_empty() => {
            return Box::pin(stream(state, &ctx, question, chunks)).await;
        }
        Asked::Question(question) => {
            Box::pin(stream_reply_tools::start(state, &ctx, question, chunks)).await
        }
        Asked::Resume(resume) => {
            Box::pin(stream_reply_tools::resume(state, &ctx, resume, chunks)).await
        }
    };
    // `stream_custom_tool_reply`: the caller is told of an error in the
    // stream, which then ends as it should.
    let Err(error) = answered else {
        return Ok(());
    };
    tracing::warn!(%error, "Discourse AI: Stream reply custom tool error");
    let told = if let Some(refused) = error.downcast_ref::<ContextError>() {
        json!({ "event": "error", "error": refused.message(&state.i18n), "reason": refused.reason })
    } else if let Some(ProtocolError(message)) = error.downcast_ref::<ProtocolError>() {
        json!({ "event": "error", "error": message })
    } else {
        let key = "discourse_ai.errors.stream_reply_unexpected_error";
        json!({ "event": "error", "error": t(&state.i18n, key, &[]) })
    };
    write(chunks, &told);
    Ok(())
}

/// The question as a post, and its topic; None when the user and the bot
/// are not both in the message it is to go in.
pub(super) async fn post_question(
    state: &AppState,
    ctx: &Ctx<'_>,
    question: &Question,
    user: &SessionUser,
    speaker: &SessionUser,
) -> Result<Option<(i32, i32)>, AppError> {
    let mut conn = state.pool.acquire().await?;
    let mut post = NewPost {
        raw: question.query.clone(),
        topic_id: question.topic_id,
        skip_validations: true,
        post_creator: true,
        custom_fields: vec![(BYPASS_AI_REPLY_CUSTOM_FIELD.into(), "t".into())],
        ..NewPost::default()
    };
    match question.topic_id {
        // It may have waited since the endpoint looked.
        Some(topic_id) => {
            let there = bot_membership_id(&mut conn, topic_id, user.id, speaker.id).await?;
            if there.is_none() {
                return Ok(None);
            }
        }
        None => {
            post.title = Some(t(&state.i18n, "discourse_ai.ai_bot.default_pm_prefix", &[]));
            post.pm_recipients = Some(vec![
                user.username.to_lowercase(),
                speaker.username.to_lowercase(),
            ]);
            post.topic_custom_fields = vec![
                (
                    TOPIC_AI_AGENT_ID_FIELD.into(),
                    question.agent.id.to_string(),
                ),
                (
                    TOPIC_AI_LLM_MODEL_ID_FIELD.into(),
                    question.model.id.to_string(),
                ),
            ];
        }
    }
    let author = Guardian::for_user(&mut conn, user).await?;
    drop(conn);
    let post_id = match Box::pin(create::create(&state.pool, ctx, &author, post)).await? {
        Outcome::Created { post_id } => post_id,
        other => return Err(BotReplyError(format!("the question was refused: {other:?}")).into()),
    };

    let topic_id: i32 = sqlx::query_scalar("SELECT topic_id FROM posts WHERE id = $1")
        .bind(post_id)
        .fetch_one(&state.pool)
        .await?;
    Ok(Some((post_id, topic_id)))
}

/// `stream_standard_reply`
async fn stream(
    state: &AppState,
    ctx: &Ctx<'_>,
    question: &Question,
    chunks: &UnboundedSender<Chunk>,
) -> Result<(), AppError> {
    let i18n = &state.i18n;
    let mut conn = state.pool.acquire().await?;
    let user = load_user(&mut conn, question.user_id).await?;
    let speaker = load_user(&mut conn, question.speaker_id).await?;
    drop(conn);
    let asked = post_question(state, ctx, question, &user, &speaker).await?;
    let Some((post_id, topic_id)) = asked else {
        let error = t(i18n, "discourse_ai.errors.user_not_allowed", &[]);
        write(chunks, &json!({ "event": "error", "error": error }));
        return Ok(());
    };

    let mut conn = state.pool.acquire().await?;
    let cx = Cx {
        pool: &state.pool,
        config: &state.config,
        settings: ctx.settings,
        i18n,
    };
    let agent = Agent::load(&cx, &mut conn, question.agent.clone()).await?;
    drop(conn);
    write(
        chunks,
        &json!({
            "topic_id": topic_id,
            "bot_user_id": speaker.id,
            "agent_id": question.agent.id,
            "llm_model_id": question.model.id,
        }),
    );

    let (partials, mut written) = unbounded_channel::<String>();
    let options = ReplyOptions {
        existing_reply_post_id: None,
        authorization_user_id: Some(question.authorization_user_id),
        visibility_user: &user,
        custom_instructions: Some(question.custom_instructions.clone()),
        // One removed from the message is not added again.
        add_user_to_pm: question.topic_id.is_none(),
        attributed_user: None,
        additional_messages: Vec::new(),
        append: false,
        auto_title: true,
        partials: Some(partials),
    };
    let playground = Playground {
        state,
        ctx,
        agent: &agent,
        model: &question.model,
        speaker: &speaker,
        tools: &Acting { state },
    };
    let reply = async move {
        // The options, and the sender with them, go when it is done.
        let options = options;
        playground.reply_to(post_id, &options).await
    };
    let send = async {
        while let Some(partial) = written.recv().await {
            if !partial.is_empty() {
                write(chunks, &json!({ "partial": partial }));
            }
        }
    };
    let (replied, ()) = tokio::join!(reply, send);
    replied.map(|_| ())
}
