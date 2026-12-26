//! discourse-ai's agents admin, DiscourseAi::Admin::AiAgentsController
//! (plugins/discourse-ai/app/controllers/discourse_ai/admin/
//! ai_agents_controller.rb) at /admin/plugins/discourse-ai/ai-agents: the
//! list with the form's metadata (the tools, models and settings), an
//! agent, create, update, destroy, its bot user, export and import.
//! External bots' actions are in ai_external_agents.rs.
//!
//! Refused, each with its ROADMAP item: stream_reply (the bot, 202b5),
//! MCP server assignments (202f) and RAG sources (202e). `files/remove` and
//! `files/status` are routes to actions Rails does not have: 404.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::ai_external_agents;
use super::ai_llms::{gate, load_settings, unprocessable, urls, write_params};
use super::ai_tools::llms_for_serialization;
use crate::plugins::ai::agents::ai_agent::{self, AiAgent, Nils, ParamsError, Permitted, Raw};
use crate::plugins::ai::agents::ai_tool::AiTool;
use crate::plugins::ai::agents::transfer::{self, ImportError};
use crate::plugins::ai::agents::{catalog, external_bot, features, rag, staff_log};
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported};

const BASE: &str = "/admin/plugins/discourse-ai/ai-agents";

pub(super) fn actor_of(guardian: &crate::guardian::Guardian) -> Result<i32, AppError> {
    Ok(guardian
        .user()
        .ok_or(Unsupported("an admin without a user"))?
        .id)
}

/// `AiAgent.find(params[:id])` (cast as Rails casts "12abc").
pub(super) async fn find(
    conn: &mut sqlx::PgConnection,
    raw: &str,
) -> Result<Option<AiAgent>, AppError> {
    let raw = raw.strip_suffix(".json").unwrap_or(raw);
    let t = raw.trim_start();
    if !t.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+') {
        return Ok(None);
    }
    Ok(AiAgent::find(conn, crate::ruby::to_i(t)).await?)
}

pub(super) fn params_error(state: &AppState, e: ParamsError) -> Response {
    match e {
        ParamsError::Missing => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "errors": ["param is missing or the value is empty or invalid: ai_agent"]
            })),
        )
            .into_response(),
        ParamsError::InvalidSubagentIds => unprocessable(vec![crate::plugins::ai::t(
            &state.i18n,
            "discourse_ai.ai_bot.agents.invalid_subagent_ids",
            &[],
        )]),
    }
}

/// An agent's MCP server assignments, refused (the MCP admin, 202f).
async fn refuse_mcp(conn: &mut sqlx::PgConnection, agent_id: i64) -> Result<(), AppError> {
    let any: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_agent_mcp_servers WHERE ai_agent_id = $1)",
    )
    .bind(agent_id)
    .fetch_one(conn)
    .await?;
    if any {
        return Err(Unsupported("an agent's MCP servers (the MCP admin, ROADMAP 202f)").into());
    }
    Ok(())
}

/// BasicUserSerializer of an agent's bot user.
pub(super) async fn agent_user(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    user_id: Option<i32>,
) -> Result<Value, AppError> {
    let Some(id) = user_id else {
        return Ok(Value::Null);
    };
    let urls = urls(state, settings);
    let mut user = crate::plugins::policy::basic_users(conn, &urls, &[id])
        .await?
        .into_iter()
        .next()
        .unwrap_or(Value::Null);
    // The system user's avatar may be the site's small logo.
    if let Some(template) = crate::avatar::template_for(conn, &urls, id).await?
        && let Some(o) = user.as_object_mut()
    {
        o.insert("avatar_template".into(), json!(template));
    }
    Ok(user)
}

/// LocalizedAiAgentSerializer.
async fn serialize_agent(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    agent: &AiAgent,
    subagent_tokens: usize,
) -> Result<Value, AppError> {
    refuse_mcp(conn, agent.id).await?;
    let sources: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM rag_document_sources WHERE target_type = 'AiAgent' AND target_id = $1)",
    )
    .bind(agent.id)
    .fetch_one(&mut *conn)
    .await?;
    if sources {
        return Err(Unsupported("an agent's RAG document sources (ROADMAP 202e)").into());
    }
    let i18n = &state.i18n;
    let user_exists = match agent.user_id {
        Some(id) => {
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
                .bind(id)
                .fetch_one(&mut *conn)
                .await?
        }
        None => false,
    };
    let mut out = Map::new();
    out.insert("id".into(), json!(agent.id));
    out.insert("name".into(), json!(agent.localized_name(i18n)));
    out.insert(
        "description".into(),
        json!(agent.localized_description(i18n)),
    );
    out.insert("enabled".into(), json!(agent.enabled));
    out.insert("system".into(), json!(agent.system));
    out.insert("priority".into(), json!(agent.priority));
    out.insert("tools".into(), agent.tools.clone());
    // `automatic_image_tools`: the post illustrator discovers its tools.
    if agent.system
        && ai_agent::system_agent(agent.id)
            .is_some_and(|a| a.class == "DiscourseAi::Agents::PostIllustrator")
    {
        let tools: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, name FROM ai_tools WHERE enabled AND is_image_generation_tool ORDER BY name, id",
        )
        .fetch_all(&mut *conn)
        .await?;
        let tools: Vec<Value> = tools
            .into_iter()
            .map(|(id, name)| json!({ "id": id, "name": name }))
            .collect();
        out.insert("automatic_image_tools".into(), Value::Array(tools));
    }
    out.insert("system_prompt".into(), json!(agent.system_prompt));
    out.insert(
        "allowed_group_ids".into(),
        json!(agent.effective_allowed_group_ids(settings)?),
    );
    out.insert("temperature".into(), json!(agent.temperature));
    out.insert("thinking_effort".into(), json!(agent.thinking_effort));
    out.insert("top_p".into(), json!(agent.top_p));
    out.insert("default_llm_id".into(), json!(agent.default_llm_id));
    out.insert("user_id".into(), json!(agent.user_id));
    out.insert(
        "can_have_bot_user".into(),
        json!(user_exists || agent.supports_bot_user()),
    );
    out.insert("vision_enabled".into(), json!(agent.vision_enabled));
    out.insert("vision_max_pixels".into(), json!(agent.vision_max_pixels));
    out.insert("rag_chunk_tokens".into(), json!(agent.rag_chunk_tokens));
    out.insert(
        "rag_chunk_overlap_tokens".into(),
        json!(agent.rag_chunk_overlap_tokens),
    );
    out.insert(
        "rag_conversation_chunks".into(),
        json!(agent.rag_conversation_chunks),
    );
    out.insert("rag_llm_model_id".into(), json!(agent.rag_llm_model_id));
    out.insert("show_thinking".into(), json!(agent.show_thinking));
    out.insert("forced_tool_count".into(), json!(agent.forced_tool_count));
    out.insert(
        "allow_chat_channel_mentions".into(),
        json!(agent.allow_chat_channel_mentions),
    );
    out.insert(
        "allow_chat_direct_messages".into(),
        json!(agent.allow_chat_direct_messages),
    );
    out.insert(
        "allow_topic_mentions".into(),
        json!(agent.allow_topic_mentions),
    );
    out.insert(
        "allow_personal_messages".into(),
        json!(agent.allow_personal_messages),
    );
    out.insert("force_default_llm".into(), json!(agent.force_default_llm));
    out.insert("max_turn_tokens".into(), json!(agent.max_turn_tokens));
    out.insert(
        "compression_threshold".into(),
        json!(agent.compression_threshold),
    );
    out.insert("require_approval".into(), json!(agent.require_approval));
    out.insert("mcp_server_ids".into(), json!([]));
    out.insert("mcp_server_tool_names".into(), json!({}));
    out.insert("mcp_servers".into(), json!([]));
    out.insert("subagent_ids".into(), json!(agent.subagent_ids));
    out.insert("subagent_tool_token_count".into(), json!(subagent_tokens));
    out.insert("response_format".into(), json!(agent.response_format));
    out.insert("examples".into(), json!(agent.examples));
    out.insert(
        "features".into(),
        json!(features::features_using(conn, settings, &state.site_setting_defs, agent.id).await?),
    );
    out.insert(
        "user".into(),
        agent_user(state, conn, settings, agent.user_id).await?,
    );
    let urls = urls(state, settings);
    let uploads = crate::plugins::ai::agents::ai_tool::rag_uploads(
        conn, settings, &urls, "AiAgent", agent.id,
    )
    .await?;
    out.insert("rag_uploads".into(), Value::Array(uploads));
    out.insert("rag_document_sources".into(), json!([]));
    let default_llm: Option<(i64, Option<String>)> = match agent.default_llm_id {
        Some(id) => {
            sqlx::query_as("SELECT id, display_name FROM llm_models WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?
        }
        None => None,
    };
    out.insert(
        "default_llm".into(),
        default_llm.map_or(
            Value::Null,
            |(id, name)| json!({ "id": id, "display_name": name }),
        ),
    );
    Ok(Value::Object(out))
}

/// `render_ai_agent_resource`
async fn agent_response(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    agent: &AiAgent,
    status: StatusCode,
) -> Result<Response, AppError> {
    let tokens = ai_agent::subagent_tool_token_count(conn, &state.i18n).await?;
    let json = serialize_agent(state, conn, settings, agent, tokens).await?;
    Ok((status, Json(json!({ "ai_agent": json }))).into_response())
}

/// GET /admin/plugins/discourse-ai/ai-agents(.json): every agent, and the
/// tools, models, MCP servers and settings the form offers.
pub async fn index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let i18n = &state.i18n;
    let tokens = ai_agent::subagent_tool_token_count(&mut conn, i18n).await?;
    let mut agents = Vec::new();
    let site_groups = external_bot::allowed_groups(&mut conn, &settings).await?;
    for agent in AiAgent::ordered(&mut conn).await? {
        if agent.external_bot {
            agents.push(
                ai_external_agents::serialize(
                    &state,
                    &mut conn,
                    &settings,
                    &guardian,
                    &agent,
                    &site_groups,
                    false,
                )
                .await?,
            );
            continue;
        }
        agents.push(serialize_agent(&state, &mut conn, &settings, &agent, tokens).await?);
    }
    let image_tools = catalog::custom_image_tools_exist(&mut conn).await?;
    let mut tools: Vec<Value> = Vec::new();
    for tool in catalog::all_available_tools(&state.site_setting_defs, &settings, image_tools)? {
        tools.push(catalog::serialize_tool(tool, &settings, i18n)?);
    }
    let custom: Vec<AiTool> = sqlx::query_as(&format!(
        "SELECT {} FROM ai_tools WHERE enabled ORDER BY id",
        crate::plugins::ai::agents::ai_tool::COLUMNS
    ))
    .fetch_all(&mut *conn)
    .await?;
    for tool in custom {
        if matches!(&tool.parameters, Value::Object(o) if !o.is_empty()) {
            return Err(
                Unsupported("a custom tool whose parameters are a hash (Rails raises)").into(),
            );
        }
        tools.push(json!({
            "id": format!("custom-{}", tool.id),
            "name": crate::plugins::ai::t(
                i18n,
                "discourse_ai.tools.custom_name",
                &[("name", &capitalize(&tool.name)), ("tool_name", &tool.tool_name)],
            ),
            "token_count": catalog::signature_tokens(&tool.signature()),
            // !Tools::Custom.upfront? since Discourse 0fa6c12e23a: a custom
            // tool always loads on demand.
            "deferable": true,
        }));
    }
    for native in &catalog::NATIVE_TOOLS {
        tools.push(json!({
            "id": format!("{}{}", catalog::NATIVE_PREFIX, native.id),
            "name": native.name(i18n),
            "help": native.help(i18n),
            "native": true,
        }));
    }
    let name_of = |t: &Value| t["name"].as_str().unwrap_or_default().to_string();
    tools.sort_by_key(name_of);
    let servers: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM ai_mcp_servers WHERE enabled)")
            .fetch_one(&mut *conn)
            .await?;
    if servers {
        return Err(Unsupported("MCP servers in the agents admin (ROADMAP 202f)").into());
    }
    let discovery = catalog::builtin("ToolDiscovery")
        .ok_or(Unsupported("the ToolDiscovery tool's signature"))?;
    Ok(Json(json!({
        "ai_agents": agents,
        "meta": {
            "tools": tools,
            "llms": llms_for_serialization(&mut conn).await?,
            "mcp_servers": [],
            "settings": {
                "rag_images_enabled": settings.get("ai_rag_images_enabled")?.truthy(),
                "tool_discovery": {
                    "minimum_tools": catalog::tool_discovery_minimum(),
                    "token_count": discovery.token_count(&settings)?,
                },
            },
        },
    }))
    .into_response())
}

/// Ruby's `String#capitalize`.
fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

/// GET .../ai-agents/new(.json) and .../ai-agents/external/new: an action
/// without a template, 204 for JSON.
pub async fn new(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// GET .../ai-agents/:id/edit(.json): the agent.
pub async fn edit(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let Some(agent) = find(&mut conn, &id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    if agent.external_bot {
        drop(conn);
        return ai_external_agents::render(
            &state,
            &settings,
            &guardian,
            &agent,
            StatusCode::OK,
            None,
        )
        .await;
    }
    agent_response(&state, &mut conn, &settings, &agent, StatusCode::OK).await
}

/// `ai_agent_logger_fields`' values for an agent, json fields apart.
fn logger_fields(agent: &AiAgent) -> Vec<staff_log::Field> {
    use staff_log::Field;
    let s = |v: Option<String>| v;
    let f = |v: Option<f64>| v.map(crate::plugins::ai::float_to_s);
    let i = |v: Option<i64>| v.map(|v| v.to_string());
    let list = |ids: &[i64]| {
        format!(
            "[{}]",
            ids.iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    vec![
        Field::new("name", Some(agent.name.clone())),
        Field::new("description", Some(agent.description.clone())),
        Field::new("enabled", Some(agent.enabled.to_string())),
        Field::new("priority", Some(agent.priority.to_string())),
        Field::large("system_prompt", Some(agent.system_prompt.clone())),
        Field::new("default_llm_id", i(agent.default_llm_id)),
        Field::new("temperature", f(agent.temperature)),
        Field::new("top_p", f(agent.top_p)),
        Field::new("user_id", agent.user_id.map(|v| v.to_string())),
        Field::new("external_bot", Some(agent.external_bot.to_string())),
        Field::new("title_llm_model_id", i(agent.title_llm_model_id)),
        Field::new("vision_enabled", Some(agent.vision_enabled.to_string())),
        Field::new(
            "vision_max_pixels",
            Some(agent.vision_max_pixels.to_string()),
        ),
        Field::new("rag_chunk_tokens", Some(agent.rag_chunk_tokens.to_string())),
        Field::new(
            "rag_chunk_overlap_tokens",
            Some(agent.rag_chunk_overlap_tokens.to_string()),
        ),
        Field::new(
            "rag_conversation_chunks",
            Some(agent.rag_conversation_chunks.to_string()),
        ),
        Field::new("rag_llm_model_id", i(agent.rag_llm_model_id)),
        Field::new(
            "allow_chat_channel_mentions",
            Some(agent.allow_chat_channel_mentions.to_string()),
        ),
        Field::new(
            "allow_chat_direct_messages",
            Some(agent.allow_chat_direct_messages.to_string()),
        ),
        Field::new(
            "allow_topic_mentions",
            Some(agent.allow_topic_mentions.to_string()),
        ),
        Field::new(
            "allow_personal_messages",
            Some(agent.allow_personal_messages.to_string()),
        ),
        // large text, but a boolean: written as it is, said to be updated.
        Field::large("show_thinking", Some(agent.show_thinking.to_string()))
            .with_compare(agent.show_thinking.to_string()),
        Field::new(
            "forced_tool_count",
            Some(agent.forced_tool_count.to_string()),
        ),
        Field::new(
            "force_default_llm",
            Some(agent.force_default_llm.to_string()),
        ),
        Field::new(
            "max_turn_tokens",
            agent.max_turn_tokens.map(|v| v.to_string()),
        ),
        Field::new(
            "compression_threshold",
            Some(agent.compression_threshold.to_string()),
        ),
        Field::new("require_approval", Some(agent.require_approval.to_string())),
        Field::new("subagent_ids", s(Some(list(&agent.subagent_ids)))),
        // `thinking_effort` is not logged.
    ]
}

/// The json fields as `to_s` compares them.
fn json_fields(before: &AiAgent, after: &AiAgent) -> Vec<(&'static str, String, String)> {
    let inspect = |v: &Value| crate::ruby::inspect_json(v);
    let opt = |v: &Option<Value>| v.as_ref().map_or(String::new(), inspect);
    let groups = |ids: &[i32]| {
        format!(
            "[{}]",
            ids.iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    vec![
        ("tools", inspect(&before.tools), inspect(&after.tools)),
        (
            "response_format",
            opt(&before.response_format),
            opt(&after.response_format),
        ),
        ("examples", opt(&before.examples), opt(&after.examples)),
        (
            "allowed_group_ids",
            groups(&before.allowed_group_ids),
            groups(&after.allowed_group_ids),
        ),
    ]
}

pub(super) async fn log_creation(
    conn: &mut sqlx::PgConnection,
    actor: i32,
    agent: &AiAgent,
) -> Result<(), AppError> {
    let count = agent.tools.as_array().map_or(0, Vec::len);
    staff_log::log_creation(
        conn,
        actor,
        "agent",
        vec![
            ("agent_id", agent.id.to_string()),
            ("tools_count", count.to_string()),
        ],
        &logger_fields(agent),
        &agent.name,
    )
    .await
}

/// `log_ai_agent_deletion`
pub(super) async fn log_deletion(
    conn: &mut sqlx::PgConnection,
    actor: i32,
    agent: &AiAgent,
) -> Result<(), AppError> {
    staff_log::log_deletion(
        conn,
        actor,
        "agent",
        vec![
            ("agent_id", agent.id.to_string()),
            ("name", agent.name.clone()),
            ("description", agent.description.clone()),
        ],
        &agent.name,
    )
    .await
}

/// `log_ai_agent_update`
pub(super) async fn log_update(
    conn: &mut sqlx::PgConnection,
    i18n: &crate::i18n::I18n,
    actor: i32,
    before: &AiAgent,
    agent: &AiAgent,
) -> Result<(), AppError> {
    let mut details = vec![("agent_id", agent.id.to_string())];
    if let Some(tools) = agent.tools.as_array().filter(|a| !a.is_empty()) {
        details.push(("tools_count", tools.len().to_string()));
    }
    staff_log::log_update(
        conn,
        i18n,
        actor,
        "agent",
        details,
        &logger_fields(before),
        &logger_fields(agent),
        &json_fields(before, agent),
        &agent.name,
    )
    .await
}

/// `log_ai_spam_model_update`: spam detection's model, moved with its
/// agent's default.
async fn log_spam_model_update(
    conn: &mut sqlx::PgConnection,
    i18n: &crate::i18n::I18n,
    actor: i32,
    agent_id: i64,
    before: Option<(i64, Option<i64>)>,
) -> Result<(), AppError> {
    let Some((setting_agent, previous)) = before else {
        return Ok(());
    };
    if setting_agent != agent_id {
        return Ok(());
    }
    let now: Option<Option<i64>> = sqlx::query_scalar(
        "SELECT llm_model_id FROM ai_moderation_settings WHERE setting_type = 'spam' ORDER BY id LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    let now = now.flatten();
    if now == previous {
        return Ok(());
    }
    let previous_name: Option<String> = match previous {
        Some(id) => sqlx::query_scalar::<_, Option<String>>(
            "SELECT display_name FROM llm_models WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten()
        .or(Some(id.to_string())),
        None => None,
    };
    let current_name: Option<String> = match now {
        Some(id) => sqlx::query_scalar::<_, Option<String>>(
            "SELECT display_name FROM llm_models WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten(),
        None => None,
    };
    let subject = crate::plugins::ai::t(i18n, "discourse_ai.spam_detection.logging_subject", &[]);
    crate::staff_action_logs::log_custom_subject(
        conn,
        actor,
        "update_ai_spam_settings",
        &[(
            "llm_model_id",
            format!(
                "{} → {}",
                previous_name.unwrap_or_default(),
                current_name.unwrap_or_default()
            ),
        )],
        Some(&subject),
    )
    .await?;
    Ok(())
}

/// What the request asks that is not ported: MCP servers, RAG document
/// sources.
fn refuse_unported(permitted: &Permitted) -> Result<(), AppError> {
    if permitted
        .mcp_server_ids
        .as_ref()
        .is_some_and(|ids| !ids.is_empty())
    {
        return Err(Unsupported("assigning MCP servers to an agent (ROADMAP 202f)").into());
    }
    if permitted
        .rag_document_sources
        .as_ref()
        .is_some_and(catalog::present)
    {
        return Err(Unsupported("an agent's RAG document sources (ROADMAP 202e)").into());
    }
    Ok(())
}

/// Whether a scoped API key or a user API key makes the request, which
/// may not change an agent's RAG attachments or have them indexed again.
async fn delegated(conn: &mut sqlx::PgConnection, headers: &HeaderMap) -> Result<bool, AppError> {
    use crate::session::{api_key, user_api_key};
    if headers.contains_key(api_key::HEADER_API_KEY) {
        return Ok(!api_key::full_access(conn, headers).await?);
    }
    Ok(headers.contains_key(user_api_key::HEADER_USER_API_KEY))
}

/// `ensure_ai_agent_user`
async fn ensure_agent_user(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    agent: &mut AiAgent,
) -> Result<(), AppError> {
    if agent.needs_user(settings)? {
        ai_agent::ensure_user(conn, &bot_user_context(state, settings), agent).await?;
    }
    Ok(())
}

/// Once a bot user made for the agent is committed: the AI users' flair.
async fn flair_new_user(
    state: &AppState,
    settings: &SiteSettings,
    before: Option<&AiAgent>,
    agent: &AiAgent,
) -> Result<(), AppError> {
    let old = before.and_then(|b| b.user_id);
    let made: Vec<i32> = agent
        .user_id
        .into_iter()
        .filter(|id| old != Some(*id))
        .collect();
    crate::plugins::ai::user_flair::add_agent_users(state, settings, &made).await
}

fn bot_user_context<'a>(
    state: &'a AppState,
    settings: &'a SiteSettings,
) -> ai_agent::BotUserContext<'a> {
    ai_agent::BotUserContext {
        settings,
        defs: &state.site_setting_defs,
        i18n: &state.i18n,
        config: &state.config,
    }
}

/// Validates and saves an agent (with its bot user) inside the caller's transaction; the
/// messages when invalid.
async fn validate_and_save(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    agent: &mut AiAgent,
    before: Option<&AiAgent>,
    raw: &Raw,
    nils: &Nils,
) -> Result<Option<Vec<String>>, AppError> {
    let cx = ai_agent::ValidationContext {
        i18n: &state.i18n,
        defs: &state.site_setting_defs,
        settings,
        before,
        raw,
        nils,
    };
    let errors = ai_agent::validate(conn, &cx, agent).await?;
    if !errors.is_empty() {
        return Ok(Some(errors));
    }
    if !nils.not_null.is_empty() {
        return Err(
            Unsupported("nil for an agent column that may not be null (Rails raises)").into(),
        );
    }
    ai_agent::save(conn, settings, agent, before).await?;
    ensure_agent_user(state, conn, settings, agent).await?;
    Ok(None)
}

/// POST .../ai-agents(.json): an agent, logged.
pub async fn create(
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
    let mut tx = state.pool.begin().await?;
    let settings = load_settings(&state, &mut tx).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let actor = actor_of(&guardian)?;
    let Some(payload) = ai_agent::payload(&p).cloned() else {
        return Ok(params_error(&state, ParamsError::Missing));
    };
    if payload
        .get("external_bot")
        .and_then(crate::plugins::ai::llm_model::cast_boolean)
        == Some(true)
    {
        drop(tx);
        return ai_external_agents::create(&state, &settings, &guardian, &payload).await;
    }
    let mut permitted = match ai_agent::permit(&payload)? {
        Ok(p) => p,
        Err(e) => return Ok(params_error(&state, e)),
    };
    if delegated(&mut tx, &headers).await? {
        permitted.drop_rag();
    }
    refuse_unported(&permitted)?;
    rag::link_target_and_uploads(&mut tx, &settings, &permitted.rag_upload_ids).await?;
    let mut agent = AiAgent::new();
    let (mut raw, mut nils) = (Raw::new(), Nils::default());
    // A new agent's name, description and prompt start nil.
    nils.name = !permitted.attrs.contains_key("name");
    nils.description = !permitted.attrs.contains_key("description");
    nils.system_prompt = !permitted.attrs.contains_key("system_prompt");
    ai_agent::assign(&mut agent, &permitted, &mut raw, &mut nils);
    if let Some(errors) =
        validate_and_save(&state, &mut tx, &settings, &mut agent, None, &raw, &nils).await?
    {
        return Ok(unprocessable(errors));
    }
    tx.commit().await?;
    flair_new_user(&state, &settings, None, &agent).await?;
    let mut conn = state.pool.acquire().await?;
    log_creation(&mut conn, actor, &agent).await?;
    agent_response(&state, &mut conn, &settings, &agent, StatusCode::CREATED).await
}

/// PUT/PATCH .../ai-agents/:id(.json): the agent, logged (with spam
/// detection's model when it moved with the agent's default).
#[allow(clippy::too_many_arguments)]
pub async fn update(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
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
    let mut tx = state.pool.begin().await?;
    let settings = load_settings(&state, &mut tx).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let actor = actor_of(&guardian)?;
    let Some(before) = find(&mut tx, &id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    if before.external_bot {
        let payload = ai_agent::payload(&p);
        return ai_external_agents::update(&state, tx, &settings, &guardian, before, payload).await;
    }
    let Some(payload) = ai_agent::payload(&p).cloned() else {
        return Ok(params_error(&state, ParamsError::Missing));
    };
    let mut permitted = match ai_agent::permit(&payload)? {
        Ok(p) => p,
        Err(e) => return Ok(params_error(&state, e)),
    };
    if delegated(&mut tx, &headers).await? {
        permitted.drop_rag();
    }
    refuse_unported(&permitted)?;
    refuse_mcp(&mut tx, before.id).await?;
    let spam_before: Option<(i64, Option<i64>)> = if permitted.attrs.contains_key("default_llm_id")
    {
        sqlx::query_as(
            "SELECT ai_agent_id, llm_model_id FROM ai_moderation_settings WHERE setting_type = 'spam' \
             ORDER BY id LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?
    } else {
        None
    };
    let mut agent = before.clone();
    let (mut raw, mut nils) = (Raw::new(), Nils::default());
    ai_agent::assign(&mut agent, &permitted, &mut raw, &mut nils);
    if let Some(errors) = validate_and_save(
        &state,
        &mut tx,
        &settings,
        &mut agent,
        Some(&before),
        &raw,
        &nils,
    )
    .await?
    {
        return Ok(unprocessable(errors));
    }
    if permitted.has_rag_uploads
        || permitted.attrs.contains_key("rag_chunk_tokens")
        || permitted.attrs.contains_key("rag_chunk_overlap_tokens")
    {
        rag::update_target_uploads(&mut tx, &settings, &permitted.rag_upload_ids).await?;
    }
    tx.commit().await?;
    flair_new_user(&state, &settings, Some(&before), &agent).await?;
    let mut conn = state.pool.acquire().await?;
    log_update(&mut conn, &state.i18n, actor, &before, &agent).await?;
    log_spam_model_update(&mut conn, &state.i18n, actor, agent.id, spam_before).await?;
    agent_response(&state, &mut conn, &settings, &agent, StatusCode::OK).await
}

/// DELETE .../ai-agents/:id(.json): the agent gone (not a system one),
/// logged.
#[allow(clippy::too_many_arguments)]
pub async fn destroy(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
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
    let mut tx = state.pool.begin().await?;
    let settings = load_settings(&state, &mut tx).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let actor = actor_of(&guardian)?;
    let Some(agent) = find(&mut tx, &id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    if agent.external_bot {
        return ai_external_agents::destroy(&state, tx, &settings, &guardian, agent, &p).await;
    }
    if let Err(errors) = ai_agent::destroy(&mut tx, &state.i18n, &agent).await? {
        return Ok(unprocessable(errors));
    }
    log_deletion(&mut tx, actor, &agent).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The actions of a later slice, refused after the admin gate.
async fn later(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    what: &'static str,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(state, &mut conn).await?;
    if let Some(r) = gate(state, guardian, &settings)? {
        return Ok(r);
    }
    Err(Unsupported(what).into())
}

/// POST .../ai-agents/:id/create-user: the agent's bot user.
pub async fn create_user(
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
    let Some(mut agent) = find(&mut tx, &id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    let before = agent.clone();
    if agent.external_bot || !agent.supports_bot_user() {
        return Ok(super::search::invalid_access(&state));
    }
    let cx = bot_user_context(&state, &settings);
    ai_agent::create_user_once(&mut tx, &cx, &mut agent).await?;
    tx.commit().await?;
    flair_new_user(&state, &settings, Some(&before), &agent).await?;
    let mut conn = state.pool.acquire().await?;
    let ids: Vec<i32> = agent.user_id.into_iter().collect();
    let user = crate::plugins::policy::basic_users(&mut conn, &urls(&state, &settings), &ids)
        .await?
        .pop();
    Ok(Json(json!({ "user": user })).into_response())
}

/// GET .../ai-agents/:id/export(.json): the agent as a file.
pub async fn export(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let Some(agent) = find(&mut conn, &id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    if agent.external_bot {
        return Ok(super::search::invalid_access(&state));
    }
    let data = transfer::export(&mut conn, &settings, &agent).await?;
    let name = crate::backup_restore::creator::parameterize(&agent.name);
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "application/json; charset=utf-8".to_string(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}.json\""),
            ),
        ],
        serde_json::to_string_pretty(&data).map_err(std::io::Error::other)?,
    )
        .into_response())
}

/// POST .../ai-agents/import(.json): an agent from an export with its
/// custom tools, created, or with `force` written over the one with its
/// name.
pub async fn import(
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
    let mut tx = state.pool.begin().await?;
    let settings = load_settings(&state, &mut tx).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let actor = actor_of(&guardian)?;
    let stopped = |e: ImportError| {
        let body = match e {
            ImportError::Conflicts(message, conflicts) => {
                json!({ "errors": [message], "conflicts": conflicts })
            }
            ImportError::Failed(message) => {
                json!({ "errors": [format!("Import failed: {message}")] })
            }
        };
        (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
    };
    let data = match transfer::payload(&p) {
        Ok(data) => data,
        Err(e) => return Ok(stopped(e)),
    };
    let force = p
        .get("force")
        .and_then(crate::plugins::ai::llm_model::cast_boolean)
        == Some(true);
    let name = data["agent"]
        .get("name")
        .and_then(crate::plugins::ai::llm_model::cast_string);
    let before = match name.filter(|_| force) {
        Some(name) => transfer::find_agent(&mut tx, &name).await?,
        None => None,
    };
    let cx = bot_user_context(&state, &settings);
    let mut agent = match transfer::import(&mut tx, &cx, &data, force).await? {
        Ok(agent) => agent,
        Err(e) => return Ok(stopped(e)),
    };
    ensure_agent_user(&state, &mut tx, &settings, &mut agent).await?;
    tx.commit().await?;
    flair_new_user(&state, &settings, before.as_ref(), &agent).await?;
    let mut conn = state.pool.acquire().await?;
    let status = match &before {
        Some(before) => {
            log_update(&mut conn, &state.i18n, actor, before, &agent).await?;
            StatusCode::OK
        }
        None => {
            log_creation(&mut conn, actor, &agent).await?;
            StatusCode::CREATED
        }
    };
    agent_response(&state, &mut conn, &settings, &agent, status).await
}

pub async fn stream_reply(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
) -> Result<Response, AppError> {
    later(
        &state,
        &guardian,
        "streaming an agent's reply (the AI bot, ROADMAP 202b5)",
    )
    .await
}

/// No route: GET of an agent (the resource has no show).
async fn no_route(State(state): State<AppState>) -> Response {
    super::topics::not_found_response(&state)
}

pub(crate) fn routes(mut router: axum::Router<AppState>) -> axum::Router<AppState> {
    use axum::routing::{get, post, put};
    for suffix in ["", ".json"] {
        router = router
            .route(&format!("{BASE}{suffix}"), get(index).post(create))
            .route(&format!("{BASE}/new{suffix}"), get(new))
            .route(&format!("{BASE}/external/new{suffix}"), get(new))
            .route(
                &format!("{BASE}/bot-candidates{suffix}"),
                get(ai_external_agents::bot_candidates),
            )
            .route(&format!("{BASE}/stream-reply{suffix}"), post(stream_reply))
            .route(&format!("{BASE}/import{suffix}"), post(import))
            .route(&format!("{BASE}/{{id}}/edit{suffix}"), get(edit))
            .route(
                &format!("{BASE}/{{id}}/external{suffix}"),
                get(ai_external_agents::external),
            )
            .route(
                &format!("{BASE}/{{id}}/api-key{suffix}"),
                post(ai_external_agents::generate_api_key),
            )
            .route(
                &format!("{BASE}/{{id}}/instructions-copied{suffix}"),
                put(ai_external_agents::instructions_copied),
            )
            .route(
                &format!("{BASE}/{{id}}/create-user{suffix}"),
                post(create_user),
            )
            .route(&format!("{BASE}/{{id}}/export{suffix}"), get(export));
    }
    router.route(
        &format!("{BASE}/{{id}}"),
        get(no_route).put(update).patch(update).delete(destroy),
    )
}
