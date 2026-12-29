//! What a new post starts (`Playground.schedule_reply` of
//! lib/ai_bot/playground.rb, the `topic_created` and `post_created`
//! handlers of lib/ai_bot/entry_point.rb): the agent it speaks to, kept on
//! its topic, and the job that answers it.

use std::collections::BTreeSet;

use serde_json::json;
use sqlx::PgConnection;

use super::conversation_route::{
    self, Modality, Request, Route, RouteError, Source, agents_for, may_use, topic_field,
};
use super::external_title;
use super::playground::{BotReplyError, add_to_private_message, historical_bot_user_ids};
use super::{
    BOT_USER_PREF_ID_CUSTOM_FIELD, BYPASS_AI_REPLY_CUSTOM_FIELD, POST_AI_AGENT_ID_FIELD,
    TOPIC_AI_AGENT_ID_FIELD, TOPIC_AI_BOT_PM_FIELD, TOPIC_AI_LLM_MODEL_ID_FIELD,
};
use crate::AppError;
use crate::db::Db;
use crate::guardian::Guardian;
use crate::plugins::ai::agents::ai_agent::{self, AiAgent};
use crate::plugins::ai::{enabled, t};
use crate::posting::create::{self, NewPost, Outcome};
use crate::posting::{Ctx, TopicUserAttr, change_topic_user, notification_levels, post_types};
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;
use crate::topic_guardian::TopicCtx;

/// `Jobs::CreateAiReply`
pub const CREATE_AI_REPLY: &str = "create_ai_reply";
/// `TopicUser.notification_reasons[:plugin_changed]`
const PLUGIN_CHANGED: i32 = 9;

/// What the composer asked for (`opts[:ai_agent_id]`, `[:ai_llm_model_id]`).
#[derive(Debug, Default, Clone)]
pub struct Requested {
    pub agent_id: Option<String>,
    pub llm_model_id: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Post {
    id: i32,
    topic_id: i32,
    user_id: Option<i32>,
    post_type: i32,
    cooked: String,
    reply_to_post_number: Option<i32>,
    private_message: bool,
    bypassed: bool,
}

/// An agent with the user it speaks as (`AiAgent.agent_users`).
struct AgentUser {
    agent: AiAgent,
    user_id: i32,
    username: String,
}

/// `AiAgent.allowed_modalities(user:, allow_personal_messages:, ...)`
async fn mentionables(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    user: &Guardian,
    private_message: bool,
) -> Result<Vec<AgentUser>, AppError> {
    let mut out = Vec::new();
    for agent in AiAgent::ordered(&mut *conn).await? {
        let speaks = if private_message {
            agent.allow_personal_messages
        } else {
            agent.allow_topic_mentions
        };
        if !agent.enabled || !speaks || !may_use(user, settings, &agent)? {
            continue;
        }
        let Some(user_id) = agent.user_id else {
            continue;
        };
        let username: Option<String> =
            sqlx::query_scalar("SELECT username_lower FROM users WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&mut *conn)
                .await?;
        let Some(username) = username else {
            continue;
        };
        if agent.external_bot && !ai_agent::interactive_speaker(&mut *conn, &agent, true).await? {
            continue;
        }
        out.push(AgentUser {
            agent,
            user_id,
            username,
        });
    }
    Ok(out)
}

/// `guardian.can_create_post_on_topic?(topic)`
pub async fn can_post(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    topic_id: i32,
) -> Result<bool, AppError> {
    let Some(topic) = TopicCtx::load(&mut *conn, settings, guardian, topic_id).await? else {
        return Ok(false);
    };
    let anywhere = guardian.can_create_post_anywhere(conn, settings).await?;
    Ok(guardian.can_create_post_on_topic(settings, &topic, anywhere)?)
}

/// `on(:topic_created)`: a message to a bot alone is a conversation with
/// it, kept out of the inbox.
pub async fn topic_created(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    topic_id: i32,
) -> Result<(), AppError> {
    if !enabled(settings)? {
        return Ok(());
    }
    let author: Option<i32> = sqlx::query_scalar(
        "SELECT user_id FROM topics WHERE id = $1 AND archetype = 'private_message'",
    )
    .bind(topic_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(author) = author else {
        return Ok(());
    };
    if author <= 0 {
        if let Some(agent) = external_agent_starter(&mut *conn, settings, topic_id, author).await? {
            let id = agent.id.to_string();
            set_topic_field(&mut *conn, topic_id, TOPIC_AI_AGENT_ID_FIELD, Some(&id)).await?;
            set_topic_field(conn, topic_id, TOPIC_AI_BOT_PM_FIELD, Some("t")).await?;
        }
        return Ok(());
    }
    let recipients: Vec<i32> = sqlx::query_scalar(
        "SELECT user_id FROM topic_allowed_users WHERE topic_id = $1 AND user_id <> $2",
    )
    .bind(topic_id)
    .bind(author)
    .fetch_all(&mut *conn)
    .await?;
    let [recipient] = recipients[..] else {
        return Ok(());
    };
    if !historical_bot_user_ids(&mut *conn, None)
        .await?
        .contains(&recipient)
    {
        return Ok(());
    }
    let turned_off: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_agents \
         WHERE user_id = $1 AND external_bot AND NOT enabled)",
    )
    .bind(recipient)
    .fetch_one(&mut *conn)
    .await?;
    if !turned_off {
        set_topic_field(conn, topic_id, TOPIC_AI_BOT_PM_FIELD, Some("t")).await?;
    }
    Ok(())
}

/// `external_agent_conversation_starter(topic)`: the external agent whose
/// bot wrote to people who may all use it. Its message leaves the inbox, so
/// everyone in it has to be able to open the conversations.
async fn external_agent_starter(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    topic_id: i32,
    author: i32,
) -> Result<Option<AiAgent>, AppError> {
    let agent_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM ai_agents WHERE user_id = $1 AND external_bot AND enabled \
           AND NOT EXISTS (SELECT 1 FROM topic_allowed_groups WHERE topic_id = $2) \
         ORDER BY id LIMIT 1",
    )
    .bind(author)
    .bind(topic_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(agent_id) = agent_id else {
        return Ok(None);
    };
    let Some(agent) = AiAgent::find(&mut *conn, agent_id).await? else {
        return Ok(None);
    };
    let humans: Vec<i32> = sqlx::query_scalar(
        "SELECT DISTINCT user_id FROM topic_allowed_users WHERE topic_id = $1 AND user_id > 0",
    )
    .bind(topic_id)
    .fetch_all(&mut *conn)
    .await?;
    if humans.is_empty() {
        return Ok(None);
    }
    for id in humans {
        let Some(user) = SessionUser::load(&mut *conn, id).await? else {
            continue;
        };
        let user = Guardian::for_user(&mut *conn, &user).await?;
        if !user.in_setting_groups(settings, "ai_bot_allowed_groups")?
            || !may_use(&user, settings, &agent)?
        {
            return Ok(None);
        }
    }
    Ok(Some(agent))
}

async fn set_topic_field(
    conn: &mut PgConnection,
    topic_id: i32,
    name: &str,
    value: Option<&str>,
) -> Result<(), AppError> {
    let kept: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT value FROM topic_custom_fields WHERE topic_id = $1 AND name = $2",
    )
    .bind(topic_id)
    .bind(name)
    .fetch_all(&mut *conn)
    .await?;
    if kept.len() == 1 && value.is_some() && kept[0].as_deref() == value {
        return Ok(());
    }
    if !kept.is_empty() {
        sqlx::query("DELETE FROM topic_custom_fields WHERE topic_id = $1 AND name = $2")
            .bind(topic_id)
            .bind(name)
            .execute(&mut *conn)
            .await?;
    }
    if let Some(value) = value {
        sqlx::query(
            "INSERT INTO topic_custom_fields (topic_id, name, value, created_at, updated_at) \
             VALUES ($1, $2, $3, clock_timestamp(), clock_timestamp())",
        )
        .bind(topic_id)
        .bind(name)
        .bind(value)
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// `on(:post_created)`: `Playground.schedule_reply`, as the user who wrote
/// the post.
pub async fn post_created(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    post_id: i32,
    requested: &Requested,
) -> Result<(), AppError> {
    if !enabled(ctx.settings)? {
        return Ok(());
    }
    let post: Option<Post> = sqlx::query_as(
        "SELECT p.id, p.topic_id, p.user_id, p.post_type, p.cooked, p.reply_to_post_number, \
                t.archetype = 'private_message' AS private_message, \
                EXISTS (SELECT 1 FROM post_custom_fields f WHERE f.post_id = p.id \
                          AND f.name = $2 AND btrim(f.value) <> '') AS bypassed \
         FROM posts p JOIN topics t ON t.id = p.topic_id WHERE p.id = $1",
    )
    .bind(post_id)
    .bind(BYPASS_AI_REPLY_CUSTOM_FIELD)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(post) = post else {
        return Ok(());
    };
    let Some(author_id) = post.user_id.filter(|id| *id > 0) else {
        return external_title::enqueue_for(conn, ctx, post.id).await;
    };
    if post.bypassed
        || matches!(
            post.post_type,
            post_types::SMALL_ACTION | post_types::MODERATOR_ACTION
        )
    {
        return Ok(());
    }
    let Some(author) = SessionUser::load(&mut *conn, author_id).await? else {
        return Ok(());
    };
    let user = Guardian::for_user(&mut *conn, &author).await?;
    let mut authorized = None;
    match schedule(&mut *conn, ctx, &post, &user, requested, &mut authorized).await {
        Ok(()) => Ok(()),
        Err(RouteError::App(error)) => Err(error),
        Err(RouteError::Refused { message, .. }) => {
            tracing::warn!(post_id, %message, "Unable to schedule AI reply");
            report_route_error(conn, ctx, &post, &message, authorized, &user).await
        }
    }
}

async fn schedule(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    post: &Post,
    user: &Guardian,
    requested: &Requested,
    authorized: &mut Option<i64>,
) -> Result<(), RouteError> {
    let settings = ctx.settings;
    let mentionables = mentionables(&mut *conn, settings, user, post.private_message).await?;
    let mut mentions: Vec<String> = crate::pretty_text::extract_mentions(&post.cooked)
        .map_err(AppError::from)?
        .iter()
        .map(|name| name.to_lowercase())
        .collect();
    let mut replied_to = None;
    if let Some(number) = post.reply_to_post_number {
        replied_to = sqlx::query_as::<_, (i32, String)>(
            "SELECT u.id, u.username_lower FROM posts p JOIN users u ON u.id = p.user_id \
             WHERE p.topic_id = $1 AND p.post_number = $2 AND p.deleted_at IS NULL",
        )
        .bind(post.topic_id)
        .bind(number)
        .fetch_optional(&mut *conn)
        .await?;
        mentions.extend(replied_to.iter().map(|(_, name)| name.clone()));
    }
    let mentioned = mentionables.iter().find(|a| mentions.contains(&a.username));
    let legacy_model = mentioned_legacy_model_id(&mut *conn, &mentions).await?;
    let topic_agent = topic_field(&mut *conn, post.topic_id, TOPIC_AI_AGENT_ID_FIELD).await?;
    let to_bot = replied_to.as_ref().is_some_and(|(id, _)| *id <= 0);
    if !post.private_message && mentioned.is_none() && legacy_model.is_none()
        || mentioned.is_none() && post.reply_to_post_number.is_some() && !to_bot
    {
        return Ok(());
    }

    let present = |id: &Option<String>| id.clone().filter(|id| !crate::ruby::is_blank(id));
    let (asked_agent, asked_model) = (
        present(&requested.agent_id),
        present(&requested.llm_model_id),
    );
    let wanted = asked_agent.as_ref().or(topic_agent.as_ref());
    let wanted = wanted.map_or(0, |id| crate::ruby::to_i(id));
    *authorized = mentionables
        .iter()
        .find(|a| a.agent.id == wanted)
        .or(mentioned)
        .map(|a| a.agent.id);
    let addressed = if let Some(id) = &asked_agent {
        agent_user_id(&mut *conn, id).await?
    } else if let Some(mentioned) = mentioned {
        Some(mentioned.user_id)
    } else if let Some(id) = &topic_agent {
        agent_user_id(&mut *conn, id).await?
    } else {
        None
    };
    let recipient = match addressed {
        Some(id) => Some(id),
        None if post.private_message => {
            legacy_recipient(&mut *conn, ctx, post.topic_id, &mentionables).await?
        }
        None => None,
    };
    let recipient: Option<i32> = sqlx::query_scalar("SELECT id FROM users WHERE id = $1")
        .bind(recipient)
        .fetch_optional(&mut *conn)
        .await?;
    if post.private_message && mentioned.is_none() && topic_agent.is_none() && recipient.is_none() {
        return Ok(());
    }

    let mentioned_id = mentioned.map(|a| a.agent.id);
    let model_id = asked_model
        .clone()
        .or(legacy_model.map(|id| id.to_string()));
    let route = Request {
        settings,
        i18n: ctx.i18n,
        user,
        modality: if post.private_message {
            Modality::PersonalMessage
        } else {
            Modality::TopicMention
        },
        agent_id: asked_agent
            .clone()
            .or(mentioned_id.map(|id| id.to_string()))
            .or(topic_agent.clone()),
        selection_source: if model_id.is_some() {
            Source::Request
        } else {
            Source::Topic
        },
        llm_model_id: model_id,
        topic_id: Some(post.topic_id),
        recipient_user_id: recipient,
        speaker_id: None,
        allow_general_fallback: true,
    }
    .resolve(&mut *conn)
    .await?;

    let topic_model = topic_field(&mut *conn, post.topic_id, TOPIC_AI_LLM_MODEL_ID_FIELD).await?;
    // Another agent asked for one turn leaves the conversation's own.
    let turn_only = asked_agent.is_none()
        && topic_agent
            .as_ref()
            .is_some_and(|id| mentioned_id.is_some_and(|m| m != crate::ruby::to_i(id)));
    normalize_topic(
        &mut *conn,
        post.topic_id,
        &route,
        asked_agent.is_some() || topic_agent.is_none(),
        asked_model.is_some()
            || asked_agent.is_some()
            || (topic_model.is_none() || route.replaced_topic_model) && !turn_only,
    )
    .await?;
    if post.private_message {
        let added = add_to_private_message(&mut *conn, post.topic_id, route.speaker_id).await?;
        if route.agent.external_bot && added {
            let watching =
                TopicUserAttr::NotificationLevel(notification_levels::WATCHING, PLUGIN_CHANGED);
            change_topic_user(
                ctx.bus,
                &mut *conn,
                route.speaker_id,
                post.topic_id,
                &[watching],
            )
            .await?;
        }
    }
    let Some((model, source)) = &route.model else {
        return Ok(());
    };
    // can_attach?
    if post.private_message && post.post_type != post_types::REGULAR
        || !user.in_setting_groups(settings, "ai_bot_allowed_groups")?
    {
        return Ok(());
    }
    let args = json!({
        "post_id": post.id,
        "bot_user_id": route.speaker_id,
        "agent_id": route.agent.id,
        "llm_model_id": model.id,
        "model_selection_source": source.as_str(),
        "authorization_user_id": user.user_id(),
    });
    crate::jobs::enqueue(conn, CREATE_AI_REPLY, args).await?;
    Ok(())
}

async fn agent_user_id(conn: &mut PgConnection, id: &str) -> Result<Option<i32>, sqlx::Error> {
    let found: Option<Option<i32>> =
        sqlx::query_scalar("SELECT user_id FROM ai_agents WHERE id = $1")
            .bind(crate::ruby::to_i(id))
            .fetch_optional(conn)
            .await?;
    Ok(found.flatten())
}

/// `mentioned_legacy_model_id`
async fn mentioned_legacy_model_id(
    conn: &mut PgConnection,
    mentions: &[String],
) -> Result<Option<i64>, sqlx::Error> {
    if mentions.is_empty() {
        return Ok(None);
    }
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT m.id FROM llm_models m JOIN users u ON u.id = m.user_id \
         WHERE u.username_lower = ANY($1)",
    )
    .bind(mentions)
    .fetch_all(conn)
    .await?;
    Ok(match ids[..] {
        [id] => Some(id),
        _ => None,
    })
}

/// `legacy_recipient_for`: the one bot taking part in a message from
/// before topics kept their agent.
async fn legacy_recipient(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    topic_id: i32,
    mentionables: &[AgentUser],
) -> Result<Option<i32>, RouteError> {
    let participants: Vec<i32> =
        sqlx::query_scalar("SELECT user_id FROM topic_allowed_users WHERE topic_id = $1")
            .bind(topic_id)
            .fetch_all(&mut *conn)
            .await?;
    let agents: BTreeSet<i32> = mentionables
        .iter()
        .map(|a| a.user_id)
        .filter(|id| participants.contains(id))
        .collect();
    let models: BTreeSet<i32> =
        sqlx::query_scalar("SELECT user_id FROM llm_models WHERE user_id = ANY($1)")
            .bind(&participants)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    let preferred = topic_field(conn, topic_id, BOT_USER_PREF_ID_CUSTOM_FIELD).await?;
    let preferred = preferred.and_then(|v| i32::try_from(crate::ruby::to_i(&v)).ok());
    if let Some(id) = preferred
        && agents.is_empty()
        && models.contains(&id)
    {
        return Ok(Some(id));
    }
    let all: Vec<i32> = agents.union(&models).copied().collect();
    match all[..] {
        [] => Ok(None),
        [id] => Ok(Some(id)),
        _ => {
            let key = if agents.is_empty() {
                "ambiguous_model"
            } else {
                "ambiguous_agent"
            };
            Err(conversation_route::refusal(
                ctx.i18n,
                "target_username",
                key,
            ))
        }
    }
}

/// `normalize_topic_route!`
async fn normalize_topic(
    conn: &mut PgConnection,
    topic_id: i32,
    route: &Route,
    persist_agent: bool,
    persist_model: bool,
) -> Result<(), AppError> {
    use sqlx::Connection;
    let mut tx = conn.begin().await?;
    sqlx::query("SELECT 1 FROM topics WHERE id = $1 FOR UPDATE")
        .bind(topic_id)
        .execute(&mut *tx)
        .await?;
    let agent_id = route.agent.id.to_string();
    if persist_agent {
        set_topic_field(&mut tx, topic_id, TOPIC_AI_AGENT_ID_FIELD, Some(&agent_id)).await?;
    }
    match &route.model {
        None => {
            let kept = topic_field(&mut tx, topic_id, TOPIC_AI_AGENT_ID_FIELD).await?;
            if kept.is_some_and(|id| crate::ruby::to_i(&id) == route.agent.id) {
                set_topic_field(&mut tx, topic_id, TOPIC_AI_LLM_MODEL_ID_FIELD, None).await?;
            }
        }
        Some((model, _)) if persist_model => {
            let id = model.id.to_string();
            set_topic_field(&mut tx, topic_id, TOPIC_AI_LLM_MODEL_ID_FIELD, Some(&id)).await?;
        }
        Some(_) => {}
    }
    tx.commit().await?;
    Ok(())
}

/// `report_route_error`: why there is no answer, said by the agent asked,
/// to one who may use it.
async fn report_route_error(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    post: &Post,
    details: &str,
    agent_id: Option<i64>,
    user: &Guardian,
) -> Result<(), AppError> {
    let settings = ctx.settings;
    let Some(agent_id) = agent_id else {
        return Ok(());
    };
    if !can_post(&mut *conn, settings, user, post.topic_id).await? {
        return Ok(());
    }
    let agent = agents_for(&mut *conn, settings, user)
        .await?
        .into_iter()
        .find(|a| a.id == agent_id);
    let allowed = agent.filter(|a| {
        if post.private_message {
            a.allow_personal_messages
        } else {
            a.allow_topic_mentions
        }
    });
    let Some(speaker_id) = allowed.and_then(|a| a.user_id) else {
        return Ok(());
    };
    let Some(speaker) = active_user(&mut *conn, speaker_id).await? else {
        return Ok(());
    };
    let guardian = Guardian::for_user(&mut *conn, &speaker).await?;
    if post.private_message && !can_post(&mut *conn, settings, &guardian, post.topic_id).await? {
        return Ok(());
    }
    let fields = vec![(POST_AI_AGENT_ID_FIELD.to_string(), agent_id.to_string())];
    tell_failure(
        Db::Conn(conn),
        ctx,
        &guardian,
        post.topic_id,
        details,
        fields,
    )
    .await
}

/// `User.find_by(id:)`, None for one not active.
pub async fn active_user(
    conn: &mut PgConnection,
    id: i32,
) -> Result<Option<SessionUser>, AppError> {
    let active: Option<bool> = sqlx::query_scalar("SELECT active FROM users WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    if active != Some(true) {
        return Ok(None);
    }
    Ok(SessionUser::load(conn, id).await?)
}

/// A post saying that there is no answer, and why.
pub async fn tell_failure(
    db: Db<'_>,
    ctx: &Ctx<'_>,
    speaker: &Guardian,
    topic_id: i32,
    details: &str,
    custom_fields: Vec<(String, String)>,
) -> Result<(), AppError> {
    let raw = t(
        ctx.i18n,
        "discourse_ai.ai_bot.reply_error",
        &[("details", details)],
    );
    let args = NewPost {
        raw,
        topic_id: Some(topic_id),
        skip_validations: true,
        skip_guardian: true,
        custom_fields,
        ..NewPost::default()
    };
    match Box::pin(create::create_with(db, ctx, speaker, args)).await? {
        Outcome::Created { .. } => Ok(()),
        other => Err(BotReplyError(format!("the failure was not told: {other:?}")).into()),
    }
}
