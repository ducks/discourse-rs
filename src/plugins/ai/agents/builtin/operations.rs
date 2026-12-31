//! The tools that run an MCP tool's operation (Tools::McpTool), under its
//! name and with its schema.

use serde_json::{Map, Value, json};

use super::{details, flag, forum_guardian};
use crate::AppError;
use crate::mcp::operations::{OperationError, Outcome, Reader, arguments};
use crate::mcp::operations::{groups, tag_groups, topics, users};
use crate::plugins::ai::agents::bot::{Found, Invocation, integer};
use crate::plugins::ai::agents::bot_context::BotContext;
use crate::plugins::ai::agents::runtime::RuntimeTool;
use crate::plugins::ai::completions::Cx;

pub(super) async fn run(
    cx: &Cx<'_>,
    call: &Invocation,
    context: &mut BotContext,
    class: &str,
) -> Result<Found, AppError> {
    let given = &call.parameters;
    let said = |name: &str| match given.get(name) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => crate::plugins::ai::ruby_inspect(other),
    };
    let args = ["post_id", "topic_id", "name", "username"].map(|name| (name, said(name)));
    let args = args.each_ref().map(|(name, value)| (*name, value.as_str()));
    let result = match outcome(cx, call, context, class).await {
        Ok(result) => result,
        Err(OperationError::Tool(said)) => refused(&said),
        Err(OperationError::InvalidAccess) => refused(&crate::plugins::ai::t(
            cx.i18n,
            "discourse_ai.ai_bot.groups.errors.not_allowed",
            &[],
        )),
        Err(OperationError::App(e)) => return Err(e),
    };
    Ok(Found {
        result,
        details: details(cx, call, &args),
        ..Found::default()
    })
}

/// `error_response`
fn refused(said: &str) -> Value {
    json!({ "status": "error", "error": said })
}

async fn outcome(cx: &Cx<'_>, call: &Invocation, context: &mut BotContext, class: &str) -> Outcome {
    let given = &call.parameters;
    if class == "SearchTagGroups" && !cx.settings.get("tagging_enabled")?.truthy() {
        // A saved call can run after an admin turned tagging off.
        let key = "discourse_ai.ai_bot.tag_groups.errors.unavailable";
        let said = crate::plugins::ai::t(cx.i18n, key, &[]);
        return Err(OperationError::Tool(said));
    }
    let mut conn = cx.pool.acquire().await?;
    let private = flag(call, "read_private");
    check(cx, call)?;
    let guardian = forum_guardian(&mut conn, context, private).await?;
    let mut reader = Reader {
        conn: &mut conn,
        config: cx.config,
        settings: cx.settings,
        i18n: cx.i18n,
        guardian: &guardian,
    };
    let number = |name: &str| given.get(name).map(integer);
    let text = |name: &str| {
        let value = given.get(name).and_then(Value::as_str);
        value.filter(|v| !crate::ruby::is_blank(v))
    };
    let reader = &mut reader;
    match class {
        "ListTopics" => topics::latest(reader, number("limit")).await,
        "ListLatestPosts" => {
            let replies_only = given.get("replies_only") == Some(&json!(true));
            topics::latest_posts(reader, number("before_post_id"), replies_only).await
        }
        "GetPostReplies" => {
            let mode = text("mode").unwrap_or("reply_ids");
            let after = number("after_post_number");
            topics::post_replies(reader, number("post_id").unwrap_or(0), mode, after).await
        }
        "GetTopicViewStats" => {
            let id = number("topic_id").unwrap_or(0);
            topics::view_stats(reader, id, text("from"), text("to")).await
        }
        "SearchTagGroups" => {
            let names = given.get("names").and_then(Value::as_array).map(|names| {
                let names = names.iter().filter_map(Value::as_str);
                names.map(str::to_string).collect::<Vec<_>>()
            });
            tag_groups::search(reader, text("q"), names.as_deref(), number("limit")).await
        }
        "GetGroup" => groups::read(reader, given).await,
        "ListGroups" => groups::list(reader, given).await,
        "ListGroupMembers" => groups::members(reader, given).await,
        "ListGroupPosts" => groups::posts(reader, given).await,
        "GetUser" => users::read(reader, given).await,
        "GetUserSummary" => users::summary(reader, given).await,
        "ListUserPosts" => users::posts(reader, given).await,
        "ListUserActions" => users::actions(reader, given).await,
        "ListDirectoryItems" => users::directory_items(reader, given).await,
        _ => Err(crate::Unsupported("an MCP operation (ROADMAP 202b6)").into()),
    }
}

/// `mcp_arguments`: the model's calls come unchecked.
fn check(cx: &Cx<'_>, call: &Invocation) -> Result<(), OperationError> {
    let RuntimeTool::Recorded(tool) = &call.tool else {
        return Ok(());
    };
    let schema = tool.signature.as_ref().map(|s| &s["json_schema"]);
    let Some(schema) = schema.filter(|s| !s.is_null()) else {
        return Ok(());
    };
    let given: Map<String, Value> = call.parameters.clone();
    let mut problems: Vec<String> = Vec::new();
    for problem in arguments::errors(schema, &Value::Object(given))?
        .into_iter()
        .take(5)
    {
        if !problems.contains(&problem) {
            problems.push(problem);
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(OperationError::Tool(crate::plugins::ai::t(
        cx.i18n,
        "discourse_ai.ai_bot.mcp_tool.invalid_arguments",
        &[("problems", &problems.join("; "))],
    )))
}
