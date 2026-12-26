//! discourse-ai's custom tools admin, DiscourseAi::Admin::AiToolsController
//! (plugins/discourse-ai/app/controllers/discourse_ai/admin/
//! ai_tools_controller.rb) at /admin/plugins/discourse-ai/ai-tools: the
//! list with the form's metadata, a tool, create, update, destroy, export,
//! import, and the tools an API key may run.
//!
//! Refused: `test` and `run`, which run the tool's script (Rails runs it in
//! mini_racer; how the port runs custom tool JavaScript is an open question,
//! ROADMAP 202b8), and RAG uploads while embeddings are on
//! (RagDocumentFragment, ROADMAP 202e).

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::ai_llms::{gate, load_settings, unprocessable, urls, write_params};
use crate::plugins::ai::agents::ai_tool::{self, AiTool, Binding, Draft, ParamsError};
use crate::plugins::ai::agents::{catalog, rag, staff_log};
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported};

const BASE: &str = "/admin/plugins/discourse-ai/ai-tools";

fn params_error(e: ParamsError) -> Response {
    match e {
        ParamsError::Missing => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "errors": ["param is missing or the value is empty or invalid: ai_tool"]
            })),
        )
            .into_response(),
        ParamsError::InvalidParameters => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "errors": ["You supplied invalid parameters to the request: parameters"],
                "error_type": "invalid_parameters",
            })),
        )
            .into_response(),
    }
}

/// `AiTool.find(params[:id].to_i)`
async fn find(conn: &mut sqlx::PgConnection, raw: &str) -> Result<Option<AiTool>, AppError> {
    let raw = raw.strip_suffix(".json").unwrap_or(raw);
    Ok(AiTool::find(conn, crate::ruby::to_i(raw)).await?)
}

/// `LlmEnumerator.values_for_serialization`: every model's id, name and
/// vision, with the native tools it supports.
pub(crate) async fn llms_for_serialization(
    conn: &mut sqlx::PgConnection,
) -> Result<Vec<Value>, AppError> {
    let models: Vec<crate::plugins::ai::llm_model::LlmModel> = sqlx::query_as(&format!(
        "SELECT {} FROM llm_models ORDER BY id",
        crate::plugins::ai::llm_model::COLUMNS
    ))
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(models.len());
    for m in &models {
        let delegated = m.delegated_vision_configured()
            && m.vision_llm_model_id
                .and_then(|id| models.iter().find(|v| v.id == id))
                .is_some_and(|v| v.native_vision() && v.vision_llm_model_id.is_none());
        let supported: Vec<&str> = catalog::NATIVE_TOOLS
            .iter()
            .filter(|t| t.supported(&m.provider, m.url.as_deref()))
            .map(|t| t.id)
            .collect();
        out.push(json!({
            "id": m.id,
            "name": m.display_name,
            "vision_enabled": m.vision_enabled,
            "vision_mode": m.vision_mode(),
            "agent_image_capable": m.native_vision() || delegated,
            "supported_native_tools": supported,
        }));
    }
    Ok(out)
}

/// AiCustomToolSerializer under its `ai_tool` root.
async fn tool_response(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    tool: &AiTool,
    bindings: Option<&[Binding]>,
    status: StatusCode,
) -> Result<Response, AppError> {
    let urls = urls(state, settings);
    let json = ai_tool::serialize(conn, settings, &urls, tool, bindings).await?;
    Ok((status, Json(json!({ "ai_tool": json }))).into_response())
}

/// GET /admin/plugins/discourse-ai/ai-tools(.json): every tool with the
/// form's metadata.
pub async fn index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let urls = urls(&state, &settings);
    let mut tools = Vec::new();
    for tool in AiTool::all(&mut conn).await? {
        let bindings = ai_tool::bindings(&mut conn, tool.id).await?;
        tools.push(ai_tool::serialize(&mut conn, &settings, &urls, &tool, Some(&bindings)).await?);
    }
    let secrets: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, name FROM ai_secrets ORDER BY name, id")
            .fetch_all(&mut *conn)
            .await?;
    let secrets: Vec<Value> = secrets
        .into_iter()
        .map(|(id, name)| json!({ "id": id, "name": name }))
        .collect();
    let image_tools = catalog::custom_image_tools_exist(&mut conn).await?;
    Ok(Json(json!({
        "meta": {
            "presets": ai_tool::presets(&state.i18n),
            "llms": llms_for_serialization(&mut conn).await?,
            "ai_secrets": secrets,
            "settings": {
                "rag_images_enabled": settings.get("ai_rag_images_enabled")?.truthy(),
                "reserved_tool_names": catalog::reserved_tool_names(
                    &state.site_setting_defs,
                    &settings,
                    image_tools,
                )?,
            },
        },
        "ai_tools": tools,
    }))
    .into_response())
}

/// GET .../ai-tools/new(.json): an action without a template, which a JSON
/// request gets as 204.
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

/// GET .../ai-tools/:id/edit(.json): the tool.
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
    let Some(tool) = find(&mut conn, &id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    let bindings = ai_tool::bindings(&mut conn, tool.id).await?;
    tool_response(
        &state,
        &mut conn,
        &settings,
        &tool,
        Some(&bindings),
        StatusCode::OK,
    )
    .await
}

/// GET .../ai-tools/:id/export(.json): the tool without its bindings, as
/// an attachment named after its tool name.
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
    let Some(tool) = find(&mut conn, &id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    let mut response =
        tool_response(&state, &mut conn, &settings, &tool, None, StatusCode::OK).await?;
    let disposition = format!("attachment; filename=\"{}.json\"", tool.tool_name);
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(response)
}

/// A JSON value with its keys sorted, so values compare as Ruby's `==`
/// compares hashes (whatever their keys' order).
fn canonical(v: &Value) -> String {
    match v {
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", json!(k), canonical(&o[k])))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

/// The values a tool's log entries show, in `ai_tool_logger_fields`' order.
fn logger_fields(tool: &AiTool) -> Vec<staff_log::Field> {
    use staff_log::Field;
    let json =
        |v: &Value| Field::large("", Some(crate::ruby::inspect_json(v))).with_compare(canonical(v));
    let named = |mut f: Field, name: &'static str| {
        f.name = name;
        f
    };
    vec![
        Field::new("name", Some(tool.name.clone())),
        Field::new("tool_name", Some(tool.tool_name.clone())),
        Field::new("description", Some(tool.description.clone())),
        Field::new("summary", Some(tool.summary.clone())),
        Field::new("enabled", Some(tool.enabled.to_string())),
        Field::new("rag_chunk_tokens", Some(tool.rag_chunk_tokens.to_string())),
        Field::new(
            "rag_chunk_overlap_tokens",
            Some(tool.rag_chunk_overlap_tokens.to_string()),
        ),
        Field::new(
            "rag_llm_model_id",
            tool.rag_llm_model_id.map(|v| v.to_string()),
        ),
        Field::large("script", Some(tool.script.clone())),
        named(json(&tool.parameters), "parameters"),
        named(json(&tool.secret_contracts), "secret_contracts"),
    ]
}

async fn log_creation(
    conn: &mut sqlx::PgConnection,
    actor: i32,
    tool: &AiTool,
) -> Result<(), AppError> {
    let mut details = vec![("tool_id", tool.id.to_string())];
    if catalog::present(&tool.parameters) {
        let count = match &tool.parameters {
            Value::Array(a) => a.len(),
            Value::Object(o) => o.len(),
            _ => 0,
        };
        details.push(("parameter_count", count.to_string()));
    }
    staff_log::log_creation(
        conn,
        actor,
        "tool",
        details,
        &logger_fields(tool),
        &tool.name,
    )
    .await
}

async fn log_update(
    conn: &mut sqlx::PgConnection,
    i18n: &crate::i18n::I18n,
    actor: i32,
    before: &AiTool,
    after: &AiTool,
) -> Result<(), AppError> {
    staff_log::log_update(
        conn,
        i18n,
        actor,
        "tool",
        vec![("tool_id", after.id.to_string())],
        &logger_fields(before),
        &logger_fields(after),
        &[],
        &after.name,
    )
    .await
}

/// What saving a tool came to.
enum Saved {
    Ok(Box<AiTool>, Vec<Binding>),
    Invalid(Vec<String>),
}

/// `save_tool_with_optional_bindings` / `update_tool_with_optional_bindings`
/// inside the caller's transaction (rolled back unless Ok): the editor's
/// tool name check, the validations, the save, then the bindings given
/// (or, on an update without them, the orphans pruned).
#[allow(clippy::too_many_arguments)]
async fn save_tool(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    mut tool: AiTool,
    draft: &Draft,
    saved: Option<&AiTool>,
    editor: bool,
    given: &Value,
    actor: i32,
) -> Result<Saved, AppError> {
    if editor
        && let Some(message) = ai_tool::validate_editor_tool_name(
            conn,
            &state.site_setting_defs,
            settings,
            &state.i18n,
            &tool,
            saved,
        )
        .await?
    {
        return Ok(Saved::Invalid(vec![message]));
    }
    let errors = ai_tool::validate(conn, &state.i18n, &tool, draft).await?;
    if !errors.is_empty() {
        return Ok(Saved::Invalid(errors));
    }
    ai_tool::save(conn, &mut tool, saved).await?;
    let supplied = given
        .as_object()
        .is_some_and(|o| o.contains_key("secret_bindings"));
    let bindings = if supplied {
        let params = ai_tool::binding_params(given)?;
        match ai_tool::replace_bindings(conn, &state.i18n, &tool, &params, actor).await? {
            Ok(b) => b,
            Err(messages) => return Ok(Saved::Invalid(messages)),
        }
    } else {
        // The preloaded association is not reloaded after the prune, so
        // the response shows the bindings as they were.
        let before = ai_tool::bindings(conn, tool.id).await?;
        if saved.is_some() {
            ai_tool::prune_orphan_bindings(conn, &tool).await?;
        }
        before
    };
    Ok(Saved::Ok(Box::new(tool), bindings))
}

/// The upload ids `rag_uploads` gives (`attached_upload_ids`).
fn attached_upload_ids(given: &Value) -> Vec<Value> {
    given
        .get("rag_uploads")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|u| u.get("id").cloned()).collect())
        .unwrap_or_default()
}

fn actor_of(guardian: &crate::guardian::Guardian) -> Result<i32, AppError> {
    Ok(guardian
        .user()
        .ok_or(Unsupported("an admin without a user"))?
        .id)
}

/// POST .../ai-tools(.json): a tool from the editor, logged.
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
    let given = match ai_tool::require(&p) {
        Ok(v) => v.clone(),
        Err(e) => return Ok(params_error(e)),
    };
    let permitted = match ai_tool::permit(&given, true, None) {
        Ok(p) => p,
        Err(e) => return Ok(params_error(e)),
    };
    // Checked before saving: with embeddings on, linking is refused.
    rag::link_target_and_uploads(&mut tx, &settings, &attached_upload_ids(&given)).await?;
    let mut tool = AiTool::new(actor);
    let mut draft = Draft::default();
    ai_tool::assign(&mut tool, &mut draft, &permitted);
    let saved = save_tool(
        &state, &mut tx, &settings, tool, &draft, None, true, &given, actor,
    )
    .await?;
    let (tool, bindings) = match saved {
        Saved::Ok(t, b) => (*t, b),
        Saved::Invalid(errors) => return Ok(unprocessable(errors)),
    };
    tx.commit().await?;
    let mut conn = state.pool.acquire().await?;
    log_creation(&mut conn, actor, &tool).await?;
    tool_response(
        &state,
        &mut conn,
        &settings,
        &tool,
        Some(&bindings),
        StatusCode::CREATED,
    )
    .await
}

/// PUT/PATCH .../ai-tools/:id(.json): the tool from the editor, logged.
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
    let given = match ai_tool::require(&p) {
        Ok(v) => v.clone(),
        Err(e) => return Ok(params_error(e)),
    };
    let permitted = match ai_tool::permit(&given, true, Some(&before)) {
        Ok(p) => p,
        Err(e) => return Ok(params_error(e)),
    };
    rag::update_target_uploads(&mut tx, &settings, &attached_upload_ids(&given)).await?;
    let mut tool = before.clone();
    let mut draft = before.draft();
    ai_tool::assign(&mut tool, &mut draft, &permitted);
    let saved = save_tool(
        &state,
        &mut tx,
        &settings,
        tool,
        &draft,
        Some(&before),
        true,
        &given,
        actor,
    )
    .await?;
    let (tool, bindings) = match saved {
        Saved::Ok(t, b) => (*t, b),
        Saved::Invalid(errors) => return Ok(unprocessable(errors)),
    };
    tx.commit().await?;
    let mut conn = state.pool.acquire().await?;
    log_update(&mut conn, &state.i18n, actor, &before, &tool).await?;
    tool_response(
        &state,
        &mut conn,
        &settings,
        &tool,
        Some(&bindings),
        StatusCode::OK,
    )
    .await
}

/// DELETE .../ai-tools/:id(.json): the tool gone, logged.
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
    if let Err(r) = write_params(&state, &method, &headers, &uri, &body) {
        return Ok(*r);
    }
    let mut tx = state.pool.begin().await?;
    let settings = load_settings(&state, &mut tx).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let actor = actor_of(&guardian)?;
    let Some(tool) = find(&mut tx, &id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    ai_tool::destroy(&mut tx, tool.id).await?;
    staff_log::log_deletion(
        &mut tx,
        actor,
        "tool",
        vec![
            ("tool_id", tool.id.to_string()),
            ("name", tool.name.clone()),
            ("tool_name", tool.tool_name.clone()),
        ],
        &tool.name,
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// POST .../ai-tools/import(.json): a tool from an export, created, or
/// with `force=true` written over the one with its tool name.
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
    let given = match ai_tool::require(&p) {
        Ok(v) => v.clone(),
        Err(e) => return Ok(params_error(e)),
    };
    let permitted = match ai_tool::permit(&given, true, None) {
        Ok(p) => p,
        Err(e) => return Ok(params_error(e)),
    };
    let tool_name = permitted
        .attrs
        .get("tool_name")
        .and_then(crate::plugins::ai::llm_model::cast_string);
    let existing: Option<AiTool> = match &tool_name {
        Some(name) => {
            sqlx::query_as(&format!(
                "SELECT {} FROM ai_tools WHERE tool_name = $1 ORDER BY id LIMIT 1",
                ai_tool::COLUMNS
            ))
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?
        }
        None => None,
    };
    let force = p
        .get("force")
        .and_then(crate::params::scalar)
        .is_some_and(|f| f.to_lowercase() == "true");
    if let Some(before) = existing {
        if !force {
            let message = format!(
                "Tool with tool_name '{}' already exists. Use force=true to overwrite.",
                tool_name.unwrap_or_default()
            );
            return Ok((StatusCode::CONFLICT, Json(json!({ "errors": [message] }))).into_response());
        }
        let mut tool = before.clone();
        let mut draft = before.draft();
        ai_tool::assign(&mut tool, &mut draft, &permitted);
        let saved = save_tool(
            &state,
            &mut tx,
            &settings,
            tool,
            &draft,
            Some(&before),
            false,
            &given,
            actor,
        )
        .await?;
        let (tool, bindings) = match saved {
            Saved::Ok(t, b) => (*t, b),
            Saved::Invalid(errors) => return Ok(unprocessable(errors)),
        };
        tx.commit().await?;
        let mut conn = state.pool.acquire().await?;
        log_update(&mut conn, &state.i18n, actor, &before, &tool).await?;
        return tool_response(
            &state,
            &mut conn,
            &settings,
            &tool,
            Some(&bindings),
            StatusCode::OK,
        )
        .await;
    }
    let mut tool = AiTool::new(actor);
    let mut draft = Draft::default();
    ai_tool::assign(&mut tool, &mut draft, &permitted);
    let saved = save_tool(
        &state, &mut tx, &settings, tool, &draft, None, false, &given, actor,
    )
    .await?;
    let (tool, bindings) = match saved {
        Saved::Ok(t, b) => (*t, b),
        Saved::Invalid(errors) => return Ok(unprocessable(errors)),
    };
    tx.commit().await?;
    let mut conn = state.pool.acquire().await?;
    log_creation(&mut conn, actor, &tool).await?;
    tool_response(
        &state,
        &mut conn,
        &settings,
        &tool,
        Some(&bindings),
        StatusCode::CREATED,
    )
    .await
}

/// POST .../ai-tools/:id/test: runs the tool's script.
pub async fn test(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    Err(Unsupported(
        "running a custom AI tool's script (Rails' mini_racer; an open question, ROADMAP 202b)",
    )
    .into())
}

/// `is_api? && !is_user_api?`: an admin API key makes the request.
fn admin_api(headers: &HeaderMap) -> bool {
    use crate::session::{api_key::HEADER_API_KEY, user_api_key::HEADER_USER_API_KEY};
    headers.contains_key(HEADER_API_KEY) && !headers.contains_key(HEADER_USER_API_KEY)
}

/// GET .../ai-tools/runnable(.json): the enabled tools the request's API
/// key may run: any for an unscoped key, else those its `ai:run_custom_tool`
/// scopes name (any when one of them names none).
pub async fn runnable(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    if !admin_api(&headers) {
        return Ok(super::search::invalid_access(&state));
    }
    let key = headers
        .get(crate::session::api_key::HEADER_API_KEY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let scopes: Vec<(String, String, Option<Value>)> = sqlx::query_as(
        "SELECT s.resource, s.action, s.allowed_parameters FROM api_key_scopes s \
         JOIN api_keys k ON k.id = s.api_key_id WHERE k.revoked_at IS NULL \
         AND (k.expires_at IS NULL OR k.expires_at > now()) AND k.key_hash = $1 ORDER BY s.id",
    )
    .bind(crate::session::user_api_key::hash_key(key))
    .fetch_all(&mut *conn)
    .await?;
    let mut only: Option<Vec<i64>> = None;
    if !scopes.is_empty() {
        let named: Vec<Vec<String>> = scopes
            .iter()
            .filter(|(resource, action, _)| resource == "ai" && action == "run_custom_tool")
            .map(|(_, _, allowed)| tool_ids(allowed.as_ref()))
            .collect();
        if named.is_empty() {
            return Ok(super::search::invalid_access(&state));
        }
        if named.iter().all(|ids| !ids.is_empty()) {
            // `grep(/\A[1-9]\d*\z/)`
            only = Some(
                named
                    .iter()
                    .flatten()
                    .filter(|id| !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit()))
                    .filter_map(|id| id.parse().ok())
                    .collect(),
            );
        }
    }
    let tools: Vec<AiTool> = sqlx::query_as(&format!(
        "SELECT {} FROM ai_tools WHERE enabled AND ($1::bigint[] IS NULL OR id = ANY($1)) \
         ORDER BY name",
        ai_tool::COLUMNS
    ))
    .bind(only)
    .fetch_all(&mut *conn)
    .await?;
    let tools: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "id": t.id,
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters,
                "tool_name": t.tool_name,
            })
        })
        .collect();
    Ok(Json(json!({ "ai_tools": tools })).into_response())
}

/// `Array(scope.allowed_parameters&.dig("tool_id"))`, its strings.
fn tool_ids(allowed: Option<&Value>) -> Vec<String> {
    match allowed.and_then(|a| a.get("tool_id")) {
        Some(Value::Array(ids)) => ids
            .iter()
            .map(|id| id.as_str().unwrap_or_default().to_string())
            .collect(),
        Some(Value::String(id)) => vec![id.clone()],
        _ => Vec::new(),
    }
}

/// POST .../ai-tools/:tool_id/run: runs a tool for an API key.
pub async fn run(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    if !admin_api(&headers) {
        return Ok(super::search::invalid_access(&state));
    }
    Err(Unsupported("running custom AI tools through the API (ROADMAP 202b8)").into())
}

/// No route: GET of a tool (the resource has no show).
async fn no_route(State(state): State<AppState>) -> Response {
    super::topics::not_found_response(&state)
}

pub(crate) fn routes(mut router: axum::Router<AppState>) -> axum::Router<AppState> {
    use axum::routing::{get, post};
    for suffix in ["", ".json"] {
        router = router
            .route(&format!("{BASE}{suffix}"), get(index).post(create))
            .route(&format!("{BASE}/new{suffix}"), get(new))
            .route(&format!("{BASE}/import{suffix}"), post(import))
            .route(&format!("{BASE}/runnable{suffix}"), get(runnable))
            .route(&format!("{BASE}/{{id}}/edit{suffix}"), get(edit))
            .route(&format!("{BASE}/{{id}}/export{suffix}"), get(export))
            .route(&format!("{BASE}/{{id}}/test{suffix}"), post(test))
            .route(&format!("{BASE}/{{id}}/run{suffix}"), post(run));
    }
    router.route(
        &format!("{BASE}/{{id}}"),
        get(no_route).put(update).patch(update).delete(destroy),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_attached_upload_ids() {
        let given = json!({ "rag_uploads": [{ "id": 3 }, { "x": 1 }] });
        assert_eq!(attached_upload_ids(&given), vec![json!(3)]);
        assert!(attached_upload_ids(&json!({})).is_empty());
    }
}
