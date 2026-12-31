//! The tools that change the forum, as the user the agent answers or, once
//! approved, as the one who approved them.

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::Builtin;
use crate::guardian::Guardian;
use crate::plugins::ai::agents::bot::{Found, Invocation, Tools};
use crate::plugins::ai::agents::bot_context::BotContext;
use crate::plugins::ai::agents::runtime::RuntimeTool;
use crate::plugins::ai::completions::Cx;
use crate::plugins::ai::t;
use crate::posting::Ctx;
use crate::session::current::SessionUser;
use crate::topic_status::{self, Status, StatusOpts};
use crate::{AppError, AppState, Unsupported};

/// `error_response(message)`
fn error(message: &str) -> Value {
    json!({ "status": "error", "error": message })
}

/// Ruby's `!!value`
fn truthy(parameters: &Map<String, Value>, name: &str) -> bool {
    !matches!(
        parameters.get(name),
        None | Some(Value::Null | Value::Bool(false))
    )
}

/// Runs the tool called `name`; None when no ported one is.
pub async fn run(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    acting_user_id: i32,
    name: &str,
    parameters: &Map<String, Value>,
) -> Result<Option<Value>, AppError> {
    match name {
        "close_topic" => close_topic(conn, ctx, guardian, acting_user_id, parameters)
            .await
            .map(Some),
        _ => Ok(None),
    }
}

/// Tools::CloseTopic. The topic is closed by the bot, for whoever
/// `guardian` is.
async fn close_topic(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    acting_user_id: i32,
    parameters: &Map<String, Value>,
) -> Result<Value, AppError> {
    let say = |key: &str| {
        t(
            ctx.i18n,
            &format!("discourse_ai.ai_bot.close_topic.{key}"),
            &[],
        )
    };
    let id = i32::try_from(super::int(parameters, "topic_id")).ok();
    let found: Option<i32> =
        sqlx::query_scalar("SELECT id FROM topics WHERE id = $1 AND deleted_at IS NULL")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(topic_id) = found else {
        return Ok(error(&say("errors.not_found")));
    };
    let topic = crate::topic_guardian::TopicCtx::load(&mut *conn, ctx.settings, guardian, topic_id)
        .await?
        .ok_or(Unsupported("loading a topic a bot closes"))?;
    let secure = guardian
        .secure_category_ids(&mut *conn, ctx.settings)
        .await?;
    let can_see = guardian.can_see_topic(ctx.settings, &topic, true, &secure)?;
    if !guardian.can_perform_action_available_to_group_moderators(ctx.settings, can_see)? {
        return Ok(error(&say("errors.not_allowed")));
    }
    let reason = parameters.get("reason").and_then(Value::as_str);
    let reason = reason.unwrap_or_default().trim();
    if crate::ruby::is_blank(reason) {
        return Ok(error(&say("errors.no_reason")));
    }
    let opts = StatusOpts {
        message: truthy(parameters, "public_reason").then_some(reason),
        updater_only: true,
        ..StatusOpts::default()
    };
    let closed = truthy(parameters, "closed");
    topic_status::apply(
        conn,
        ctx,
        topic_id,
        acting_user_id,
        Status::Closed,
        closed,
        &opts,
    )
    .await?;
    Ok(json!({ "status": "success", "message": say("success") }))
}

/// The site's own tools with those that change it, which take the app's
/// state.
pub struct Acting<'a> {
    pub state: &'a AppState,
}

impl Tools for Acting<'_> {
    fn summary(&self, cx: &Cx<'_>, call: &Invocation) -> String {
        Builtin.summary(cx, call)
    }

    fn invoke<'t>(
        &'t self,
        cx: &'t Cx<'_>,
        call: &'t Invocation,
        context: &'t mut BotContext,
        progress: super::OnProgress<'t>,
    ) -> BoxFuture<'t, Result<Found, AppError>> {
        let class = match &call.tool {
            RuntimeTool::Recorded(tool) => tool.class.strip_prefix("DiscourseAi::Agents::Tools::"),
            RuntimeTool::Custom(_) => None,
        };
        let Some("CloseTopic") = class else {
            return Builtin.invoke(cx, call, context, progress);
        };
        Box::pin(async move {
            let host = crate::pretty_text::Host::from_state(self.state);
            let ctx = Ctx {
                host: &host,
                settings: cx.settings,
                config: cx.config,
                i18n: cx.i18n,
                bus: &self.state.bus,
            };
            let mut tx = cx.pool.begin().await?;
            // The bot itself, when it answers no one.
            let user = match &context.user {
                Some(user) => user.clone(),
                None => SessionUser::load(&mut tx, call.bot_user_id)
                    .await?
                    .ok_or(Unsupported("a bot without its user"))?,
            };
            let guardian = Guardian::for_user(&mut tx, &user).await?;
            let result = run(
                &mut tx,
                &ctx,
                &guardian,
                call.bot_user_id,
                "close_topic",
                &call.parameters,
            )
            .await?;
            tx.commit().await?;
            let filled = |name: &str| match call.parameters.get(name) {
                Some(Value::String(s)) => s.clone(),
                None | Some(Value::Null) => String::new(),
                Some(other) => other.to_string(),
            };
            let (topic_id, closed) = (filled("topic_id"), filled("closed"));
            Ok(Found {
                details: super::details(cx, call, &[("topic_id", &topic_id), ("closed", &closed)]),
                result: result.unwrap_or_default(),
                ..Found::default()
            })
        })
    }
}
