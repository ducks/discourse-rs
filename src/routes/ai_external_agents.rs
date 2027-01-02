//! The external bot actions of DiscourseAi::Admin::AiAgentsController:
//! connecting an agent to an existing bot or a new one, changing and
//! disconnecting it, its page with the bot's setup, its API keys, and the
//! bots it may be connected to.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::ai_agents::{actor_of, find, log_creation, log_deletion, log_update, params_error};
use super::ai_llms::{gate, load_settings, unprocessable, urls, write_params};
use super::search::{invalid_access, invalid_access_with, invalid_parameters};
use super::topics::not_found_response;
use crate::admin::routes::{api_keys, bots};
use crate::guardian::Guardian;
use crate::plugins::ai::agents::ai_agent::{self, AiAgent, Nils, Raw};
use crate::plugins::ai::agents::external_bot::{self, Disconnect, Refused};
use crate::plugins::ai::agents::features;
use crate::plugins::ai::llm_model::{cast_boolean, cast_integer};
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported};

/// ExternalAiAgentSerializer.
pub(super) async fn serialize(
    state: &AppState,
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    agent: &AiAgent,
    site_groups: &[Value],
    include_bot_roles: bool,
) -> Result<Value, AppError> {
    let setup = external_bot::setup(
        &mut *conn,
        settings,
        guardian,
        agent,
        site_groups,
        include_bot_roles,
    )
    .await?;
    let user = super::ai_agents::agent_user(state, &mut *conn, settings, agent.user_id).await?;
    Ok(json!({
        "id": agent.id,
        "name": agent.name,
        "description": agent.description,
        "enabled": agent.enabled,
        "external_bot": agent.external_bot,
        "user_id": agent.user_id,
        "allowed_group_ids": agent.effective_allowed_group_ids(settings)?,
        "allow_personal_messages": agent.allow_personal_messages,
        "allow_topic_mentions": agent.allow_topic_mentions,
        "allow_chat_direct_messages": agent.allow_chat_direct_messages,
        "allow_chat_channel_mentions": agent.allow_chat_channel_mentions,
        "title_llm_model_id": agent.title_llm_model_id,
        "features": features::features_using(conn, settings, &state.site_setting_defs, agent.id)
            .await?,
        "user": user,
        "setup": setup,
    }))
}

/// `render_ai_agent_resource` of an external agent, with what the action
/// adds.
pub(super) async fn render(
    state: &AppState,
    settings: &SiteSettings,
    guardian: &Guardian,
    agent: &AiAgent,
    status: StatusCode,
    extra: Option<(&str, Value)>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let site_groups = external_bot::allowed_groups(&mut conn, settings).await?;
    let agent = serialize(
        state,
        &mut conn,
        settings,
        guardian,
        agent,
        &site_groups,
        true,
    )
    .await?;
    let mut out = Map::new();
    out.insert("ai_agent".into(), agent);
    if let Some((key, value)) = extra {
        out.insert(key.into(), value);
    }
    Ok((status, Json(Value::Object(out))).into_response())
}

fn scalar(v: &Value) -> bool {
    !matches!(v, Value::Array(_) | Value::Object(_))
}

/// `external_agent_params`' attributes assigned.
fn assign(
    agent: &mut AiAgent,
    payload: &Value,
    creating: bool,
    raw: &mut Raw,
    nils: &mut Nils,
) -> Result<(), AppError> {
    let kept: Map<String, Value> = payload
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| {
            matches!(
                k.as_str(),
                "name" | "description" | "enabled" | "allowed_group_ids"
            )
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let Ok(permitted) = ai_agent::permit(&Value::Object(kept))? else {
        return Err(Unsupported("an external agent's parameters").into());
    };
    if creating {
        nils.name = !permitted.attrs.contains_key("name");
        nils.description = !permitted.attrs.contains_key("description");
    }
    ai_agent::assign(agent, &permitted, raw, nils);
    let id = |key: &str| payload.get(key).filter(|v| scalar(v));
    if let Some(v) = id("title_llm_model_id") {
        agent.title_llm_model_id = cast_integer(v);
    }
    if creating && let Some(v) = id("user_id") {
        agent.user_id = match cast_integer(v) {
            None => None,
            Some(n) => Some(i32::try_from(n).map_err(|_| Unsupported("a bot id out of range"))?),
        };
    }
    agent.normalize_external_bot();
    Ok(())
}

/// `save!`: the messages of RecordInvalid.
async fn save(
    state: &AppState,
    conn: &mut PgConnection,
    settings: &SiteSettings,
    agent: &mut AiAgent,
    before: Option<&AiAgent>,
    raw: &Raw,
    nils: &Nils,
) -> Result<Result<(), Vec<String>>, AppError> {
    let cx = ai_agent::ValidationContext {
        i18n: &state.i18n,
        defs: &state.site_setting_defs,
        settings,
        before,
        raw,
        nils,
    };
    let errors = ai_agent::validate(&mut *conn, &cx, agent).await?;
    if !errors.is_empty() {
        return Ok(Err(errors));
    }
    if !nils.not_null.is_empty() {
        return Err(
            Unsupported("nil for an agent column that may not be null (Rails raises)").into(),
        );
    }
    ai_agent::save(conn, settings, agent, before).await?;
    Ok(Ok(()))
}

/// `create_api_key!`: a global key for the bot, logged and kept as the
/// agent's. Its plain text.
async fn create_api_key(
    state: &AppState,
    conn: &mut PgConnection,
    actor: i32,
    agent: &AiAgent,
) -> Result<String, AppError> {
    let new_key = api_keys::NewKey {
        user_id: agent.user_id,
        description: Some(external_bot::api_key_description(&state.i18n, &agent.name)),
        mode: Some(0),
        expires_at: None,
        acl: None,
        scopes: Vec::new(),
    };
    let (key, plain) = api_keys::insert(&mut *conn, actor, &new_key).await?;
    external_bot::record_api_key(conn, agent.id, key.id).await?;
    Ok(plain)
}

/// `create_external_bot`
pub(super) async fn create(
    state: &AppState,
    settings: &SiteSettings,
    guardian: &Guardian,
    payload: &Value,
) -> Result<Response, AppError> {
    let actor = actor_of(guardian)?;
    let flag = |key: &str| {
        payload
            .get(key)
            .filter(|v| scalar(v))
            .and_then(cast_boolean)
            == Some(true)
    };
    let mut agent = AiAgent::new();
    agent.external_bot = true;
    let (mut raw, mut nils) = (Raw::new(), Nils::default());
    assign(&mut agent, payload, true, &mut raw, &mut nils)?;
    let generate = flag("generate_api_key");
    let contract = if flag("create_bot") {
        match new_bot(state, settings, actor, payload, &agent, generate).await? {
            Ok(contract) => Some(contract),
            Err(r) => return Ok(r),
        }
    } else {
        None
    };
    // Reserved in a transaction of its own, before the creation's.
    let bot_id = match contract {
        Some(_) => Some(bots::reserve_bot_id(&state.pool).await?),
        None => None,
    };
    let mut tx = state.pool.begin().await?;
    let mut key = None;
    if let (Some(contract), Some(bot_id)) = (contract, bot_id) {
        // connect_new_bot
        let made = bots::persist(&mut tx, state, settings, actor, bot_id, &contract).await?;
        let (user_id, new_key) = match made {
            Ok(made) => made,
            Err(r) => return Ok(r),
        };
        agent.user_id = Some(user_id);
        if let Err(errors) = save(state, &mut tx, settings, &mut agent, None, &raw, &nils).await? {
            return Ok(unprocessable(errors));
        }
        if let Some((row, plain)) = new_key {
            external_bot::record_api_key(&mut tx, agent.id, row.id).await?;
            key = Some(plain);
        }
        log_creation(&mut tx, actor, &agent).await?;
    } else {
        // connect_existing_bot!
        if let Some(user_id) = agent.user_id {
            if generate {
                if !api_keys::lock_users(&mut tx, actor, Some(user_id)).await? {
                    return Ok(not_found_response(state));
                }
            } else {
                sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
                    .bind(user_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        if let Err(errors) = save(state, &mut tx, settings, &mut agent, None, &raw, &nils).await? {
            return Ok(unprocessable(errors));
        }
        log_creation(&mut tx, actor, &agent).await?;
        if generate {
            key = Some(create_api_key(state, &mut tx, actor, &agent).await?);
        }
    }
    tx.commit().await?;
    if key.is_some() {
        api_keys::after_acl_change(state, true).await?;
    }
    let extra = key.map(|k| ("generated_api_key", json!(k)));
    render(
        state,
        settings,
        guardian,
        &agent,
        StatusCode::CREATED,
        extra,
    )
    .await
}

/// `create_external_bot_with_new_user` as far as the bot's contract.
async fn new_bot(
    state: &AppState,
    settings: &SiteSettings,
    actor: i32,
    payload: &Value,
    agent: &AiAgent,
    generate: bool,
) -> Result<Result<bots::Contract, Response>, AppError> {
    if let Some(r) = bots::rate_limited(state, actor).await? {
        return Ok(Err(r));
    }
    if agent.user_id.is_some() {
        return Ok(Err(invalid_parameters(state, "user_id")));
    }
    let trust_level = match payload.get("bot_trust_level") {
        None => json!(2),
        Some(v) => v.clone(),
    };
    let text = match &trust_level {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if !["1", "2", "3", "4"].contains(&text.as_str()) {
        return Ok(Err(invalid_parameters(state, "bot_trust_level")));
    }
    let username = match payload.get("bot_username") {
        Some(v) if scalar(v) => v.clone(),
        Some(_) => Value::Null,
        None => {
            let mut conn = state.pool.acquire().await?;
            json!(
                crate::users::name_suggester::suggest(
                    &mut conn,
                    settings,
                    &state.i18n,
                    &[Some(&format!("{}_bot", agent.name))],
                    None,
                    true,
                    false,
                )
                .await?
            )
        }
    };
    if let Some(r) = bots::archived(state, settings)? {
        return Ok(Err(r));
    }
    let bot = json!({
        "name": agent.name,
        "username": username,
        "trust_level": trust_level,
        "interactive_bot": true,
    });
    let key = generate.then(|| {
        json!({
            "description": external_bot::api_key_description(&state.i18n, &agent.name),
            "scope_mode": "global",
        })
    });
    let bot = bot.as_object().cloned().unwrap_or_default();
    let contract = bots::contract(
        state,
        settings,
        &bot,
        key.as_ref().and_then(Value::as_object),
    )?;
    Ok(contract.map_err(bots::json_errors))
}

/// `update_external_bot`
pub(super) async fn update(
    state: &AppState,
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    settings: &SiteSettings,
    guardian: &Guardian,
    before: AiAgent,
    payload: Option<&Value>,
) -> Result<Response, AppError> {
    let actor = actor_of(guardian)?;
    let Some(payload) = payload else {
        return Ok(params_error(state, ai_agent::ParamsError::Missing));
    };
    let mut agent = before.clone();
    let (mut raw, mut nils) = (Raw::new(), Nils::default());
    assign(&mut agent, payload, false, &mut raw, &mut nils)?;
    if let Err(errors) = save(
        state,
        &mut tx,
        settings,
        &mut agent,
        Some(&before),
        &raw,
        &nils,
    )
    .await?
    {
        return Ok(unprocessable(errors));
    }
    tx.commit().await?;
    let mut conn = state.pool.acquire().await?;
    log_update(&mut conn, &state.i18n, actor, &before, &agent).await?;
    drop(conn);
    render(state, settings, guardian, &agent, StatusCode::OK, None).await
}

/// `destroy` of an external agent: `disconnect!`, logged.
pub(super) async fn destroy(
    state: &AppState,
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    settings: &SiteSettings,
    guardian: &Guardian,
    mut agent: AiAgent,
    params: &Map<String, Value>,
) -> Result<Response, AppError> {
    let actor = actor_of(guardian)?;
    let flag = |key: &str| params.get(key).filter(|v| scalar(v)).map(cast_boolean);
    let options = Disconnect {
        revoke_api_keys: flag("revoke_api_keys") == Some(Some(true)),
        revoke_roles: flag("revoke_roles") == Some(Some(true)),
        cancel_pending_admin: flag("cancel_pending_admin").is_none_or(|v| v == Some(true)),
    };
    let described = agent.clone();
    let done = external_bot::disconnect(
        &mut tx, state, settings, guardian, actor, &mut agent, &options,
    )
    .await?;
    let default_ips = match done {
        Ok(default_ips) => default_ips,
        Err(refused) => {
            return Ok(match refused {
                Refused::BrowserRequired => {
                    invalid_access_with(state, "bot_roles.browser_required")
                }
                Refused::Stale => invalid_access_with(state, "bot_roles.stale_grant"),
                Refused::InvalidAccess => invalid_access(state),
                Refused::Errors(errors) => unprocessable(errors),
            });
        }
    };
    log_deletion(&mut tx, actor, &described).await?;
    tx.commit().await?;
    api_keys::after_acl_change(state, default_ips).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// GET .../ai-agents/:id/external(.json): the agent with its bot's setup
/// and what the AI bot itself is set to.
pub(super) async fn external(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let Some(agent) = find(&mut conn, &id).await?.filter(|a| a.external_bot) else {
        return Ok(not_found_response(&state));
    };
    let feature = external_bot::bot_feature(&mut conn, &settings).await?;
    drop(conn);
    let extra = Some(("ai_bot_feature", feature));
    render(&state, &settings, &guardian, &agent, StatusCode::OK, extra).await
}

/// GET .../ai-agents/bot-candidates(.json)
pub(super) async fn bot_candidates(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let bots = external_bot::candidates(&mut conn, &urls(&state, &settings)).await?;
    let feature = external_bot::bot_feature(&mut conn, &settings).await?;
    Ok(Json(json!({ "bot_candidates": bots, "ai_bot_feature": feature })).into_response())
}

/// PUT .../ai-agents/:id/instructions-copied(.json)
pub(super) async fn instructions_copied(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    if let Err(r) = write_params(&state, &method, &headers, &uri, &body) {
        return Ok(*r);
    }
    let mut tx = state.pool.begin().await?;
    let settings = load_settings(&state, &mut tx).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let Some(mut agent) = find(&mut tx, &id).await?.filter(|a| a.external_bot) else {
        return Ok(not_found_response(&state));
    };
    ai_agent::lock_and_reload(&mut tx, &mut agent).await?;
    external_bot::mark_instructions_copied(&mut tx, agent.id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// POST .../ai-agents/:id/api-key(.json): a global key for the agent's
/// bot, shown this once. An admin bot's needs the acting admin's second
/// factor when they have one.
#[allow(clippy::too_many_arguments)]
pub(super) async fn generate_api_key(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    initiator: crate::second_factor_auth::Initiator,
    Path(id): Path<String>,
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
    let actor = actor_of(&guardian)?;
    let Some(mut agent) = find(&mut conn, &id).await? else {
        return Ok(not_found_response(&state));
    };
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let browser_required = "second_factor_auth.actions.create_api_key.browser_required";
    let action = (api_keys::CREATE_ACTION, uri.path());
    let nonce = p
        .get("second_factor_nonce")
        .and_then(crate::params::scalar)
        .filter(|n| !crate::ruby::is_blank(n));
    let intent = match &nonce {
        None => None,
        Some(nonce) => {
            let completed = api_keys::second_factor_completed(
                &state,
                &mut conn,
                &headers,
                &guardian,
                &session_id,
                nonce,
                initiator,
                actor,
                action,
                browser_required,
            )
            .await?;
            match completed {
                Ok(intent) => Some(intent),
                Err(r) => return api_keys::finish(&state, &settings, &session, r),
            }
        }
    };
    drop(conn);
    // generate_api_key!
    if !agent.external_bot {
        return Ok(invalid_access(&state));
    }
    let mut tx = state.pool.begin().await?;
    ai_agent::lock_and_reload(&mut tx, &mut agent).await?;
    let Some(bot_id) = agent.user_id else {
        return Ok(invalid_access(&state));
    };
    if !api_keys::lock_users(&mut tx, actor, Some(bot_id)).await? {
        return Ok(not_found_response(&state));
    }
    if !ai_agent::interactive_speaker(&mut tx, &agent, true).await? {
        return Ok(invalid_access(&state));
    }
    if let Some(intent) = intent {
        if intent.get("user_id").and_then(Value::as_i64) != Some(i64::from(bot_id)) {
            return Ok(invalid_access(&state));
        }
    } else if api_keys::privileged_target(&mut tx, Some(bot_id)).await? {
        let username: String = sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
            .bind(bot_id)
            .fetch_one(&mut *tx)
            .await?;
        let i18n = &state.i18n;
        let target = i18n
            .t_with(
                "second_factor_auth.actions.create_api_key.single_user",
                &[("username", &username)],
            )
            .unwrap_or_default();
        let expiry = i18n
            .t("second_factor_auth.actions.create_api_key.never_expires")
            .unwrap_or_default();
        let required = crate::second_factor_auth::Required {
            callback_method: "POST",
            callback_path: uri.path(),
            callback_params: json!({ "user_id": bot_id }),
            target_user_id: actor,
            description: Some(format!("{target} {expiry}")),
            redirect_url: Some(format!(
                "{}/admin/plugins/discourse-ai/ai-agents/{}/external",
                state.config.globals.relative_url_root(),
                agent.id
            )),
        };
        let asked = api_keys::second_factor_required(
            &state,
            &mut tx,
            &settings,
            &headers,
            &guardian,
            &session_id,
            initiator,
            required,
            action,
            browser_required,
        )
        .await?;
        if let Some(r) = asked {
            tx.commit().await?;
            return api_keys::finish(&state, &settings, &session, r);
        }
    }
    let key = create_api_key(&state, &mut tx, actor, &agent).await?;
    tx.commit().await?;
    api_keys::after_acl_change(&state, true).await?;
    let extra = Some(("generated_api_key", json!(key)));
    let mut response = render(
        &state,
        &settings,
        &guardian,
        &agent,
        StatusCode::CREATED,
        extra,
    )
    .await?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    api_keys::finish(&state, &settings, &session, response)
}
