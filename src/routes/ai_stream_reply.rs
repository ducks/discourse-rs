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
use crate::plugins::ai::agents::ai_agent::AiAgent;
use crate::plugins::ai::ai_bot::conversation_route::{Modality, Request, RouteError, Source};
use crate::plugins::ai::ai_bot::stream_reply::{Question, bot_membership_id, queue};
use crate::plugins::ai::t;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported, params};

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
    let given = |key: &str| match p.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !crate::ruby::is_blank(s),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(_) => true,
    };
    if [
        "custom_tools",
        "resume_token",
        "tool_results",
        "tool_result",
    ]
    .into_iter()
    .any(given)
    {
        return Err(Unsupported("tools the caller of stream_reply runs (ROADMAP 202b5d4)").into());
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
        Question {
            agent: route.agent,
            model,
            speaker_id: route.speaker_id,
            user_id,
            topic_id,
            query,
            custom_instructions: text(&p, "custom_instructions").unwrap_or_default(),
            authorization_user_id: actor_of(&guardian)?,
        },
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
