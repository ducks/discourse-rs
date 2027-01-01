//! Tools that wait for a person: `tool_requires_approval?` and
//! `enqueue_tool_for_approval` (lib/agents/bot.rb). What the model asked
//! for is kept as an AiToolAction, put in the review queue as a
//! ReviewableAiToolAction and shown in the reply as a card.
//!
//! In chat it is a message of its own, which is ROADMAP 202b7's.

use serde_json::{Value, json};
use sqlx::PgConnection;

use super::bot::Invocation;
use super::bot_context::BotContext;
use super::builtin::actions;
use super::runtime::{Agent, RuntimeTool};
use crate::plugins::ai::completions::Cx;
use crate::plugins::ai::t;
use crate::review::reviewables::{self, Flagger, NewScore};
use crate::web_hooks::Payloads;
use crate::{AppError, Unsupported};

/// `ReviewableScore.types[:needs_approval]`
const NEEDS_APPROVAL: i64 = 9;

/// The ported tools whose `requires_approval?` is true. One that is not
/// ported is refused when it is called, before anyone is asked about it.
fn asks(tool: &RuntimeTool) -> Option<&'static str> {
    let RuntimeTool::Recorded(tool) = tool else {
        return None;
    };
    let class = tool.class.strip_prefix("DiscourseAi::Agents::Tools::");
    class.and_then(actions::name_of)
}

/// `tool_requires_approval?(tool)`. The one agent with a limit to how many
/// a request may ask for is the admin assistant, which is not ported.
pub fn required(agent: &Agent, tool: &RuntimeTool) -> bool {
    asks(tool).is_some_and(|name| agent.row.require_approval || actions::mandatory(name))
}

/// `tool.validation_error`: what keeps a call from being asked about.
pub async fn invalid(
    cx: &Cx<'_>,
    call: &Invocation,
    context: &BotContext,
) -> Result<Option<Value>, AppError> {
    let Some(name) = asks(&call.tool) else {
        return Ok(None);
    };
    let mut conn = cx.pool.acquire().await?;
    let guardian = actions::asker(&mut conn, context, call).await?;
    actions::validation_error(
        &mut conn,
        cx.settings,
        cx.i18n,
        &guardian,
        name,
        &call.parameters,
    )
    .await
}

/// `enqueue_tool_for_approval`: the card for the reply, and the result the
/// model is told.
pub async fn enqueue(
    cx: &Cx<'_>,
    agent: &Agent,
    llm_model_id: i64,
    bot_user_id: i32,
    call: &Invocation,
    context: &BotContext,
) -> Result<(String, Value), AppError> {
    if context.channel_id.is_some() {
        return Err(Unsupported("tool approvals in chat (ROADMAP 202b7)").into());
    }
    let mut tx = cx.pool.begin().await?;
    let action_id: i64 = sqlx::query_scalar(
        "INSERT INTO ai_tool_actions (tool_name, tool_parameters, tool_options, ai_agent_id, \
                                      bot_user_id, post_id, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, clock_timestamp(), clock_timestamp()) RETURNING id",
    )
    .bind(&call.name)
    .bind(Value::Object(call.parameters.clone()))
    .bind(match &call.options {
        Value::Object(options) => json!(options),
        _ => json!({}),
    })
    .bind(agent.row.id)
    .bind(bot_user_id)
    .bind(context.post_id)
    .fetch_one(&mut *tx)
    .await?;
    let reader = context.guardian.as_ref().and_then(|g| g.user_id());
    let payload = json!({
        "agent_name": agent.row.name,
        "reason": call.parameters.get("reason"),
        "llm_model_id": llm_model_id,
        "chat_message_id": null,
        "context_post_ids": null,
        "visibility_user_id": reader.or(context.user.as_ref().map(|u| u.id)),
        "whisper": context.whisper_reply,
    });
    let reviewable_id = needs_review(
        cx,
        &mut tx,
        action_id,
        bot_user_id,
        context.post_id,
        payload,
    )
    .await?;
    tx.commit().await?;

    let notice = t(cx.i18n, "discourse_ai.ai_bot.tool_pending_approval", &[]);
    let card = format!(
        "{}\n\n<div data-ai-tool-approval-reviewable-id='{reviewable_id}'></div>\n\n",
        crate::email::notification::html_escape(&notice)
    );
    let result = json!({ "status": "pending_approval", "message": notice });
    Ok((card, result))
}

/// `ReviewableAiToolAction.needs_review!` and its score, which holds it in
/// the queue whatever the site's thresholds.
async fn needs_review(
    cx: &Cx<'_>,
    conn: &mut PgConnection,
    action_id: i64,
    bot_user_id: i32,
    post_id: Option<i64>,
    payload: Value,
) -> Result<i64, AppError> {
    // created_new!: the target post's topic and category.
    let place: Option<(i32, Option<i32>)> = sqlx::query_as(
        "SELECT t.id, t.category_id FROM posts p JOIN topics t ON t.id = p.topic_id \
         WHERE p.id = $1 AND p.deleted_at IS NULL AND t.deleted_at IS NULL",
    )
    .bind(post_id)
    .fetch_optional(&mut *conn)
    .await?;
    let hooks = Payloads {
        settings: cx.settings,
        i18n: cx.i18n,
        config: cx.config,
    };
    let reviewable = reviewables::create_tool_action(
        &mut *conn,
        &hooks,
        &reviewables::NewToolAction {
            action_id,
            created_by_id: bot_user_id,
            topic_id: place.map(|p| p.0),
            category_id: place.and_then(|p| p.1),
            payload,
        },
    )
    .await?;
    let system = Flagger {
        id: crate::avatar::SYSTEM_USER_ID,
        staff: true,
        trust_level: 4,
    };
    let score = NewScore {
        score_type: NEEDS_APPROVAL,
        created_at: crate::clock::now_naive(),
        take_action: false,
        reason: None,
        context: None,
        meta_topic_id: None,
    };
    // force_review:, ahead of the score's web hooks.
    sqlx::query("UPDATE reviewables SET force_review = TRUE WHERE id = $1")
        .bind(reviewable.id)
        .execute(&mut *conn)
        .await?;
    reviewables::add_score(conn, &hooks, &reviewable, &system, &score).await?;
    Ok(reviewable.id)
}
