//! discourse-ai's language model admin, DiscourseAi::Admin::AiLlmsController
//! (plugins/discourse-ai/app/controllers/discourse_ai/admin/
//! ai_llms_controller.rb) at /admin/plugins/discourse-ai/ai-llms: the
//! list with the form's metadata, a model, create, update, the deletion
//! preview, destroy and the connection test.
//!
//! The routes sit behind AdminConstraint (a 404 for anyone else) and
//! requires_plugin (a 404 while discourse-ai is off).

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::session::{bad_csrf, csrf_ok};
use crate::guardian::Guardian;
use crate::params;
use crate::plugins::ai::completions::{self, TOKENIZER_NAMES};
use crate::plugins::ai::llm_model::{self, LlmModel, Quota, QuotaValues};
use crate::plugins::ai::{self as plugin, credits, deletion, llm_validator, staff_log, usage};
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::url::Urls;
use crate::{AppError, AppState, Unsupported};

const BASE: &str = "/admin/plugins/discourse-ai/ai-llms";

pub(super) async fn load_settings(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
) -> Result<SiteSettings, AppError> {
    Ok(SiteSettings::load(conn, &state.site_setting_defs, &state.config.globals).await?)
}

/// AdminConstraint (no route for anyone but admins), then
/// requires_plugin.
pub(super) fn gate(
    state: &AppState,
    guardian: &Guardian,
    settings: &SiteSettings,
) -> Result<Option<Response>, AppError> {
    if !guardian.is_admin() || !plugin::enabled(settings)? {
        return Ok(Some(super::topics::not_found_response(state)));
    }
    Ok(None)
}

/// A write's params, its CSRF token checked.
pub(super) fn write_params(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    uri: &Uri,
    body: &Bytes,
) -> Result<Map<String, Value>, Box<Response>> {
    let p = params::parse(uri.query(), headers, body);
    let pairs: Vec<(String, String)> = p
        .iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect();
    if !csrf_ok(state, headers, &pairs, uri.path(), method.as_str()) {
        return Err(Box::new(bad_csrf()));
    }
    Ok(p)
}

/// `LlmModel.find(params[:id])`: the path's id (`.json` dropped, cast as
/// Rails casts "12abc" to 12).
async fn find(conn: &mut sqlx::PgConnection, raw: &str) -> Result<Option<LlmModel>, AppError> {
    let raw = raw.strip_suffix(".json").unwrap_or(raw);
    let t = raw.trim_start();
    if !t.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+') {
        return Ok(None);
    }
    Ok(LlmModel::find(conn, crate::ruby::to_i(t)).await?)
}

/// `render_json_error(model)`: 422 with the full messages.
pub(super) fn unprocessable(errors: Vec<String>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "errors": errors })),
    )
        .into_response()
}

pub(super) fn urls<'a>(state: &'a AppState, settings: &'a SiteSettings) -> Urls<'a> {
    Urls {
        config: &state.config,
        settings,
    }
}

/// LlmModelSerializer with its `ai_llm` root, the usage computed for it.
async fn model_response(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    model: &LlmModel,
    status: StatusCode,
) -> Result<Response, AppError> {
    model_response_with(state, conn, settings, model, status, None).await
}

/// The same, with the credit associations an update left loaded.
async fn model_response_with(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    model: &LlmModel,
    status: StatusCode,
    credits: Option<&credits::Loaded>,
) -> Result<Response, AppError> {
    let usage = usage::global_usage(conn, settings, &state.i18n).await?;
    let urls = urls(state, settings);
    let cx = llm_model::SerializeContext {
        urls: &urls,
        usage: &usage,
        credits,
    };
    let json = llm_model::model_json(conn, &cx, model).await?;
    Ok((status, Json(json!({ "ai_llm": json }))).into_response())
}

/// GET /admin/plugins/discourse-ai/ai-llms(.json): every model by display
/// name with what uses it, and the form's metadata.
pub async fn index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let usage = usage::global_usage(&mut conn, &settings, &state.i18n).await?;
    let urls = urls(&state, &settings);
    let cx = llm_model::SerializeContext {
        urls: &urls,
        usage: &usage,
        credits: None,
    };
    let mut llms = Vec::new();
    for model in LlmModel::all_by_display_name(&mut conn).await? {
        llms.push(llm_model::model_json(&mut conn, &cx, &model).await?);
    }
    let env = state.config.rails_env;
    let tokenizers: Vec<Value> = TOKENIZER_NAMES
        .iter()
        .map(|name| json!({ "id": name, "name": name.rsplit("::").next().unwrap_or(name) }))
        .collect();
    Ok(Json(json!({
        "ai_llms": llms,
        "meta": {
            "provider_params": llm_model::provider_params(&settings)?,
            "provider_capabilities": completions::provider_capabilities(env),
            "presets": completions::presets(),
            "providers": completions::provider_names(env),
            "tokenizers": tokenizers,
            "ai_secrets": usage::secrets_json(&mut conn).await?,
        },
    }))
    .into_response())
}

/// GET .../ai-llms/new(.json): an action without a template, which a JSON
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

/// GET .../ai-llms/:id/edit(.json): the model.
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
    let Some(model) = find(&mut conn, &id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    model_response(&state, &mut conn, &settings, &model, StatusCode::OK).await
}

/// The values a model is saved with, in COLUMNS' order less id.
async fn insert_model(conn: &mut sqlx::PgConnection, m: &LlmModel) -> Result<i64, sqlx::Error> {
    let now = crate::clock::now_naive();
    sqlx::query_scalar(
        "INSERT INTO llm_models (display_name, name, provider, tokenizer, max_prompt_tokens, url, \
         api_key, user_id, provider_params, vision_enabled, input_cost, cached_input_cost, \
         output_cost, max_output_tokens, cache_write_cost, allowed_attachment_types, ai_secret_id, \
         vision_llm_model_id, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $19) \
         RETURNING id",
    )
    .bind(&m.display_name)
    .bind(&m.name)
    .bind(&m.provider)
    .bind(&m.tokenizer)
    .bind(m.max_prompt_tokens)
    .bind(&m.url)
    .bind(&m.api_key)
    .bind(m.user_id)
    .bind(&m.provider_params)
    .bind(m.vision_enabled)
    .bind(m.input_cost)
    .bind(m.cached_input_cost)
    .bind(m.output_cost)
    .bind(m.max_output_tokens)
    .bind(m.cache_write_cost)
    .bind(&m.allowed_attachment_types)
    .bind(m.ai_secret_id)
    .bind(m.vision_llm_model_id)
    .bind(now)
    .fetch_one(conn)
    .await
}

/// Whether ActiveRecord would write the model (a column changed).
fn model_changed(before: &LlmModel, after: &LlmModel) -> bool {
    let normalized = |m: &LlmModel| LlmModel {
        created_at: before.created_at,
        updated_at: before.updated_at,
        ..m.clone()
    };
    normalized(before) != normalized(after)
}

async fn update_model(conn: &mut sqlx::PgConnection, m: &LlmModel) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE llm_models SET display_name = $2, name = $3, provider = $4, tokenizer = $5, \
         max_prompt_tokens = $6, url = $7, api_key = $8, provider_params = $9, vision_enabled = $10, \
         input_cost = $11, cached_input_cost = $12, output_cost = $13, max_output_tokens = $14, \
         cache_write_cost = $15, allowed_attachment_types = $16, ai_secret_id = $17, \
         vision_llm_model_id = $18, updated_at = $19 WHERE id = $1",
    )
    .bind(m.id)
    .bind(&m.display_name)
    .bind(&m.name)
    .bind(&m.provider)
    .bind(&m.tokenizer)
    .bind(m.max_prompt_tokens)
    .bind(&m.url)
    .bind(&m.api_key)
    .bind(&m.provider_params)
    .bind(m.vision_enabled)
    .bind(m.input_cost)
    .bind(m.cached_input_cost)
    .bind(m.output_cost)
    .bind(m.max_output_tokens)
    .bind(m.cache_write_cost)
    .bind(&m.allowed_attachment_types)
    .bind(m.ai_secret_id)
    .bind(m.vision_llm_model_id)
    .bind(crate::clock::now_naive())
    .execute(conn)
    .await?;
    Ok(())
}

async fn insert_quota(
    conn: &mut sqlx::PgConnection,
    model_id: i64,
    q: &QuotaValues,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO llm_quotas (group_id, llm_model_id, max_tokens, max_usages, max_cost, \
         duration_seconds, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5::numeric, $6, $7, $7)",
    )
    .bind(q.group_id)
    .bind(model_id)
    .bind(q.max_tokens.map(|v| v as i32))
    .bind(q.max_usages.map(|v| v as i32))
    .bind(q.max_cost_text())
    .bind(q.duration_seconds as i32)
    .bind(crate::clock::now_naive())
    .execute(conn)
    .await?;
    Ok(())
}

/// The quotas' summaries as the staff log writes them.
fn summaries(quotas: &[Quota]) -> String {
    quotas
        .iter()
        .map(|q| {
            llm_model::quota_summary(
                q.group_id,
                q.max_tokens.map(i64::from),
                q.max_usages.map(i64::from),
                q.max_cost.as_deref(),
                i64::from(q.duration_seconds),
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn validation_context<'a>(
    state: &'a AppState,
    settings: &'a SiteSettings,
    before: Option<&'a LlmModel>,
    requested_vision_mode: Option<&'a str>,
    quotas_invalid: bool,
) -> llm_model::ValidationContext<'a> {
    llm_model::ValidationContext {
        env: state.config.rails_env,
        settings,
        i18n: &state.i18n,
        before,
        requested_vision_mode,
        quotas_invalid,
    }
}

/// POST .../ai-llms(.json): a model with its quotas, logged.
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
    let actor = guardian
        .user()
        .ok_or(Unsupported("an admin without a user"))?
        .id;
    let ai_llm = p.get("ai_llm");
    let permitted = llm_model::permit(ai_llm, None, &settings)?;
    let mut model = LlmModel::new();
    let raw = llm_model::assign(&mut model, &permitted);
    // `params[:ai_llm][:llm_quotas]` raises NoMethodError without ai_llm.
    let Some(ai_llm) = ai_llm.filter(|v| v.is_object()) else {
        return Err(Unsupported("creating a model without ai_llm params (Rails raises)").into());
    };
    let quotas: Vec<QuotaValues> = llm_model::quota_params(ai_llm)?
        .unwrap_or_default()
        .iter()
        .map(|q| QuotaValues::assign(None, q))
        .collect();
    let quotas_invalid = quotas.iter().any(|q| !q.errors(&state.i18n).is_empty());
    let cx = validation_context(
        &state,
        &settings,
        None,
        permitted.requested_vision_mode.as_deref(),
        quotas_invalid,
    );
    let errors = llm_model::validate(&mut tx, &cx, &model, &raw).await?;
    if !errors.is_empty() {
        return Ok(unprocessable(errors));
    }
    model.id = insert_model(&mut tx, &model).await?;
    for q in &quotas {
        insert_quota(&mut tx, model.id, q).await?;
    }
    let saved = LlmModel::find(&mut tx, model.id)
        .await?
        .ok_or(Unsupported("a model gone after its insert"))?;
    let saved_quotas = Quota::in_table_order(&mut tx, model.id).await?;
    let quota_summary = (!saved_quotas.is_empty()).then(|| summaries(&saved_quotas));
    let api_key = saved.resolved_api_key(&mut tx).await?;
    staff_log::log_creation(&mut tx, actor, &saved, api_key.as_deref(), quota_summary).await?;
    let response = model_response(&state, &mut tx, &settings, &saved, StatusCode::CREATED).await?;
    tx.commit().await?;
    Ok(response)
}

/// The quotas as `params[:ai_llm][:llm_quotas]` sets them: those of other
/// groups destroyed, each given one found by group or built, then saved;
/// Err(the quota's errors) when one is invalid, all of it undone.
async fn update_quotas(
    conn: &mut sqlx::PgConnection,
    state: &AppState,
    model_id: i64,
    ai_llm: &Value,
) -> Result<Result<(), Vec<String>>, AppError> {
    let mut sp = sqlx::Connection::begin(&mut *conn).await?;
    let Some(params) = llm_model::quota_params(ai_llm)? else {
        sqlx::query("DELETE FROM llm_quotas WHERE llm_model_id = $1")
            .bind(model_id)
            .execute(&mut *sp)
            .await?;
        sp.commit().await?;
        return Ok(Ok(()));
    };
    let new_groups: Vec<i64> = params.iter().map(|q| q.group_id).collect();
    sqlx::query("DELETE FROM llm_quotas WHERE llm_model_id = $1 AND NOT (group_id = ANY($2))")
        .bind(model_id)
        .bind(&new_groups)
        .execute(&mut *sp)
        .await?;
    for q in &params {
        let existing: Option<Quota> = sqlx::query_as(&format!(
            "SELECT {} FROM llm_quotas WHERE llm_model_id = $1 AND group_id = $2 ORDER BY id LIMIT 1",
            llm_model::QUOTA_COLUMNS
        ))
        .bind(model_id)
        .bind(q.group_id)
        .fetch_optional(&mut *sp)
        .await?;
        let values = QuotaValues::assign(existing.as_ref(), q);
        let errors = values.errors(&state.i18n);
        if !errors.is_empty() {
            sp.rollback().await?;
            return Ok(Err(errors));
        }
        match existing {
            None => insert_quota(&mut sp, model_id, &values).await?,
            Some(row) => {
                // Only what changed is written (and touches updated_at); a
                // decimal compares by value.
                let cost_changed: bool =
                    sqlx::query_scalar("SELECT $1::numeric IS DISTINCT FROM $2::numeric")
                        .bind(row.max_cost.as_deref())
                        .bind(values.max_cost_text())
                        .fetch_one(&mut *sp)
                        .await?;
                let changed = cost_changed
                    || row.group_id != values.group_id
                    || row.max_tokens.map(i64::from) != values.max_tokens
                    || row.max_usages.map(i64::from) != values.max_usages
                    || i64::from(row.duration_seconds) != values.duration_seconds;
                if changed {
                    sqlx::query(
                        "UPDATE llm_quotas SET group_id = $2, max_tokens = $3, max_usages = $4, \
                         max_cost = $5::numeric, duration_seconds = $6, updated_at = $7 WHERE id = $1",
                    )
                    .bind(row.id)
                    .bind(values.group_id)
                    .bind(values.max_tokens.map(|v| v as i32))
                    .bind(values.max_usages.map(|v| v as i32))
                    .bind(values.max_cost_text())
                    .bind(values.duration_seconds as i32)
                    .bind(crate::clock::now_naive())
                    .execute(&mut *sp)
                    .await?;
                }
            }
        }
    }
    sp.commit().await?;
    Ok(Ok(()))
}

/// PUT/PATCH .../ai-llms/:id(.json): the quotas first (they stand even when
/// the model then fails validation, as Rails commits them on their own),
/// then a seeded model's credits, else the model itself; logged.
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
    let actor = guardian
        .user()
        .ok_or(Unsupported("an admin without a user"))?
        .id;
    let Some(model) = find(&mut tx, &id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    // `params[:ai_llm].key?` raises NoMethodError without ai_llm.
    let Some(ai_llm) = p.get("ai_llm").filter(|v| v.is_object()) else {
        return Err(Unsupported("updating a model without ai_llm params (Rails raises)").into());
    };
    let initial = model.clone();
    let initial_quotas = Quota::in_table_order(&mut tx, model.id).await?;
    if ai_llm.get("llm_quotas").is_some()
        && let Err(errors) = update_quotas(&mut tx, &state, model.id, ai_llm).await?
    {
        tx.commit().await?;
        return Ok(unprocessable(errors));
    }
    // handle_credit_allocation_update, then
    // handle_feature_credit_costs_update: a seeded model's, each saved on
    // its own (a RecordInvalid leaves what came before it).
    let mut loaded = credits::Loaded::default();
    if model.seeded()
        && let Some(given) = ai_llm.get("llm_credit_allocation")
    {
        match credits::update_allocation(&mut tx, &state.i18n, model.id, given).await? {
            Ok(a) => loaded.allocation = a,
            Err(errors) => {
                tx.commit().await?;
                return Ok(unprocessable(errors));
            }
        }
    }
    if model.seeded()
        && let Some(given) = ai_llm.get("llm_feature_credit_costs")
    {
        match credits::update_costs(&mut tx, &state.i18n, model.id, given).await? {
            Ok(costs) => loaded.costs = Some(costs),
            Err(errors) => {
                tx.commit().await?;
                return Ok(unprocessable(errors));
            }
        }
    }
    let current_quotas = Quota::in_table_order(&mut tx, model.id).await?;
    let quotas_changed = (initial_quotas != current_quotas).then(|| {
        format!(
            "{} → {}",
            summaries(&initial_quotas),
            summaries(&current_quotas)
        )
    });
    if model.seeded() {
        staff_log::log_update(
            &mut tx,
            &state.i18n,
            actor,
            &initial,
            &model,
            quotas_changed,
        )
        .await?;
        let response = model_response_with(
            &state,
            &mut tx,
            &settings,
            &model,
            StatusCode::OK,
            Some(&loaded),
        )
        .await?;
        tx.commit().await?;
        return Ok(response);
    }
    let permitted = llm_model::permit(Some(ai_llm), Some(&model), &settings)?;
    let mut updated = model.clone();
    let raw = llm_model::assign(&mut updated, &permitted);
    let cx = validation_context(
        &state,
        &settings,
        Some(&initial),
        permitted.requested_vision_mode.as_deref(),
        false,
    );
    let errors = llm_model::validate(&mut tx, &cx, &updated, &raw).await?;
    if !errors.is_empty() {
        tx.commit().await?;
        return Ok(unprocessable(errors));
    }
    if model_changed(&initial, &updated) {
        update_model(&mut tx, &updated).await?;
    }
    staff_log::log_update(
        &mut tx,
        &state.i18n,
        actor,
        &initial,
        &updated,
        quotas_changed,
    )
    .await?;
    let saved = LlmModel::find(&mut tx, model.id)
        .await?
        .ok_or(Unsupported("a model gone after its update"))?;
    let response = model_response(&state, &mut tx, &settings, &saved, StatusCode::OK).await?;
    tx.commit().await?;
    Ok(response)
}

/// `find_deletable_model`: the model, or the 404, or the 403 for a seeded
/// one.
async fn deletable(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    id: &str,
) -> Result<Result<LlmModel, Response>, AppError> {
    let Some(model) = find(conn, id).await? else {
        return Ok(Err(super::topics::not_found_response(state)));
    };
    if model.seeded() {
        let message = plugin::t(&state.i18n, "discourse_ai.llm.cannot_delete_builtin", &[]);
        return Ok(Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "errors": [message] })),
        )
            .into_response()));
    }
    Ok(Ok(model))
}

fn blocked(b: deletion::Blocked) -> Response {
    (
        StatusCode::CONFLICT,
        Json(plugin::json_error_skip_prefix(&b.0)),
    )
        .into_response()
}

/// GET .../ai-llms/:id/deletion(.json): what deleting it would take.
pub async fn deletion(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = load_settings(&state, &mut conn).await?;
    if let Some(r) = gate(&state, &guardian, &settings)? {
        return Ok(r);
    }
    let model = match deletable(&state, &mut conn, &id).await? {
        Ok(m) => m,
        Err(r) => return Ok(r),
    };
    let cx = deletion::Cx {
        settings: &settings,
        defs: &state.site_setting_defs,
        i18n: &state.i18n,
        config: &state.config,
    };
    Ok(match deletion::preview(&mut conn, &cx, &model).await? {
        Ok(json) => Json(json).into_response(),
        Err(b) => blocked(b),
    })
}

/// DELETE .../ai-llms/:id(.json): the model gone (and, when confirmed, the
/// site default cleared), logged.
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
    let actor = guardian
        .user()
        .ok_or(Unsupported("an admin without a user"))?
        .id;
    let model = match deletable(&state, &mut tx, &id).await? {
        Ok(m) => m,
        Err(r) => return Ok(r),
    };
    let flag = |key: &str| p.get(key).and_then(params::scalar).as_deref() == Some("true");
    let cx = deletion::Cx {
        settings: &settings,
        defs: &state.site_setting_defs,
        i18n: &state.i18n,
        config: &state.config,
    };
    let outcome = deletion::destroy(
        &mut tx,
        &cx,
        &state.bus,
        model.id,
        flag("reassign_agents"),
        flag("clear_site_default"),
        actor,
    )
    .await?;
    let (deleted, reassigned) = match outcome {
        Ok(done) => done,
        Err(b) => return Ok(blocked(b)),
    };
    staff_log::log_deletion(&mut tx, actor, &deleted, &reassigned).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// POST .../ai-llms/test(.json): whether the model answers. A seeded model
/// is tested as saved (its credentials are hidden from the form), any other
/// as the form describes it, its validation errors first.
pub async fn test(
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
    let actor = guardian
        .user()
        .ok_or(Unsupported("an admin without a user"))?
        .id;
    let limiter = crate::rate_limiter::RateLimiter::new(
        Some(crate::rate_limiter::LimitUser {
            id: actor,
            staff: true,
        }),
        &format!("llm_test_{actor}"),
        6,
        60,
    );
    if let Err(limit) = limiter
        .performed(&state.pool, state.config.rate_limits)
        .await?
    {
        return Ok(limit.into_response(&state.i18n));
    }
    let ai_llm = p.get("ai_llm");
    let given_id = ai_llm
        .and_then(|a| a.get("id"))
        .filter(|v| params::scalar(v).is_some_and(|s| !crate::ruby::is_blank(&s)));
    let mut model = match given_id {
        Some(v) => LlmModel::find(
            &mut conn,
            crate::ruby::to_i(&params::scalar(v).unwrap_or_default()),
        )
        .await?
        .filter(LlmModel::seeded),
        None => None,
    };
    if model.is_none() {
        let mut permitted = llm_model::permit(ai_llm, None, &settings)?;
        permitted
            .attrs
            .insert("display_name".into(), json!("LLM test"));
        let mut candidate = LlmModel::new();
        let raw = llm_model::assign(&mut candidate, &permitted);
        let cx = validation_context(
            &state,
            &settings,
            None,
            permitted.requested_vision_mode.as_deref(),
            false,
        );
        let errors = llm_model::validate(&mut conn, &cx, &candidate, &raw).await?;
        if !errors.is_empty() {
            return Ok(
                Json(json!({ "success": false, "validation_errors": errors })).into_response(),
            );
        }
        model = Some(candidate);
    }
    let model = model.ok_or(Unsupported("a model to test"))?;
    drop(conn);
    let cx = crate::plugins::ai::completions::Cx {
        pool: &state.pool,
        config: &state.config,
        settings: &settings,
        i18n: &state.i18n,
    };
    Ok(match llm_validator::run_test(&cx, &model).await? {
        Ok(()) => Json(json!({ "success": true })).into_response(),
        Err((error, mode)) => Json(json!({
            "success": false,
            "error": error.0,
            "failed_mode": mode.as_str(),
        }))
        .into_response(),
    })
}

/// No route: GET of the test action (so a link cannot run it) and of a
/// model (the resource has no show).
async fn no_route(State(state): State<AppState>) -> Response {
    super::topics::not_found_response(&state)
}

pub(crate) fn routes(mut router: axum::Router<AppState>) -> axum::Router<AppState> {
    use axum::routing::{get, post};
    for suffix in ["", ".json"] {
        router = router
            .route(&format!("{BASE}{suffix}"), get(index).post(create))
            .route(&format!("{BASE}/new{suffix}"), get(new))
            .route(&format!("{BASE}/test{suffix}"), post(test).get(no_route))
            .route(&format!("{BASE}/{{id}}/edit{suffix}"), get(edit))
            .route(&format!("{BASE}/{{id}}/deletion{suffix}"), get(deletion));
    }
    router.route(
        &format!("{BASE}/{{id}}"),
        get(no_route).put(update).patch(update).delete(destroy),
    )
}
