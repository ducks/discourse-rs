//! `AiAgentsController#stream_reply`: POST .../ai-agents/stream-reply, a
//! question asked over the API in a user's name, answered by an agent as
//! it writes (src/plugins/ai/ai_bot/stream_reply.rs).

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, Uri, header};
use axum::response::Response;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::ai_agents::actor_of;
use super::ai_llms::{gate, load_settings, unprocessable, write_params};
use crate::i18n::I18n;
use crate::plugins::ai::agents::ai_agent::AiAgent;
use crate::plugins::ai::ai_bot::conversation_route::{Modality, Request, RouteError, Source};
use crate::plugins::ai::ai_bot::stream_reply::{Asked, Question, bot_membership_id, queue};
use crate::plugins::ai::ai_bot::stream_reply_tools::{
    MAX_TOOL_RESULTS, Resume, ToolResult, resume_state_exists, tool_result_id,
};
use crate::plugins::ai::completions::prompt::rails_json;
use crate::plugins::ai::completions::tool_definition::ToolDefinition;
use crate::plugins::ai::t;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported, params};

const MAX_CUSTOM_TOOLS: usize = 20;
const MAX_TOOL_DEFINITION_BYTES: usize = 10_000;
const MAX_TOOL_RESULT_BYTES: usize = 100 * 1024;

const AI_STREAM_CONVERSATION_UNIQUE_ID: &str = "ai-stream-conversation-unique-id";

/// A param as a string, None when it was not sent.
fn text(p: &Map<String, Value>, key: &str) -> Option<String> {
    p.get(key).and_then(params::scalar)
}

fn present(p: &Map<String, Value>, key: &str) -> Option<String> {
    text(p, key).filter(|v| !crate::ruby::is_blank(v))
}

/// `AiAgent.find_by(name:) || AiAgent.find_by(id:)`
async fn find_agent(
    conn: &mut PgConnection,
    p: &Map<String, Value>,
) -> Result<Option<AiAgent>, AppError> {
    if let Some(name) = present(p, "agent_name") {
        let id: Option<i64> =
            sqlx::query_scalar("SELECT id FROM ai_agents WHERE name = $1 ORDER BY id LIMIT 1")
                .bind(name)
                .fetch_optional(&mut *conn)
                .await?;
        if let Some(id) = id {
            return Ok(AiAgent::find(conn, id).await?);
        }
    }
    match present(p, "agent_id") {
        Some(id) => Ok(AiAgent::find(conn, crate::ruby::to_i(&id)).await?),
        None => Ok(None),
    }
}

/// `stage_user`: the user known by the caller's own id for them, made when
/// there is none yet.
async fn stage_user(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    unique_id: &str,
    preferred_username: Option<&str>,
) -> Result<Option<i32>, AppError> {
    let known: Option<Option<i32>> = sqlx::query_scalar(
        "SELECT u.id FROM user_custom_fields f LEFT JOIN users u ON u.id = f.user_id \
         WHERE f.name = $1 AND f.value = $2 ORDER BY f.id LIMIT 1",
    )
    .bind(AI_STREAM_CONVERSATION_UNIQUE_ID)
    .bind(unique_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(user_id) = known {
        return Ok(user_id);
    }
    let i18n = &state.i18n;
    let input = [Some(preferred_username.unwrap_or(unique_id))];
    let username = crate::users::name_suggester::suggest(
        &mut *conn, settings, i18n, &input, None, true, false,
    )
    .await?
    .ok_or(Unsupported("a staged user without a username"))?;
    let payloads = crate::web_hooks::Payloads {
        settings,
        i18n,
        config: &state.config,
    };
    let fields = [(
        AI_STREAM_CONVERSATION_UNIQUE_ID.to_string(),
        json!(unique_id),
    )];
    let user = crate::signup::NewUser {
        id: None,
        username: &username,
        name: None,
        email: &format!("{}@invalid.com", crate::accounts::random_hex()),
        password: None,
        trust_level: settings.get("default_trust_level")?.to_i() as i32,
        active: false,
        approved: false,
        approved_by_id: None,
        approval_recorded: true,
        admin: false,
        moderator: false,
        staged: true,
        interactive_bot: false,
        locale: None,
        ip: None,
        custom_fields: &fields,
    };
    let id = crate::signup::insert_user(conn, settings, &payloads, &user).await?;
    Ok(Some(id))
}

/// `value.blank?`
fn blank(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => crate::ruby::is_blank(s),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        Value::Bool(true) | Value::Number(_) => false,
    }
}

fn error(i18n: &I18n, key: &str, args: &[(&str, &str)]) -> String {
    t(i18n, &format!("discourse_ai.errors.{key}"), args)
}

/// `normalize_hash_param`
fn hash<'v>(i18n: &I18n, raw: &'v Value, key: &str) -> Result<&'v Map<String, Value>, String> {
    raw.as_object().ok_or_else(|| {
        let details = error(i18n, "expected_object", &[]);
        let args = [("key", key), ("details", details.as_str())];
        error(i18n, "invalid_stream_param", &args)
    })
}

/// `stream_reply_custom_tools`
fn custom_tools(i18n: &I18n, p: &Map<String, Value>) -> Result<Vec<ToolDefinition>, String> {
    let Some(raw) = p.get("custom_tools").filter(|v| !blank(v)) else {
        return Ok(Vec::new());
    };
    let invalid = |details: &str| error(i18n, "invalid_custom_tools", &[("details", details)]);
    let raw = raw
        .as_array()
        .ok_or_else(|| invalid(&error(i18n, "expected_array", &[])))?;
    if raw.len() > MAX_CUSTOM_TOOLS {
        let max = MAX_CUSTOM_TOOLS.to_string();
        return Err(error(i18n, "too_many_custom_tools", &[("max", &max)]));
    }
    let mut tools: Vec<ToolDefinition> = Vec::with_capacity(raw.len());
    let mut twice: Vec<String> = Vec::new();
    for tool in raw {
        let mut tool = hash(i18n, tool, "custom_tools")?.clone();
        // A form's empty array has an empty string in it.
        if let Some(Value::Array(parameters)) = tool.get_mut("parameters") {
            parameters.retain(|p| !blank(p));
        }
        let tool = ToolDefinition::from_hash(&tool).map_err(|e| invalid(&e.0))?;
        if rails_json(&tool.to_h()).len() > MAX_TOOL_DEFINITION_BYTES {
            let max = MAX_TOOL_DEFINITION_BYTES.to_string();
            return Err(error(
                i18n,
                "custom_tool_definition_too_large",
                &[("max", &max)],
            ));
        }
        if tools.iter().any(|t| t.name == tool.name) && !twice.contains(&tool.name) {
            twice.push(tool.name.clone());
        }
        tools.push(tool);
    }
    if !twice.is_empty() {
        let names = twice.join(", ");
        return Err(error(i18n, "duplicate_custom_tools", &[("names", &names)]));
    }
    Ok(tools)
}

/// `stream_reply_tool_results`
fn tool_results(i18n: &I18n, p: &Map<String, Value>) -> Result<Vec<ToolResult>, String> {
    let raw = match (p.get("tool_results"), p.get("tool_result")) {
        (Some(_), Some(_)) => return Err(error(i18n, "ambiguous_tool_results", &[])),
        (raw, None) | (None, raw) => raw,
    };
    let raw = match raw {
        None => return Ok(Vec::new()),
        Some(raw) if blank(raw) => return Ok(Vec::new()),
        Some(Value::Array(results)) => results.as_slice(),
        Some(one) => std::slice::from_ref(one),
    };
    if raw.len() > MAX_TOOL_RESULTS {
        let max = MAX_TOOL_RESULTS.to_string();
        return Err(error(i18n, "too_many_tool_results", &[("max", &max)]));
    }
    let invalid = |details: &str| error(i18n, "invalid_tool_results", &[("details", details)]);
    raw.iter()
        .map(|result| {
            let result = hash(i18n, result, "tool_results")?;
            let id = tool_result_id(result).ok_or_else(|| invalid("tool_call_id"))?;
            let content = match result.get("content") {
                None | Some(Value::Null) => return Err(invalid("content")),
                Some(content) => content.clone(),
            };
            let bytes = match &content {
                Value::String(s) => s.len(),
                other => rails_json(other).len(),
            };
            if bytes > MAX_TOOL_RESULT_BYTES {
                let max = MAX_TOOL_RESULT_BYTES.to_string();
                return Err(error(
                    i18n,
                    "tool_result_content_too_large",
                    &[("max", &max)],
                ));
            }
            Ok(ToolResult { id, content })
        })
        .collect()
}

pub async fn stream_reply(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = match write_params(&state, &method, &headers, &uri, &body) {
        Ok(p) => p,
        Err(r) => return Ok(*r),
    };
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let refuse = |key: &str| {
        let message = t(&state.i18n, &format!("discourse_ai.errors.{key}"), &[]);
        Ok(unprocessable(vec![message]))
    };
    let read = custom_tools(&state.i18n, &p).and_then(|t| Ok((t, tool_results(&state.i18n, &p)?)));
    let (tools, results) = match read {
        Ok(read) => read,
        Err(message) => return Ok(unprocessable(vec![message])),
    };
    if let Some(token) = present(&p, "resume_token") {
        // It may still go before its turn comes, which the stream tells.
        if !resume_state_exists(&mut conn, &token).await? {
            return refuse("invalid_stream_resume_token");
        }
        if results.is_empty() {
            return refuse("no_tool_results_specified");
        }
        let authorization_user_id = actor_of(&guardian)?;
        drop(conn);
        let resume = Resume {
            token,
            results,
            authorization_user_id,
        };
        return Ok(streamed(queue(state, Asked::Resume(resume))));
    }

    let Some(agent) = find_agent(&mut conn, &p).await? else {
        return refuse("agent_not_found");
    };
    if !agent.enabled {
        return refuse("agent_disabled");
    }
    if agent.external_bot {
        return Ok(super::search::invalid_access(&state));
    }
    let own_model: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM llm_models WHERE id = $1)")
            .bind(agent.default_llm_id)
            .fetch_one(&mut *conn)
            .await?;
    if !own_model && crate::ruby::is_blank(&settings.get("ai_default_llm_model")?.to_s()) {
        return refuse("no_default_llm");
    }
    let Some(query) = present(&p, "query") else {
        return refuse("no_query_specified");
    };
    let Some(bot_user_id) = agent.user_id else {
        return refuse("no_user_for_agent");
    };
    let user_id = if let Some(username) = text(&p, "username") {
        let username = crate::accounts::normalize_username(&username)?;
        let id: Option<i32> = sqlx::query_scalar("SELECT id FROM users WHERE username_lower = $1")
            .bind(username)
            .fetch_optional(&mut *conn)
            .await?;
        match id {
            Some(id) => id,
            None => return refuse("user_not_found"),
        }
    } else if let Some(unique_id) = text(&p, "user_unique_id") {
        let preferred = text(&p, "preferred_username");
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        let staged =
            stage_user(&mut tx, &state, &settings, &unique_id, preferred.as_deref()).await?;
        tx.commit().await?;
        match staged {
            Some(id) => id,
            None => return Ok(super::topics::not_found_response(&state)),
        }
    } else {
        return refuse("no_user_specified");
    };

    let topic_id = text(&p, "topic_id").map_or(0, |id| crate::ruby::to_i(&id));
    let topic_id = if topic_id > 0 {
        let id: Option<i32> =
            sqlx::query_scalar("SELECT id FROM topics WHERE id = $1 AND deleted_at IS NULL")
                .bind(topic_id)
                .fetch_optional(&mut *conn)
                .await?;
        let Some(id) = id else {
            return Ok(super::topics::not_found_response(&state));
        };
        // Else any participant's username would open an unrelated message.
        if bot_membership_id(&mut conn, id, user_id, bot_user_id)
            .await?
            .is_none()
        {
            return refuse("user_not_allowed");
        }
        Some(id)
    } else {
        None
    };

    let route = Request {
        settings: &settings,
        i18n: &state.i18n,
        user: &guardian,
        modality: Modality::Streaming,
        agent_id: Some(agent.id.to_string()),
        llm_model_id: None,
        topic_id: None,
        recipient_user_id: None,
        speaker_id: None,
        selection_source: Source::Snapshot,
        allow_general_fallback: false,
    }
    .resolve(&mut conn)
    .await;
    let route = match route {
        Ok(route) => route,
        Err(RouteError::Refused { message, .. }) => return Ok(unprocessable(vec![message])),
        Err(RouteError::App(error)) => return Err(error),
    };
    let Some((model, _)) = route.model else {
        return refuse("no_default_llm");
    };
    drop(conn);
    let chunks = queue(
        state,
        Asked::Question(Box::new(Question {
            agent: route.agent,
            model,
            speaker_id: route.speaker_id,
            user_id,
            topic_id,
            query,
            custom_instructions: text(&p, "custom_instructions").unwrap_or_default(),
            authorization_user_id: actor_of(&guardian)?,
            tools,
        })),
    );
    Ok(streamed(chunks))
}

/// `write_headers`; the server frames the chunks.
fn streamed(
    chunks: tokio::sync::mpsc::UnboundedReceiver<crate::plugins::ai::ai_bot::stream_reply::Chunk>,
) -> Response {
    let body = futures_util::stream::unfold(chunks, |mut chunks| async move {
        chunks.recv().await.map(|chunk| (chunk, chunks))
    });
    let mut response = Response::new(Body::from_stream(body));
    let h = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
        (header::CACHE_CONTROL, "no-cache, no-store, must-revalidate"),
        (header::CONNECTION, "close"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        // Compressed, the pieces would wait for one another.
        (header::CONTENT_ENCODING, "identity"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}
