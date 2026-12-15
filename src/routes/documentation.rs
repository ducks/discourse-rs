//! The documentation plugin's controllers: Documentation::IndexesController
//! (PUT /documentation/indexes/:category_id, POST .../unindexed_topics,
//! and the standalone plugin's /doc-categories/ paths) and
//! DocsLegacyController (the old Docs plugin's /docs and
//! /knowledge-explorer redirects, while documentation_docs_legacy_enabled).

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use crate::plugins::documentation::{self as doc, Ctx, Raise, writes};
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

fn form_pairs(map: &Map<String, Value>) -> Vec<(String, String)> {
    map.iter()
        .filter_map(|(k, v)| crate::params::scalar(v).map(|v| (k.clone(), v)))
        .collect()
}

/// `failed_json.merge(errors:)` with a status.
fn failed(status: StatusCode, errors: Option<Vec<String>>) -> Response {
    let mut body = json!({ "failed": "FAILED" });
    if let Some(errors) = errors {
        body["errors"] = json!(errors);
    }
    (status, Json(body)).into_response()
}

/// A raised Discourse exception as ApplicationController renders it.
pub(crate) fn raised(state: &AppState, raise: &Raise) -> Response {
    match raise {
        Raise::InvalidParameters(m) => super::search::invalid_parameters(state, m),
        Raise::InvalidAccess(Some(key)) => super::search::invalid_access_with(state, key),
        Raise::InvalidAccess(None) => super::search::invalid_access(state),
        Raise::NotFound => super::topics::not_found_response(state),
    }
}

/// The before actions: requires_plugin, ensure_admin,
/// ensure_category_visible, ensure_index_editor_enabled. Err is the
/// refusal.
async fn guard(
    conn: &mut sqlx::PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    guardian: &crate::guardian::Guardian,
    ctx: &Ctx<'_>,
    category_id: &str,
) -> Result<Result<i64, Response>, AppError> {
    if !doc::enabled(settings)? {
        return Ok(Err(super::topics::not_found_response(state)));
    }
    if !guardian.is_admin() {
        return Ok(Err(super::search::invalid_access(state)));
    }
    let id = crate::ruby::to_i(category_id);
    let category = match i32::try_from(id) {
        Ok(id) => crate::category_serializer::GuardedCategory::load(&mut *conn, id).await?,
        Err(_) => None,
    };
    let visible = match &category {
        Some(c) => crate::category_serializer::can_see(&mut *conn, settings, guardian, c).await?,
        None => false,
    };
    if !visible {
        return Ok(Err(super::topics::not_found_response(state)));
    }
    if !doc::index_editor(settings)? {
        let index = doc::Index::load(&mut *conn, &ctx.urls, id).await?;
        if !index.as_ref().is_some_and(doc::Index::mode_direct) {
            return Ok(Err(super::search::invalid_access(state)));
        }
    }
    Ok(Ok(id))
}

/// PUT /documentation/indexes/:category_id: IndexSaver with the params'
/// sections (and force_direct).
pub async fn update(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(category_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = crate::params::parse(uri.query(), &headers, &body);
    if !super::session::csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "PUT") {
        return Ok(super::session::bad_csrf());
    }
    let mut tx = state.pool.begin().await?;
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    let ctx = Ctx::of(&state, &settings)?;
    let id = match guard(&mut tx, &state, &settings, &guardian, &ctx, &category_id).await? {
        Ok(id) => id,
        Err(response) => return Ok(response),
    };
    let sections = p.get("sections").cloned().unwrap_or(Value::Null);
    let force_direct = p.get("force_direct").is_some_and(writes::cast_bool);
    let outcome = writes::save_index(&mut tx, &ctx, id, &sections, force_direct).await?;
    match outcome {
        Ok(structure) => {
            tx.commit().await?;
            Ok(Json(json!({ "success": "OK", "index_structure": structure })).into_response())
        }
        Err(failure) => {
            tx.rollback().await?;
            Ok(match failure {
                writes::SaveFailure::CategoryNotFound => super::topics::not_found_response(&state),
                writes::SaveFailure::TopicManaged => super::search::invalid_access_with(
                    &state,
                    "documentation.errors.index_topic_managed",
                ),
                writes::SaveFailure::InvalidSections(e) => {
                    failed(StatusCode::BAD_REQUEST, Some(vec![e]))
                }
                writes::SaveFailure::PrivateTopic(e) => {
                    failed(StatusCode::UNPROCESSABLE_ENTITY, Some(vec![e]))
                }
            })
        }
    }
}

/// POST /documentation/indexes/:category_id/unindexed_topics:
/// UnindexedTopicsList, a page of the topics the index doesn't link.
pub async fn unindexed_topics(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(category_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = crate::params::parse(uri.query(), &headers, &body);
    if !super::session::csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(super::session::bad_csrf());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let ctx = Ctx::of(&state, &settings)?;
    let id = match guard(&mut conn, &state, &settings, &guardian, &ctx, &category_id).await? {
        Ok(id) => id,
        Err(response) => return Ok(response),
    };
    let params = match writes::UnindexedParams::parse(&ctx, &p) {
        Ok(params) => params,
        Err(attribute) => return Ok(super::search::invalid_parameters(&state, attribute)),
    };
    let body = writes::unindexed_topics(&mut conn, &ctx, &guardian, id, &params).await?;
    Ok(Json(body).into_response())
}

/// DocsLegacyController#redirect_url: a `topic` param goes to that topic
/// (its JSON for a .json request), else to documentation_homepage, else a
/// 404; the other query params follow.
pub async fn docs_legacy(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    // DocsLegacyConstraint: the routes don't exist otherwise.
    if !doc::enabled(&settings)? || !doc::legacy_mode(&settings)? {
        drop(conn);
        // The catch-all route the path would reach without them.
        return super::permalinks::show(State(state), AuthGuardian(guardian), headers, uri).await;
    }
    // request.format.json?: the .json path or a JSON Accept header.
    let json = uri.path().ends_with(".json")
        || headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.contains("application/json"));
    let query: Vec<(String, String)> = uri
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    let topic = query
        .iter()
        .find(|(k, _)| k == "topic")
        .map(|(_, v)| v.clone());
    let rest: Vec<(String, String)> = query.into_iter().filter(|(k, _)| k != "topic").collect();
    let suffix = if rest.is_empty() {
        String::new()
    } else {
        let mut s = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &rest {
            s.append_pair(k, v);
        }
        format!("?{}", s.finish())
    };
    let base_path = state.config.globals.relative_url_root().to_string();
    if let Some(topic) = topic {
        let id = crate::ruby::to_i(&topic);
        let row: Option<(i32, Option<String>)> =
            sqlx::query_as("SELECT id, slug FROM topics WHERE id = $1::bigint AND deleted_at IS NULL")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
        let visible = match &row {
            Some((id, _)) => !guardian
                .can_see_topic_ids(&mut conn, &settings, &[*id])
                .await?
                .is_empty(),
            None => false,
        };
        let Some((id, slug)) = row.filter(|_| visible) else {
            return Ok(if settings.get("detailed_404")?.truthy() {
                super::search::invalid_access(&state)
            } else {
                super::topics::not_found_response(&state)
            });
        };
        let urls = doc::UrlCx::new(&state.config, &settings)?;
        let mut url = urls.topic_url(slug.as_deref().unwrap_or(""), i64::from(id));
        if json {
            url.push_str(".json");
        }
        let _ = base_path;
        return Ok(found(format!("{url}{suffix}")));
    }
    match settings.get("documentation_homepage")?.presence() {
        Some(home) => Ok(found(format!("{home}{suffix}"))),
        None => Ok(super::topics::not_found_response(&state)),
    }
}

fn found(location: String) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
}

/// INDEX_PARAMS
const INDEX_PARAMS: [&str; 2] = ["doc_index_topic_id", "doc_index_sections"];

fn blank(v: Option<&Value>) -> bool {
    v.is_none_or(crate::category_writes::blank_param)
}

fn param_s(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// `including_topics_on_conversion?`
pub(crate) fn including_topics(p: &Map<String, Value>) -> bool {
    let types = match p.get("category_types") {
        Some(Value::Array(a)) => a.iter().any(|t| t == "documentation"),
        Some(Value::String(s)) => s == "documentation",
        _ => false,
    };
    types
        && p.get("category_type_settings")
            .and_then(Value::as_object)
            .and_then(|s| s.get("doc_include_topics"))
            .is_some_and(writes::cast_bool)
}

/// The documentation plugin's part of categories#update: what its
/// before and around actions decided, and the update params it takes
/// for its after_update callbacks.
#[derive(Default)]
pub(crate) struct CategoryUpdate {
    /// `sidebar_transaction?`: a refused update rolls back.
    pub sidebar_transaction: bool,
    pub topic_id: Option<Value>,
    pub sections: Option<Value>,
    /// Index refreshes CategoryIndexManager scheduled after the commit.
    pub refresh: Vec<i64>,
}

/// `authorize_documentation_index_params`, `with_sidebar_transaction`'s
/// revision check, and `category_params` setting aside the callback
/// params. Err is the refusal to render.
pub(crate) async fn before_category_update(
    conn: &mut sqlx::PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    guardian: &crate::guardian::Guardian,
    category: &crate::category_serializer::GuardedCategory,
    p: &mut Map<String, Value>,
) -> Result<Result<CategoryUpdate, Response>, AppError> {
    let enabled = doc::enabled(settings)?;
    let mut out = CategoryUpdate::default();
    let urls = doc::UrlCx::new(&state.config, settings)?;
    let current = doc::Index::load(&mut *conn, &urls, i64::from(category.id))
        .await?
        .and_then(|i| i.row.index_topic_id);
    let current_s = current.map(|c| c.to_string()).unwrap_or_default();
    if enabled && INDEX_PARAMS.iter().any(|k| p.contains_key(*k)) {
        if guardian.is_admin() {
            if !crate::category_serializer::can_see(&mut *conn, settings, guardian, category)
                .await?
            {
                return Ok(Err(super::topics::not_found_response(state)));
            }
            if blank(p.get("doc_index_topic_id"))
                && blank(p.get("doc_index_sections"))
                && (current.is_none() || including_topics(p))
            {
                p.remove("doc_index_topic_id");
            }
        } else {
            let topic = p.get("doc_index_topic_id");
            if !blank(p.get("doc_index_sections")) || (!blank(topic) && param_s(topic) != current_s)
            {
                return Ok(Err(super::search::invalid_access(state)));
            }
            for k in INDEX_PARAMS {
                p.remove(k);
            }
        }
    }
    out.sidebar_transaction = including_topics(p)
        || (enabled
            && guardian.is_admin()
            && p.contains_key("doc_index_revision")
            && INDEX_PARAMS.iter().any(|k| p.contains_key(*k)));
    if out.sidebar_transaction {
        doc::lock_categories(&mut *conn, &[i64::from(category.id)]).await?;
        let changes_index = !blank(p.get("doc_index_sections"))
            || (p.contains_key("doc_index_topic_id")
                && param_s(p.get("doc_index_topic_id")) != current_s);
        if p.contains_key("doc_index_revision") && changes_index {
            let mut keys = Map::new();
            if let Some(state) =
                doc::category_state(&mut *conn, settings, &urls, i64::from(category.id)).await?
            {
                state.category_keys(true, &mut keys);
            }
            if keys.get("doc_index_revision") != p.get("doc_index_revision") {
                let message = state
                    .i18n
                    .t("documentation.errors.sidebar_changed")
                    .unwrap_or("documentation.errors.sidebar_changed");
                return Ok(Err((
                    StatusCode::CONFLICT,
                    Json(json!({ "errors": [message] })),
                )
                    .into_response()));
            }
        }
    }
    // category_params: the registered params, scalars only, while the
    // plugin is enabled.
    if enabled {
        let scalar = |v: &Value| !matches!(v, Value::Array(_) | Value::Object(_));
        out.topic_id = p.get("doc_index_topic_id").filter(|v| scalar(v)).cloned();
        out.sections = p.get("doc_index_sections").filter(|v| scalar(v)).cloned();
    }
    Ok(Ok(out))
}

/// The plugin's `register_category_update_param_with_callback` callbacks
/// (Category's after_update), in registration order. A refusal is the
/// Raise to render.
pub(crate) async fn category_updated(
    conn: &mut sqlx::PgConnection,
    cx: &crate::category_writes::Cx<'_>,
    category_id: i32,
    update: &mut CategoryUpdate,
) -> Result<(), AppError> {
    let ctx = Ctx::from_writes(cx)?;
    let id = i64::from(category_id);
    if let Some(value) = update.topic_id.clone() {
        let value = &value;
        if writes::manage_index(&mut *conn, &ctx, id, value, None, Some(&mut update.refresh))
            .await?
            == writes::ManagerOutcome::EditorDisabled
        {
            return Err(Raise::InvalidAccess(None).into());
        }
    }
    let Some(value) = &update.sections else {
        return Ok(());
    };
    let text = param_s(Some(value));
    let data = if crate::ruby::is_blank(&text) {
        Value::Null
    } else {
        serde_json::from_str::<Value>(&text)
            .map_err(|_| Raise::InvalidParameters("doc_index_sections".into()))?
    };
    if data.is_null() {
        return Ok(());
    }
    let sections = match &data {
        Value::Object(h) => h.get("sections").cloned().unwrap_or(Value::Null),
        other => other.clone(),
    };
    let Some(list) = sections.as_array() else {
        return Err(Raise::InvalidParameters("doc_index_sections".into()).into());
    };
    if !doc::index_editor(cx.settings)? && !list.is_empty() {
        let index = doc::Index::load(&mut *conn, &ctx.urls, id).await?;
        if !index.as_ref().is_some_and(doc::Index::mode_direct) {
            return Err(Raise::InvalidAccess(None).into());
        }
    }
    match writes::save_index(&mut *conn, &ctx, id, &sections, false).await? {
        Ok(_) | Err(writes::SaveFailure::CategoryNotFound) => Ok(()),
        Err(writes::SaveFailure::TopicManaged) => Err(Raise::InvalidAccess(None).into()),
        Err(writes::SaveFailure::InvalidSections(e)) => Err(Raise::InvalidParameters(e).into()),
        Err(writes::SaveFailure::PrivateTopic(_)) => {
            Err(Raise::InvalidParameters(ctx.t("documentation.errors.private_topic")).into())
        }
    }
}

/// The Documentation type's keys of `category_type_settings`
/// (`configuration_schema_keys(:category_settings)`).
pub(crate) const TYPE_SETTING_KEYS: [&str; 2] = ["doc_initial_index", "doc_include_topics"];

/// categories#update re-running the Documentation type's
/// configure_category with its keys of category_type_settings, for a
/// category of that type and an admin (it enables a plugin).
pub(crate) async fn reconfigure_type(
    conn: &mut sqlx::PgConnection,
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    category_id: i32,
    settings_param: &Map<String, Value>,
    is_documentation: bool,
) -> Result<(), AppError> {
    if !is_documentation || !guardian.is_admin() {
        return Ok(());
    }
    let values: Map<String, Value> = settings_param
        .iter()
        .filter(|(k, _)| TYPE_SETTING_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if values.is_empty() {
        return Ok(());
    }
    let settings =
        SiteSettings::load(&mut *conn, &state.site_setting_defs, &state.config.globals).await?;
    let host = crate::pretty_text::Host::from_state(state);
    let cx = crate::category_writes::Cx {
        host: &host,
        bus: &state.bus,
        settings: &settings,
    };
    let ctx = Ctx::from_writes(&cx)?;
    writes::configure_category(
        &mut *conn,
        &ctx,
        &cx,
        guardian,
        i64::from(category_id),
        &values,
        true,
    )
    .await
}
