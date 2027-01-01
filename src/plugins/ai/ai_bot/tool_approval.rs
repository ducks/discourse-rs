//! ReviewableAiToolAction (app/models/reviewable_ai_tool_action.rb): a tool
//! its bot waits to use, approved or rejected from the review queue or from
//! the card in the bot's reply. Approved, it runs as whoever approved it, in
//! the review's own transaction: a tool that fails leaves it waiting.
//!
//! Refused: approving while DSA statements are reported.

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::guardian::Guardian;
use crate::plugins::ai::agents::ai_agent::AiAgent;
use crate::plugins::ai::agents::bot::Tools;
use crate::plugins::ai::agents::builtin::actions::{self, Acting, Ran};
use crate::plugins::ai::agents::runtime::{Agent, sees_post};
use crate::plugins::ai::completions::Cx;
use crate::plugins::ai::completions::prompt::{Message, MessageType, rails_json};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::t;
use crate::posting::Ctx;
use crate::review::Outcome;
use crate::review::reviewables::{self, AI_TOOL_ACTION, PENDING};
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported};

use super::POST_AI_AGENT_AUTHORIZATION_USER_ID_FIELD;
use super::conversation_route::{agents_for, model_of_user};
use super::playground::{Playground, ReplyOptions};

/// `Jobs::ResumeAiToolApproval`
pub const RESUME: &str = "resume_ai_tool_approval";

const APPROVED: i32 = 1;
const REJECTED: i32 = 2;
/// `ReviewableHistory.types[:transitioned]`
const HISTORY_TRANSITIONED: i32 = 1;
/// `ReviewableScore.statuses`
const SCORE_AGREED: i32 = 1;
const SCORE_DISAGREED: i32 = 2;

/// The AiToolAction, `target`.
#[derive(sqlx::FromRow)]
pub struct ToolAction {
    pub tool_name: String,
    pub tool_parameters: Value,
    pub ai_agent_id: i64,
    pub bot_user_id: i32,
    pub post_id: Option<i32>,
    /// `ai_agent&.user_id`
    pub agent_user_id: Option<i32>,
}

impl ToolAction {
    pub async fn of(
        conn: &mut PgConnection,
        reviewable_id: i64,
    ) -> Result<Option<ToolAction>, sqlx::Error> {
        sqlx::query_as(
            "SELECT a.tool_name, a.tool_parameters, a.ai_agent_id, a.bot_user_id, a.post_id, \
                    agents.user_id AS agent_user_id \
             FROM reviewables r JOIN ai_tool_actions a ON a.id = r.target_id \
             LEFT JOIN ai_agents agents ON agents.id = a.ai_agent_id \
             WHERE r.id = $1 AND r.type = $2",
        )
        .bind(reviewable_id)
        .bind(AI_TOOL_ACTION)
        .fetch_optional(conn)
        .await
    }
}

/// What DiscourseAi::ReviewableExtensions adds to `Reviewable.viewable_by`
/// for one who is no admin: nothing of the tools only admins may allow, of
/// posts they may not review, or of whispers they do not see. `posts` is
/// their `reviewable_post_scope`.
pub fn viewable_clause(posts: &str, sees_whispers: bool) -> String {
    let mut clause = format!(
        "NOT (reviewables.type = '{AI_TOOL_ACTION}' AND NOT reviewables.reviewable_by_moderator) \
         AND NOT EXISTS (SELECT 1 FROM ai_tool_actions \
           WHERE reviewables.type = '{AI_TOOL_ACTION}' \
             AND ai_tool_actions.id = reviewables.target_id \
             AND ai_tool_actions.post_id IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM posts WHERE {posts} AND posts.id = ai_tool_actions.post_id))"
    );
    if !sees_whispers {
        clause.push_str(&format!(
            " AND NOT (reviewables.type = '{AI_TOOL_ACTION}' \
               AND COALESCE(reviewables.payload ->> 'whisper', 'false') = 'true')"
        ));
    }
    clause
}

/// `ensure_inline_post_contains_approval!`: the post is the bot's, in the
/// conversation, and holds the card.
async fn holds_card(
    conn: &mut PgConnection,
    reviewable_id: i64,
    topic_id: Option<i32>,
    action: Option<&ToolAction>,
    post_id: i64,
) -> Result<bool, sqlx::Error> {
    let speakers: Vec<i32> = action
        .into_iter()
        .flat_map(|a| [Some(a.bot_user_id), a.agent_user_id])
        .flatten()
        .collect();
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT raw FROM posts WHERE id = $1 AND topic_id = $2 AND user_id = ANY($3) \
           AND deleted_at IS NULL",
    )
    .bind(post_id)
    .bind(topic_id)
    .bind(&speakers)
    .fetch_optional(conn)
    .await?;
    let marker = format!("data-ai-tool-approval-reviewable-id='{reviewable_id}'");
    Ok(raw.is_some_and(|raw| raw.contains(&marker)))
}

/// `Reviewable#perform` of one the performer may view.
pub async fn perform(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    reviewable_id: i64,
    action_id: &str,
    version: i64,
    post_id: Option<i64>,
) -> Result<Outcome, AppError> {
    let Some(user) = guardian.user() else {
        return Ok(Outcome::Forbidden);
    };
    let (status, topic_id): (i32, Option<i32>) =
        sqlx::query_as("SELECT status, topic_id FROM reviewables WHERE id = $1")
            .bind(reviewable_id)
            .fetch_one(&mut *conn)
            .await?;
    let approved = match action_id {
        "approve" => true,
        "reject" => false,
        _ => return Ok(Outcome::Forbidden),
    };
    if status != PENDING {
        return Ok(Outcome::Forbidden);
    }
    // increment_version!, which also holds the row: of two who decide at
    // once, the second finds another version.
    let bumped: Option<i32> = sqlx::query_scalar(
        "UPDATE reviewables SET version = version + 1 WHERE id = $1 AND version = $2 \
         RETURNING version",
    )
    .bind(reviewable_id)
    .bind(version as i32)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(new_version) = bumped else {
        return Ok(Outcome::Conflict);
    };
    let action = ToolAction::of(&mut *conn, reviewable_id).await?;
    if let Some(post_id) = post_id
        && !holds_card(
            &mut *conn,
            reviewable_id,
            topic_id,
            action.as_ref(),
            post_id,
        )
        .await?
    {
        return Ok(Outcome::Forbidden);
    }
    // ensure_performed_by_is_a_real_person!
    if user.id <= 0 {
        return Ok(Outcome::Forbidden);
    }

    let mut result = Value::Null;
    if approved {
        if ctx.settings.get("dsa_reporting_enabled")?.truthy() {
            return Err(Unsupported("DSA statements of a bot's approved tools").into());
        }
        // build_tool!: what it is to run, and by whom, still there.
        let Some(action) = &action else {
            return Ok(Outcome::Forbidden);
        };
        let bot: Option<i32> = sqlx::query_scalar("SELECT id FROM users WHERE id = $1")
            .bind(action.bot_user_id)
            .fetch_optional(&mut *conn)
            .await?;
        let Some(bot) = bot else {
            return Ok(Outcome::Forbidden);
        };
        let nothing = Map::new();
        let parameters = action.tool_parameters.as_object().unwrap_or(&nothing);
        let ran = actions::run(
            &mut *conn,
            ctx,
            guardian,
            bot,
            &action.tool_name,
            parameters,
            Some(reviewable_id),
        )
        .await?;
        let ran = match ran {
            Ran::Answered(ran) => ran,
            Ran::Forbidden => return Ok(Outcome::Forbidden),
            Ran::Invalid(errors) => return Ok(Outcome::RecordInvalid(errors)),
            Ran::RateLimited(refused) => return Ok(Outcome::RateLimited(refused)),
        };
        // ensure_tool_succeeded!
        if ran["status"] == "error" {
            let unknown = "discourse_ai.reviewables.ai_tool_action.execution_error_unknown";
            let error = match ran["error"].as_str().filter(|e| !crate::ruby::is_blank(e)) {
                Some(error) => error.to_string(),
                None => t(ctx.i18n, unknown, &[]),
            };
            let key = "discourse_ai.reviewables.ai_tool_action.execution_error";
            return Ok(Outcome::Refused(t(ctx.i18n, key, &[("error", &error)])));
        }
        result = ran;
    }

    // resolution_result: from the card, the reply goes on.
    if let Some(post_id) = post_id {
        let continuation = json!({ "post_id": post_id, "tool_result": result });
        sqlx::query(
            "UPDATE reviewables \
             SET payload = (COALESCE(payload::jsonb, '{}') || jsonb_build_object('continuation', $2::jsonb))::json \
             WHERE id = $1",
        )
        .bind(reviewable_id)
        .bind(&continuation)
        .execute(&mut *conn)
        .await?;
        crate::jobs::enqueue(
            &mut *conn,
            RESUME,
            json!({ "reviewable_id": reviewable_id }),
        )
        .await?;
    }
    settle(&mut *conn, ctx, guardian, reviewable_id, topic_id, approved).await?;
    crate::jobs::enqueue(
        &mut *conn,
        "notify_reviewable",
        json!({
            "reviewable_id": reviewable_id,
            "performing_username": user.username,
            "updated_reviewable_ids": [reviewable_id],
        }),
    )
    .await?;
    let (count, unseen) = reviewables::staff_counts(&mut *conn, ctx.settings, guardian).await?;
    Ok(Outcome::Done(json!({
        "reviewable_perform_result": {
            "success": true,
            "remove_reviewable_ids": [reviewable_id],
            "version": new_version,
            "reviewable_count": count,
            "unseen_reviewable_count": unseen,
        }
    })))
}

/// `transition_to(status, performed_by)`
async fn settle(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    id: i64,
    topic_id: Option<i32>,
    approved: bool,
) -> Result<(), AppError> {
    let by = guardian
        .user()
        .ok_or(Unsupported("settling a tool approval anonymously"))?;
    if let Some(topic_id) = topic_id {
        crate::reviewable_claims::release_manual_claim(&mut *conn, ctx, topic_id, by).await?;
    }
    let (status, score) = if approved {
        (APPROVED, SCORE_AGREED)
    } else {
        (REJECTED, SCORE_DISAGREED)
    };
    sqlx::query("UPDATE reviewables SET status = $2, updated_at = clock_timestamp() WHERE id = $1")
        .bind(id)
        .bind(status)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO reviewable_histories (reviewable_id, reviewable_history_type, status, created_by_id, \
                                           edited, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, NULL, clock_timestamp(), clock_timestamp())",
    )
    .bind(id)
    .bind(HISTORY_TRANSITIONED)
    .bind(status)
    .bind(by.id)
    .execute(&mut *conn)
    .await?;
    let hooks = crate::web_hooks::Payloads {
        settings: ctx.settings,
        i18n: ctx.i18n,
        config: ctx.config,
    };
    crate::web_hooks::enqueue_reviewable_hooks(
        &mut *conn,
        &hooks,
        "reviewable_transitioned_to",
        id,
    )
    .await?;
    sqlx::query(
        "UPDATE reviewable_scores SET status = $2, reviewed_by_id = $3, reviewed_at = clock_timestamp() \
         WHERE reviewable_id = $1 AND status IN ($4, $5)",
    )
    .bind(id)
    .bind(score)
    .bind(by.id)
    .bind(PENDING)
    .bind(SCORE_DISAGREED)
    .execute(conn)
    .await?;
    Ok(())
}

/// Jobs::ResumeAiToolApproval's `custom_instructions`.
const RESUMED: &str = "You are continuing after a human resolved a tool approval request.
The final message contains the decision and the actual tool result as JSON data.
If approved, the tool has already executed: use its result and do not execute it again.
If rejected, the tool was not executed: acknowledge the decision and do not retry it or
perform an equivalent action through another tool. Continue any remaining permitted work,
or ask the user how to proceed if the rejected action was necessary.
Subsequent actions still require their normal approvals.";

/// `Jobs::ResumeAiToolApproval`: the reply the card is in goes on, told what
/// was decided.
pub async fn resume(state: &AppState, args: &Value) -> Result<(), AppError> {
    resume_with(state, args, &Acting { state }).await
}

pub async fn resume_with(
    state: &AppState,
    args: &Value,
    tools: &dyn Tools,
) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if !crate::plugins::ai::enabled(&settings)? || !settings.get("ai_bot_enabled")?.truthy() {
        return Ok(());
    }
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = Ctx {
        host: &host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let cx = Cx {
        pool: &state.pool,
        config: &state.config,
        settings: &settings,
        i18n: &state.i18n,
    };
    let Some(reviewable_id) = args["reviewable_id"].as_i64() else {
        return Ok(());
    };
    let decided: Option<(i32, Option<i32>, Value)> = sqlx::query_as(
        "SELECT status, topic_id, COALESCE(payload::jsonb, '{}') FROM reviewables \
         WHERE id = $1 AND type = $2 AND status IN ($3, $4)",
    )
    .bind(reviewable_id)
    .bind(AI_TOOL_ACTION)
    .bind(APPROVED)
    .bind(REJECTED)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((status, topic_id, payload)) = decided else {
        return Ok(());
    };
    let Some(action) = ToolAction::of(&mut conn, reviewable_id).await? else {
        return Ok(());
    };
    let post_id: Option<i32> = sqlx::query_scalar(
        "SELECT p.id FROM posts p JOIN topics t ON t.id = p.topic_id \
         WHERE p.id = $1 AND p.topic_id = $2 AND p.deleted_at IS NULL AND t.deleted_at IS NULL",
    )
    .bind(payload["continuation"]["post_id"].as_i64())
    .bind(topic_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(post_id) = post_id else {
        return Ok(());
    };
    let authorized: Option<String> = sqlx::query_scalar(
        "SELECT value FROM post_custom_fields WHERE post_id = $1 AND name = $2 ORDER BY id LIMIT 1",
    )
    .bind(post_id)
    .bind(POST_AI_AGENT_AUTHORIZATION_USER_ID_FIELD)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    let authorized = match authorized.filter(|id| !crate::ruby::is_blank(id)) {
        Some(id) => i32::try_from(crate::ruby::to_i(&id)).ok(),
        None => sqlx::query_scalar("SELECT user_id FROM posts WHERE id = $1")
            .bind(action.post_id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten(),
    };
    let Some(user) = person_who_sees(&cx, &mut conn, authorized, post_id).await? else {
        return Ok(());
    };
    // Never the authorization user in their place: one who retries may see
    // more than who asked.
    let reader = payload["visibility_user_id"]
        .as_i64()
        .and_then(|id| i32::try_from(id).ok());
    let Some(reader) = person_who_sees(&cx, &mut conn, reader, post_id).await? else {
        return Ok(());
    };
    let guardian = Guardian::for_user(&mut conn, &user).await?;
    let agent = agents_for(&mut conn, &settings, &guardian)
        .await?
        .into_iter()
        .find(|a| a.id == action.ai_agent_id);
    let Some(row) = agent else {
        return Ok(());
    };
    let Some(speaker) = SessionUser::load(&mut conn, action.bot_user_id).await? else {
        return Ok(());
    };
    let Some(model) = model_for(&mut conn, &settings, &payload, &row, speaker.id).await? else {
        return Err(Unsupported("resuming a tool approval without a model").into());
    };
    let agent = Agent::load(&cx, &mut conn, row).await?;
    // Once alone, though the job runs twice.
    let started = sqlx::query(
        "UPDATE reviewables \
         SET payload = (payload::jsonb || jsonb_build_object('continuation_started_at', $2::text))::json, \
             updated_at = clock_timestamp() \
         WHERE id = $1 AND COALESCE(payload ->> 'continuation_started_at', '') = ''",
    )
    .bind(reviewable_id)
    .bind(crate::clock::now().format("%Y-%m-%dT%H:%M:%SZ").to_string())
    .execute(&mut *conn)
    .await?;
    drop(conn);
    if started.rows_affected() == 0 {
        return Ok(());
    }

    let decision = json!({
        "tool": action.tool_name,
        "parameters": action.tool_parameters,
        "decision": if status == APPROVED { "approved" } else { "rejected" },
        "result": payload["continuation"]["tool_result"],
    });
    let playground = Playground {
        state,
        ctx: &ctx,
        agent: &agent,
        model: &model,
        speaker: &speaker,
        tools,
    };
    let options = ReplyOptions {
        existing_reply_post_id: Some(post_id),
        authorization_user_id: Some(user.id),
        visibility_user: &reader,
        attributed_user: Some(&user),
        custom_instructions: Some(RESUMED.to_string()),
        additional_messages: vec![Message::new(MessageType::User, rails_json(&decision))],
        append: true,
        add_user_to_pm: true,
        auto_title: false,
        partials: None,
    };
    playground.reply_to(post_id, &options).await?;
    Ok(())
}

/// The user, when they are a person who sees the post.
async fn person_who_sees(
    cx: &Cx<'_>,
    conn: &mut PgConnection,
    user_id: Option<i32>,
    post_id: i32,
) -> Result<Option<SessionUser>, AppError> {
    let Some(user_id) = user_id.filter(|id| *id > 0) else {
        return Ok(None);
    };
    let Some(user) = SessionUser::load(&mut *conn, user_id).await? else {
        return Ok(None);
    };
    let guardian = Guardian::for_user(&mut *conn, &user).await?;
    let sees = sees_post(cx, conn, &guardian, post_id.into()).await?;
    Ok(sees.then_some(user))
}

/// Bot#initialize's model: the one the request was made with, else the
/// bot's, else the agent's or the site's.
async fn model_for(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    payload: &Value,
    agent: &AiAgent,
    bot_user_id: i32,
) -> Result<Option<LlmModel>, AppError> {
    if let Some(id) = payload["llm_model_id"].as_i64()
        && let Some(model) = LlmModel::find(&mut *conn, id).await?
    {
        return Ok(Some(model));
    }
    let id = match model_of_user(&mut *conn, bot_user_id).await? {
        Some(id) => id,
        None => match agent.default_llm_id {
            Some(id) => id,
            None => settings.get("ai_default_llm_model")?.to_i(),
        },
    };
    Ok(LlmModel::find(conn, id).await?)
}
