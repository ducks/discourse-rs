//! `Jobs::CreateAiReply` (app/jobs/regular/create_ai_reply.rb): the reply a
//! post was promised, by the agent and model picked then.

use serde_json::Value;

use super::POST_AI_AGENT_ID_FIELD;
use super::conversation_route::{Modality, Request, RouteError, Source, agents_for, model_of_user};
use super::playground::{Playground, ReplyOptions, ai_response};
use super::schedule::{active_user, can_post, tell_failure};
use crate::db::Db;
use crate::guardian::Guardian;
use crate::plugins::ai::agents::ai_agent::AiAgent;
use crate::plugins::ai::agents::bot::Tools;
use crate::plugins::ai::agents::builtin::actions::Acting;
use crate::plugins::ai::agents::runtime::Agent;
use crate::plugins::ai::completions::Cx;
use crate::plugins::ai::t;
use crate::posting::Ctx;
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

const SYSTEM_USER_ID: i32 = -1;

fn int(args: &Value, key: &str) -> Option<i64> {
    match &args[key] {
        Value::Number(n) => n.as_i64(),
        Value::String(s) if !crate::ruby::is_blank(s) => Some(crate::ruby::to_i(s)),
        _ => None,
    }
}

fn id(args: &Value, key: &str) -> Option<i32> {
    int(args, key).and_then(|id| i32::try_from(id).ok())
}

pub async fn run(state: &AppState, args: &Value) -> Result<(), AppError> {
    run_with(state, args, &Acting { state }).await
}

struct Post {
    id: i32,
    topic_id: i32,
    private_message: bool,
}

pub async fn run_with(state: &AppState, args: &Value, tools: &dyn Tools) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = Ctx {
        host: &host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let post: Option<(i32, i32, Option<i32>, bool)> = sqlx::query_as(
        "SELECT p.id, p.topic_id, p.user_id, t.archetype = 'private_message' \
         FROM posts p JOIN topics t ON t.id = p.topic_id \
         WHERE p.id = $1 AND p.deleted_at IS NULL AND t.deleted_at IS NULL",
    )
    .bind(id(args, "post_id"))
    .fetch_optional(&mut *conn)
    .await?;
    let Some((post_id, topic_id, author_id, private_message)) = post else {
        return Ok(());
    };
    let post = Post {
        id: post_id,
        topic_id,
        private_message,
    };
    let retried = id(args, "reply_post_id");
    if let Some(reply) = retried {
        let there: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM posts \
             WHERE id = $1 AND topic_id = $2 AND deleted_at IS NULL)",
        )
        .bind(reply)
        .bind(topic_id)
        .fetch_one(&mut *conn)
        .await?;
        if !there || !ai_response(&mut conn, reply).await? {
            return Ok(());
        }
    }
    let user_for = |key: &str| {
        if args.get(key).is_some() {
            id(args, key)
        } else {
            author_id
        }
    };
    let Some(user_id) = user_for("authorization_user_id") else {
        return Ok(());
    };
    let Some(user) = SessionUser::load(&mut conn, user_id).await? else {
        return Ok(());
    };
    let user = Guardian::for_user(&mut conn, &user).await?;
    if !can_post(&mut conn, &settings, &user, topic_id).await? {
        let details = t(
            &state.i18n,
            "discourse_ai.ai_bot.errors.target_unavailable",
            &[],
        );
        tracing::warn!(post_id, %details, "Unable to create AI reply");
        return Ok(());
    }
    let Some(reader_id) = user_for("visibility_user_id") else {
        return Ok(());
    };
    let Some(reader) = SessionUser::load(&mut conn, reader_id).await? else {
        return Ok(());
    };

    let bot_user_id: Option<i32> = sqlx::query_scalar("SELECT id FROM users WHERE id = $1")
        .bind(id(args, "bot_user_id"))
        .fetch_optional(&mut *conn)
        .await?;
    let mut model_id = int(args, "llm_model_id");
    if let (None, Some(bot)) = (model_id, bot_user_id) {
        model_id = model_of_user(&mut conn, bot).await?;
    }
    let agent_id = int(args, "agent_id");
    let routed = Request {
        settings: &settings,
        i18n: &state.i18n,
        user: &user,
        modality: match retried {
            // The first reply passed the checks; it may be an automation's.
            Some(_) => Modality::Retry,
            None if private_message => Modality::PersonalMessage,
            None => Modality::TopicMention,
        },
        agent_id: agent_id.map(|id| id.to_string()),
        llm_model_id: model_id.map(|id| id.to_string()),
        topic_id: Some(topic_id),
        recipient_user_id: bot_user_id.filter(|_| agent_id.is_none()),
        speaker_id: None,
        selection_source: args["model_selection_source"]
            .as_str()
            .and_then(Source::parse)
            .unwrap_or(Source::Snapshot),
        allow_general_fallback: true,
    }
    .resolve(&mut conn)
    .await;
    let route = match routed {
        Ok(route) => route,
        Err(RouteError::App(error)) => return Err(error),
        Err(RouteError::Refused { message, .. }) => {
            tracing::warn!(post_id, details = %message, "Unable to create AI reply");
            let speaker = failure_speaker(&mut conn, &settings, args, &post, &user).await?;
            drop(conn);
            let fields = match agent_id {
                Some(id) if speaker.user_id() != Some(SYSTEM_USER_ID) => {
                    vec![(POST_AI_AGENT_ID_FIELD.to_string(), id.to_string())]
                }
                _ => Vec::new(),
            };
            let db = Db::Pool(&state.pool);
            return tell_failure(db, &ctx, &speaker, topic_id, &message, fields).await;
        }
    };
    let Some((model, _)) = route.model else {
        return Ok(());
    };
    let cx = Cx {
        pool: &state.pool,
        config: &state.config,
        settings: &settings,
        i18n: &state.i18n,
    };
    let agent = Agent::load(&cx, &mut conn, route.agent).await?;
    let Some(speaker) = SessionUser::load(&mut conn, route.speaker_id).await? else {
        return Ok(());
    };
    drop(conn);
    let playground = Playground {
        state,
        ctx: &ctx,
        agent: &agent,
        model: &model,
        speaker: &speaker,
        tools,
    };
    let options = ReplyOptions {
        existing_reply_post_id: retried,
        authorization_user_id: user.user_id(),
        visibility_user: &reader,
        custom_instructions: None,
        add_user_to_pm: true,
        attributed_user: None,
        additional_messages: Vec::new(),
        append: false,
        auto_title: true,
        partials: None,
    };
    playground.reply_to(post.id, &options).await?;
    Ok(())
}

/// `failure_speaker`: the bot promised, else the agent's own, else the
/// system user.
async fn failure_speaker(
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    args: &Value,
    post: &Post,
    user: &Guardian,
) -> Result<Guardian, AppError> {
    let agent_id = int(args, "agent_id").unwrap_or(0);
    let agent = AiAgent::find(&mut *conn, agent_id).await?;
    let own = agent.as_ref().and_then(|a| a.user_id);
    let promised = id(args, "bot_user_id").filter(|id| own == Some(*id));
    let usable = agents_for(&mut *conn, settings, user)
        .await?
        .into_iter()
        .any(|a| {
            a.id == agent_id
                && if post.private_message {
                    a.allow_personal_messages
                } else {
                    a.allow_topic_mentions
                }
        });
    if let Some(speaker_id) = promised.or(own.filter(|_| usable))
        && let Some(speaker) = active_user(&mut *conn, speaker_id).await?
    {
        let speaker = Guardian::for_user(&mut *conn, &speaker).await?;
        if can_post(&mut *conn, settings, &speaker, post.topic_id).await? {
            return Ok(speaker);
        }
    }
    let system = SessionUser::load(&mut *conn, SYSTEM_USER_ID)
        .await?
        .ok_or_else(|| super::playground::BotReplyError("there is no system user".into()))?;
    Ok(Guardian::for_user(conn, &system).await?)
}
