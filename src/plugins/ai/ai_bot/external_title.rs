//! `Jobs::TitleExternalBotConversation`
//! (app/jobs/regular/title_external_bot_conversation.rb): a conversation
//! with an external bot is named after the bot's first reply, by the model
//! its agent has for titles.

use serde_json::{Value, json};
use sqlx::PgConnection;

use super::conversation_route::topic_field;
use super::conversation_titler::ConversationTitler;
use super::{TOPIC_AI_AGENT_ID_FIELD, TOPIC_AI_BOT_PM_FIELD};
use crate::i18n::I18n;
use crate::plugins::ai::agents::ai_agent::{self, AiAgent};
use crate::plugins::ai::llm_model::LlmModel;
use crate::posting::{Ctx, post_types};
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

/// `Jobs::TitleExternalBotConversation`
pub const TITLE_EXTERNAL_BOT_CONVERSATION: &str = "title_external_bot_conversation";

/// A reply a conversation is to be named after.
struct Untitled {
    title: String,
    model_id: i64,
    bot_id: i32,
    /// Who started the conversation.
    user_id: Option<i32>,
}

#[derive(sqlx::FromRow)]
struct Reply {
    topic_id: i32,
    user_id: i32,
    post_number: i32,
    title: String,
    starter_id: Option<i32>,
    starter_locale: Option<String>,
}

/// `title_agent(post)`, with what the job needs of the topic: None for a
/// post that names nothing.
async fn untitled(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    post_id: i32,
) -> Result<Option<Untitled>, AppError> {
    if !settings.get("ai_bot_enabled")?.truthy() {
        return Ok(None);
    }
    let reply: Option<Reply> = sqlx::query_as(
        "SELECT p.topic_id, p.user_id, p.post_number, t.title, \
                t.user_id AS starter_id, u.locale AS starter_locale \
         FROM posts p JOIN topics t ON t.id = p.topic_id LEFT JOIN users u ON u.id = t.user_id \
         WHERE p.id = $1 AND p.deleted_at IS NULL AND t.deleted_at IS NULL \
           AND t.archetype = 'private_message' AND p.post_type = $2 AND p.post_number > 1 \
           AND p.user_id IS NOT NULL AND t.user_id > 0",
    )
    .bind(post_id)
    .bind(post_types::REGULAR)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(reply) = reply else {
        return Ok(None);
    };
    let kept = topic_field(&mut *conn, reply.topic_id, TOPIC_AI_BOT_PM_FIELD).await?;
    if kept.as_deref() != Some("t") {
        return Ok(None);
    }
    let locale = settings.effective_locale(reply.starter_locale.as_deref())?;
    let placeholder = i18n
        .locale(&locale)
        .t("discourse_ai.ai_bot.default_pm_prefix");
    if placeholder != Some(reply.title.as_str()) {
        return Ok(None);
    }
    let Some(agent_id) = topic_field(&mut *conn, reply.topic_id, TOPIC_AI_AGENT_ID_FIELD).await?
    else {
        return Ok(None);
    };
    let agent = AiAgent::find(&mut *conn, crate::ruby::to_i(&agent_id))
        .await?
        .filter(|a| a.external_bot && a.enabled && a.user_id == Some(reply.user_id));
    let Some((agent, model_id)) = agent.and_then(|a| a.title_llm_model_id.map(|id| (a, id))) else {
        return Ok(None);
    };
    if !ai_agent::interactive_speaker(&mut *conn, &agent, true).await? {
        return Ok(None);
    }
    // An earlier reply, a deleted one too, or a title someone gave.
    let named: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM posts WHERE topic_id = $1 AND user_id = $2 \
                          AND post_type = $3 AND post_number < $4) \
             OR EXISTS (SELECT 1 FROM post_revisions r JOIN posts p ON p.id = r.post_id \
                        WHERE p.topic_id = $1 AND p.post_number = 1 AND p.deleted_at IS NULL \
                          AND r.modifications ~ '(?n)^title:')",
    )
    .bind(reply.topic_id)
    .bind(reply.user_id)
    .bind(post_types::REGULAR)
    .bind(reply.post_number)
    .fetch_one(conn)
    .await?;
    Ok((!named).then_some(Untitled {
        title: reply.title,
        model_id,
        bot_id: reply.user_id,
        user_id: reply.starter_id,
    }))
}

/// `enqueue_for(post)`
pub async fn enqueue_for(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    post_id: i32,
) -> Result<(), AppError> {
    if let Some(found) = untitled(&mut *conn, ctx.settings, ctx.i18n, post_id).await? {
        let args = json!({ "post_id": post_id, "expected_title": found.title });
        crate::jobs::enqueue(conn, TITLE_EXTERNAL_BOT_CONVERSATION, args).await?;
    }
    Ok(())
}

/// `execute(args)`
pub async fn run(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let post_id = args["post_id"]
        .as_i64()
        .and_then(|id| i32::try_from(id).ok());
    let (Some(post_id), Some(expected)) = (post_id, args["expected_title"].as_str()) else {
        return Ok(());
    };
    let Some(found) = untitled(&mut conn, &settings, &state.i18n, post_id).await? else {
        return Ok(());
    };
    if found.title != expected {
        return Ok(());
    }
    let (Some(model), Some(bot)) = (
        LlmModel::find(&mut conn, found.model_id).await?,
        SessionUser::load(&mut conn, found.bot_id).await?,
    ) else {
        return Ok(());
    };
    drop(conn);
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = Ctx {
        host: &host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let titler = ConversationTitler {
        state,
        ctx: &ctx,
        model: &model,
        speaker: &bot,
        user_id: found.user_id,
        vision: false,
        expected_title: Some(expected),
    };
    titler.title(post_id).await;
    Ok(())
}
