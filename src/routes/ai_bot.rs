//! discourse-ai's AiBot::BotController
//! (app/controllers/discourse_ai/ai_bot/bot_controller.rb): stopping a
//! reply being written and asking for it again. Its other actions are
//! ROADMAP 202b5c's.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::session::{bad_csrf, csrf_ok};
use crate::params;
use crate::plugins::ai::ai_bot::conversation_route::topic_field;
use crate::plugins::ai::ai_bot::playground::{ai_response, cancel_key, historical_bot_user_ids};
use crate::plugins::ai::ai_bot::schedule::CREATE_AI_REPLY;
use crate::plugins::ai::ai_bot::{
    POST_AI_AGENT_AUTHORIZATION_USER_ID_FIELD, POST_AI_AGENT_ID_FIELD, POST_AI_LLM_MODEL_ID_FIELD,
    TOPIC_AI_AGENT_ID_FIELD,
};
use crate::plugins::post_voting::votes::can_see_post;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::topic_guardian::PostCtx;
use crate::{AppError, AppState};

const BASE: &str = "/discourse-ai/ai-bot";
/// `Agent.system_agents[General]`
const GENERAL: i64 = -1;

type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;

/// What both actions check first: the post, with its topic's id, for one
/// allowed to talk to the bot who can see it.
async fn visible_post(
    state: &AppState,
    tx: &mut Tx<'_>,
    settings: &SiteSettings,
    guardian: &crate::guardian::Guardian,
    raw_id: &str,
) -> Result<Result<(i32, i32), Response>, AppError> {
    // requires_plugin, requires_login
    if !crate::plugins::ai::enabled(settings)? {
        return Ok(Err(super::topics::not_found_response(state)));
    }
    if guardian.is_anonymous() {
        return Ok(Err(super::login_required::not_logged_in(state)));
    }
    if !settings.get("ai_bot_enabled")?.truthy()
        || !guardian.in_setting_groups(settings, "ai_bot_allowed_groups")?
    {
        return Ok(Err(super::search::invalid_access(state)));
    }
    let id = i32::try_from(crate::ruby::to_i(raw_id)).unwrap_or(0);
    let topic_id: Option<i32> =
        sqlx::query_scalar("SELECT topic_id FROM posts WHERE id = $1 AND deleted_at IS NULL")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
    let Some(topic_id) = topic_id else {
        return Ok(Err(super::topics::not_found_response(state)));
    };
    if !sees(tx, settings, guardian, id, topic_id).await? {
        return Ok(Err(super::search::invalid_access(state)));
    }
    Ok(Ok((id, topic_id)))
}

/// `guardian.can_see?(post)`
async fn sees(
    tx: &mut Tx<'_>,
    settings: &SiteSettings,
    guardian: &crate::guardian::Guardian,
    id: i32,
    topic_id: i32,
) -> Result<bool, AppError> {
    let Some(post) = PostCtx::load(tx, id).await? else {
        return Ok(false);
    };
    let seen = can_see_post(tx, settings, guardian, &post, topic_id).await?;
    Ok(seen.is_some_and(|(_, can_see)| can_see))
}

fn csrf(state: &AppState, headers: &HeaderMap, uri: &Uri, body: &Bytes) -> bool {
    let p: Map<String, Value> = params::parse(uri.query(), headers, body);
    let pairs: Vec<(String, String)> = p
        .iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect();
    csrf_ok(state, headers, &pairs, uri.path(), "POST")
}

/// POST /discourse-ai/ai-bot/post/:post_id/stop-streaming
pub async fn stop_streaming(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(post_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    if !csrf(&state, &headers, &uri, &body) {
        return Ok(bad_csrf());
    }
    let mut tx = state.pool.begin().await?;
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    let (id, _) = match visible_post(&state, &mut tx, &settings, &guardian, &post_id).await? {
        Ok(post) => post,
        Err(refused) => return Ok(refused),
    };
    sqlx::query("DELETE FROM discourse_rs.cached_values WHERE key = $1")
        .bind(cancel_key(id))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({})).into_response())
}

/// POST /discourse-ai/ai-bot/post/:post_id/retry
pub async fn retry(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(post_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    if !csrf(&state, &headers, &uri, &body) {
        return Ok(bad_csrf());
    }
    let mut tx = state.pool.begin().await?;
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    let (id, topic_id) = match visible_post(&state, &mut tx, &settings, &guardian, &post_id).await?
    {
        Ok(post) => post,
        Err(refused) => return Ok(refused),
    };
    if !ai_response(&mut tx, id).await? {
        return Ok(super::search::invalid_parameters(&state, "post_id"));
    }
    // find_prompt_post
    let bots = historical_bot_user_ids(&mut tx, Some(topic_id)).await?;
    let prompt: Option<i32> = sqlx::query_scalar(
        "SELECT p.id FROM posts p JOIN posts reply ON reply.id = $1 \
         WHERE p.topic_id = reply.topic_id AND p.post_number < reply.post_number \
           AND p.deleted_at IS NULL AND p.user_id <> ALL($2) \
         ORDER BY p.post_number DESC LIMIT 1",
    )
    .bind(id)
    .bind(&bots)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(prompt) = prompt else {
        return Ok(super::topics::not_found_response(&state));
    };
    if !sees(&mut tx, &settings, &guardian, prompt, topic_id).await? {
        return Ok(super::search::invalid_access(&state));
    }

    let agent_id = retry_agent_id(&mut tx, id, topic_id).await?;
    let (bot_user_id, starter): (Option<i32>, Option<i32>) = sqlx::query_as(
        "SELECT p.user_id, t.user_id FROM posts p JOIN topics t ON t.id = p.topic_id \
         WHERE p.id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let external: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_agents WHERE external_bot AND (id = $1 OR user_id = $2))",
    )
    .bind(agent_id)
    .bind(bot_user_id)
    .fetch_one(&mut *tx)
    .await?;
    if external {
        return Ok(super::search::invalid_parameters(&state, "post_id"));
    }
    let authorization = post_field(&mut tx, id, POST_AI_AGENT_AUTHORIZATION_USER_ID_FIELD)
        .await?
        .map(|id| crate::ruby::to_i(&id))
        .or(starter.map(i64::from));
    let Some(authorization) = authorization else {
        return Ok(super::search::invalid_access(&state));
    };
    let mut args = json!({
        "post_id": prompt,
        "bot_user_id": bot_user_id,
        "agent_id": agent_id,
        "authorization_user_id": authorization,
        "visibility_user_id": guardian.user_id(),
        "reply_post_id": id,
    });
    let model_id = post_field(&mut tx, id, POST_AI_LLM_MODEL_ID_FIELD)
        .await?
        .map(|id| crate::ruby::to_i(&id));
    if let Some(model_id) = model_id.filter(|id| *id != 0) {
        args["llm_model_id"] = json!(model_id);
    }
    crate::jobs::enqueue(&mut tx, CREATE_AI_REPLY, args).await?;
    tx.commit().await?;
    Ok(Json(json!({"success": "OK"})).into_response())
}

/// A post's custom field, None when blank.
async fn post_field(
    tx: &mut Tx<'_>,
    post_id: i32,
    name: &str,
) -> Result<Option<String>, sqlx::Error> {
    let value: Option<Option<String>> = sqlx::query_scalar(
        "SELECT value FROM post_custom_fields WHERE post_id = $1 AND name = $2 ORDER BY id LIMIT 1",
    )
    .bind(post_id)
    .bind(name)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(value.flatten().filter(|v| !crate::ruby::is_blank(v)))
}

/// `retry_agent_id`: the reply's agent, else its topic's, by id or by the
/// name old topics kept, else the general one.
async fn retry_agent_id(tx: &mut Tx<'_>, reply: i32, topic_id: i32) -> Result<i64, sqlx::Error> {
    if let Some(id) = post_field(tx, reply, POST_AI_AGENT_ID_FIELD).await? {
        return Ok(crate::ruby::to_i(&id));
    }
    if let Some(id) = topic_field(tx, topic_id, TOPIC_AI_AGENT_ID_FIELD).await? {
        return Ok(crate::ruby::to_i(&id));
    }
    let mut named = None;
    if let Some(name) = topic_field(tx, topic_id, "ai_agent").await? {
        named = sqlx::query_scalar("SELECT id FROM ai_agents WHERE name = $1 LIMIT 1")
            .bind(name)
            .fetch_optional(&mut **tx)
            .await?;
    }
    Ok(named.unwrap_or(GENERAL))
}

pub(crate) fn routes(mut router: axum::Router<AppState>) -> axum::Router<AppState> {
    use axum::routing::post;
    for suffix in ["", ".json"] {
        router = router
            .route(
                &format!("{BASE}/post/{{post_id}}/stop-streaming{suffix}"),
                post(stop_streaming),
            )
            .route(
                &format!("{BASE}/post/{{post_id}}/retry{suffix}"),
                post(retry),
            );
    }
    router
}
