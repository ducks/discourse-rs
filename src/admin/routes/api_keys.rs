//! /admin/api/keys: Admin::ApiController (admins; everyone else 404s, as
//! AdminConstraint has it). Listing, showing, creating (global, for one
//! user, read only or granular with allowed parameters), describing,
//! revoking, restoring and destroying admin API keys, each logged; and the
//! scopes a key can be given (crate::api_key_scopes).

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::api_key_scopes;
use crate::screened::Cidr;
use crate::second_factor_auth::{Action, Initiator};
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::url::Urls;
use crate::{AppError, AppState, Unsupported};

/// UserHistory.actions
const API_KEY_CREATE: i32 = 80;
const API_KEY_UPDATE: i32 = 81;
const API_KEY_DESTROY: i32 = 82;
/// `INDEX_LIMIT`
const INDEX_LIMIT: i64 = 50;

/// `ApiKey.scope_modes`
fn scope_mode_name(mode: Option<i32>) -> Value {
    match mode {
        Some(0) => json!("global"),
        Some(1) => json!("read_only"),
        Some(2) => json!("granular"),
        _ => Value::Null,
    }
}

fn admin_only(state: &AppState, guardian: &crate::guardian::Guardian) -> Option<Response> {
    (!guardian.is_admin()).then(|| crate::routes::topics::not_found_response(state))
}

/// check_xhr: the admin pages themselves are Ember's.
fn refuse_html(uri: &Uri, headers: &HeaderMap) -> Result<(), AppError> {
    if crate::routes::wants_json(uri.query(), headers) || uri.path().ends_with(".json") {
        return Ok(());
    }
    Err(Unsupported("the admin API keys pages (Ember)").into())
}

fn strip_json(id: &str) -> &str {
    id.strip_suffix(".json").unwrap_or(id)
}

fn pairs(p: &Map<String, Value>) -> Vec<(String, String)> {
    p.iter()
        .filter_map(|(k, v)| crate::params::scalar(v).map(|v| (k.clone(), v)))
        .collect()
}

async fn settings(state: &AppState, conn: &mut PgConnection) -> Result<SiteSettings, AppError> {
    Ok(SiteSettings::load(conn, &state.site_setting_defs, &state.config.globals).await?)
}

/// BasicUserSerializer (no include_status: no status), or null.
async fn basic_user(
    conn: &mut PgConnection,
    urls: &Urls<'_>,
    id: Option<i32>,
) -> Result<Value, AppError> {
    let Some(id) = id else {
        return Ok(Value::Null);
    };
    let row: Option<(String, Option<String>, Option<i32>)> =
        sqlx::query_as("SELECT username, name, uploaded_avatar_id FROM users WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((username, name, avatar)) = row else {
        return Ok(Value::Null);
    };
    let logo = crate::admin::users::logo_small_url(&mut *conn, urls.settings).await?;
    let mut out = Map::new();
    out.insert("id".into(), json!(id));
    out.insert("username".into(), json!(username));
    if urls.settings.get("enable_names")?.truthy() {
        out.insert("name".into(), json!(name));
    }
    out.insert(
        "avatar_template".into(),
        json!(crate::avatar::avatar_template(
            urls,
            id,
            &username,
            avatar,
            logo.as_deref()
        )?),
    );
    Ok(Value::Object(out))
}

#[derive(sqlx::FromRow)]
pub(crate) struct KeyRow {
    pub(crate) id: i32,
    user_id: Option<i32>,
    created_by_id: Option<i32>,
    truncated_key: String,
    description: Option<String>,
    scope_mode: Option<i32>,
    last_used_at: Option<chrono::NaiveDateTime>,
    created_at: chrono::NaiveDateTime,
    updated_at: chrono::NaiveDateTime,
    revoked_at: Option<chrono::NaiveDateTime>,
    expires_at: Option<chrono::NaiveDateTime>,
    allowed_ips: Option<Vec<String>>,
    allowed_ips_include_default: bool,
}

impl KeyRow {
    fn ips(&self) -> Vec<crate::screened::Cidr> {
        crate::api_key_ips::from_column(self.allowed_ips.as_deref())
    }
}

const KEY_COLUMNS: &str = "id, user_id, created_by_id, truncated_key, description, scope_mode, \
    last_used_at, created_at, updated_at, revoked_at, expires_at, \
    allowed_ips::text[] AS allowed_ips, allowed_ips_include_default";

async fn find(conn: &mut PgConnection, id: i32) -> Result<Option<KeyRow>, AppError> {
    Ok(
        sqlx::query_as(&format!("SELECT {KEY_COLUMNS} FROM api_keys WHERE id = $1"))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?,
    )
}

fn time(t: chrono::NaiveDateTime) -> Value {
    json!(crate::topic_list::time_json(t))
}

/// ApiKeyScopeSerializer
fn scope_json(
    settings: &SiteSettings,
    resource: &str,
    action: &str,
    allowed: Option<Value>,
) -> Result<Value, AppError> {
    let mapping = api_key_scopes::enabled_mapping(resource, action, settings)?;
    Ok(json!({
        "resource": resource,
        "action": action.replace('_', " "),
        "parameters": mapping.and_then(|m| m.restrictable_parameters()).unwrap_or_default(),
        "urls": mapping.map(|m| m.urls.clone()).unwrap_or_default(),
        "allowed_parameters": allowed.unwrap_or(Value::Null),
        "key": action,
    }))
}

/// ApiKeySerializer (`key` only when just created).
pub(crate) async fn key_json(
    conn: &mut PgConnection,
    urls: &Urls<'_>,
    k: &KeyRow,
    plain_key: Option<&str>,
) -> Result<Value, AppError> {
    let scopes: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT resource, action, allowed_parameters::text FROM api_key_scopes \
         WHERE api_key_id = $1 ORDER BY id",
    )
    .bind(k.id)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Map::new();
    out.insert("id".into(), json!(k.id));
    if let Some(key) = plain_key {
        out.insert("key".into(), json!(key));
    }
    out.insert("truncated_key".into(), json!(k.truncated_key));
    out.insert("description".into(), json!(k.description));
    out.insert("scope_mode".into(), scope_mode_name(k.scope_mode));
    out.insert(
        "last_used_at".into(),
        json!(k.last_used_at.map(crate::topic_list::time_json)),
    );
    out.insert("created_at".into(), time(k.created_at));
    out.insert("updated_at".into(), time(k.updated_at));
    out.insert(
        "revoked_at".into(),
        json!(k.revoked_at.map(crate::topic_list::time_json)),
    );
    out.insert(
        "expires_at".into(),
        json!(k.expires_at.map(crate::topic_list::time_json)),
    );
    // The site default only on admin-only key responses (b5847f48434).
    let default = crate::api_key_ips::DefaultAllowed::load(urls.settings)?;
    out.insert(
        "allowed_ips".into(),
        json!(crate::api_key_ips::format_acl(
            &k.ips(),
            k.allowed_ips_include_default
        )),
    );
    out.insert("default_allowed_ips".into(), json!(default.formatted()));
    out.insert("allowed_ips_invalid".into(), json!(false));
    out.insert("default_allowed_ips_invalid".into(), json!(default.invalid));
    out.insert("user".into(), basic_user(conn, urls, k.user_id).await?);
    out.insert(
        "created_by".into(),
        basic_user(conn, urls, k.created_by_id).await?,
    );
    out.insert(
        "api_key_scopes".into(),
        Value::Array(
            scopes
                .into_iter()
                .map(|(r, a, allowed)| {
                    let allowed = allowed.and_then(|t| serde_json::from_str(&t).ok());
                    scope_json(urls.settings, &r, &a, allowed)
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
    );
    Ok(Value::Object(out))
}

/// `ORDER_CLAUSES`: by (order, asc), revoked keys last.
fn order_clause(order: &str, asc: bool) -> &'static str {
    match (order, asc) {
        ("last_used_at", false) => {
            "(revoked_at IS NOT NULL) ASC, last_used_at DESC NULLS LAST, revoked_at DESC NULLS FIRST, id DESC"
        }
        ("last_used_at", true) => {
            "(revoked_at IS NOT NULL) ASC, last_used_at ASC NULLS FIRST, revoked_at DESC NULLS FIRST, id ASC"
        }
        (_, true) => {
            "(revoked_at IS NOT NULL) ASC, created_at ASC, revoked_at DESC NULLS FIRST, id ASC"
        }
        (_, false) => {
            "(revoked_at IS NOT NULL) ASC, created_at DESC, revoked_at DESC NULLS FIRST, id DESC"
        }
    }
}

/// `KEY_FILTERS`, in order.
const KEY_FILTERS: [&str; 5] = [
    "username",
    "uses_default",
    "created_by_id",
    "created_from",
    "created_through",
];
/// `AUDIT_FILTERS`
const AUDIT_FILTERS: [&str; 3] = ["created_by_id", "created_from", "created_through"];

/// `normalized_key_filters`: each given filter stripped, blanks (and
/// `uses_default=false`) dropped; Err names the first invalid one.
pub(crate) fn normalized_key_filters(
    params: &Map<String, Value>,
) -> Result<Vec<(&'static str, String)>, &'static str> {
    let mut out = Vec::new();
    for name in KEY_FILTERS {
        let value = match params.get(name) {
            None | Some(Value::Null) => continue,
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) if name == "created_by_id" && n.is_i64() => n.to_string(),
            Some(Value::Bool(b)) if name == "uses_default" => b.to_string(),
            Some(_) => return Err(name),
        };
        let value = crate::ruby::strip(&value).to_string();
        if value.is_empty() || (name == "uses_default" && value == "false") {
            continue;
        }
        if name == "uses_default" && value != "true" {
            return Err(name);
        }
        out.push((name, value));
    }
    Ok(out)
}

/// What `audit_conditions` narrows the keys to: those a bot created in a
/// window.
pub(crate) struct Audit {
    pub creator: i32,
    pub from: chrono::NaiveDateTime,
    pub through: chrono::NaiveDateTime,
}

fn filter<'a>(filters: &'a [(&'static str, String)], name: &str) -> Option<&'a str> {
    filters
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v.as_str())
}

/// `audit_conditions`: None without an audit filter, else all three
/// (Err names the first that is missing or invalid).
pub(crate) fn audit_conditions(
    filters: &[(&'static str, String)],
) -> Result<Option<Audit>, &'static str> {
    if !filters.iter().any(|(n, _)| AUDIT_FILTERS.contains(n)) {
        return Ok(None);
    }
    let creator = filter(filters, "created_by_id").unwrap_or_default();
    let digits = creator.strip_prefix('-').unwrap_or("");
    let creator = if creator.starts_with('-')
        && (1..=10).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        creator
            .parse::<i64>()
            .ok()
            .filter(|n| (-2_147_483_648..=-1).contains(n))
    } else {
        None
    };
    let Some(creator) = creator else {
        return Err("created_by_id");
    };
    let time = |name: &'static str| {
        crate::ruby::time_iso8601(filter(filters, name).unwrap_or_default())
            .map(|t| t.naive_utc())
            .ok_or(name)
    };
    Ok(Some(Audit {
        creator: creator as i32,
        from: time("created_from")?,
        through: time("created_through")?,
    }))
}

/// The index's conditions: not hidden, then the filters' ($1 the
/// username, $2.. the audit window).
const INDEX_WHERE: &str = "NOT hidden \
    AND (NOT $1 OR (api_keys.revoked_at IS NULL \
         AND (api_keys.expires_at IS NULL OR api_keys.expires_at > now()) \
         AND allowed_ips_include_default)) \
    AND ($2::text IS NULL OR user_id IN (SELECT id FROM users WHERE username_lower = $2)) \
    AND ($3::int IS NULL OR (created_by_id = $3 AND created_at BETWEEN $4 AND $5))";

/// GET /admin/api/keys(.json) and /admin/api(.json): the keys that are
/// not hidden, revoked last, by creation or last use, narrowed by user,
/// by including the default allowlist, or to those a bot created in a
/// window.
pub async fn index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if let Some(r) = admin_only(&state, &guardian) {
        return Ok(r);
    }
    if !wants_json(&uri, &headers) {
        // adminApi's index route goes on to the keys.
        if !uri.path().trim_end_matches('/').ends_with("/keys") {
            let base = state.config.globals.relative_url_root();
            return Ok(
                axum::response::Redirect::to(&format!("{base}/admin/api/keys")).into_response(),
            );
        }
        return page(&state, &guardian, &headers, &uri, Page::Index).await;
    }
    let q = crate::params::parse_query(uri.query().unwrap_or_default());
    let offset = q
        .get("offset")
        .and_then(crate::params::scalar)
        .map_or(0, |o| crate::ruby::to_i(&o));
    // fetch_limit_from_params(default: INDEX_LIMIT, max: INDEX_LIMIT)
    let limit = match q.get("limit") {
        None => INDEX_LIMIT,
        Some(v) => match crate::params::scalar(v).and_then(|s| s.trim().parse::<i64>().ok()) {
            Some(n) if (0..=INDEX_LIMIT).contains(&n) => n,
            _ => return Ok(crate::routes::search::invalid_parameters(&state, "limit")),
        },
    };
    let order = q
        .get("order")
        .and_then(crate::params::scalar)
        .filter(|o| !crate::ruby::is_blank(o));
    if let Some(o) = &order
        && o != "created_at"
        && o != "last_used_at"
    {
        return Ok(crate::routes::search::invalid_parameters(&state, "order"));
    }
    let asc = q.get("asc").and_then(crate::params::scalar).as_deref() == Some("true");
    let filters = match normalized_key_filters(&q) {
        Ok(f) => f,
        Err(name) => return Ok(crate::routes::search::invalid_parameters(&state, name)),
    };
    let audit = match audit_conditions(&filters) {
        Ok(a) => a,
        Err(name) => return Ok(crate::routes::search::invalid_parameters(&state, name)),
    };
    let uses_default = filter(&filters, "uses_default").is_some();
    let user = filter(&filters, "username").map(crate::avatar::normalize_username);
    let mut conn = state.pool.acquire().await?;
    let settings = settings(&state, &mut conn).await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let mut out = Map::new();
    let total = if filters.len() == 1 && uses_default {
        let (all, visible) = crate::api_key_ips::default_ip_key_counts(&mut conn).await?;
        out.insert("total_keys_using_default".into(), json!(all));
        visible
    } else {
        sqlx::query_scalar(&format!(
            "SELECT count(*) FROM api_keys WHERE {INDEX_WHERE}"
        ))
        .bind(uses_default)
        .bind(user.as_deref())
        .bind(audit.as_ref().map(|a| a.creator))
        .bind(audit.as_ref().map(|a| a.from))
        .bind(audit.as_ref().map(|a| a.through))
        .fetch_one(&mut *conn)
        .await?
    };
    let query = KeysQuery {
        uses_default,
        user: user.as_deref(),
        audit: audit.as_ref(),
        order: order_clause(order.as_deref().unwrap_or("created_at"), asc),
        offset,
        limit,
    };
    let keys = keys_doc(&mut conn, &urls, &query).await?;
    let load_more = (limit > 0 && offset + limit < total).then(|| {
        let mut pairs = vec![
            ("limit".to_string(), limit.to_string()),
            ("offset".to_string(), (offset + limit).to_string()),
        ];
        if let Some(o) = &order {
            pairs.push(("order".to_string(), o.clone()));
        }
        if asc {
            pairs.push(("asc".to_string(), "true".to_string()));
        }
        for (name, value) in &filters {
            pairs.push((name.to_string(), value.clone()));
        }
        pairs.sort();
        let enc = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        let query = pairs
            .iter()
            .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
            .collect::<Vec<_>>()
            .join("&");
        format!(
            "{}/admin/api/keys.json?{query}",
            state.config.globals.relative_url_root()
        )
    });
    out.insert("keys".into(), Value::Array(keys));
    out.insert("offset".into(), json!(offset));
    out.insert("limit".into(), json!(limit));
    out.insert("total_rows_keys".into(), json!(total));
    out.insert("load_more_keys".into(), json!(load_more));
    Ok(Json(Value::Object(out)).into_response())
}

/// One page of the index.
struct KeysQuery<'a> {
    uses_default: bool,
    user: Option<&'a str>,
    audit: Option<&'a Audit>,
    order: &'static str,
    offset: i64,
    limit: i64,
}

/// The index's keys (BasicApiKeySerializer).
async fn keys_doc(
    conn: &mut PgConnection,
    urls: &Urls<'_>,
    q: &KeysQuery<'_>,
) -> Result<Vec<Value>, AppError> {
    let rows: Vec<KeyRow> = sqlx::query_as(&format!(
        "SELECT {KEY_COLUMNS} FROM api_keys WHERE {INDEX_WHERE} \
         ORDER BY {} OFFSET $6 LIMIT $7",
        q.order
    ))
    .bind(q.uses_default)
    .bind(q.user)
    .bind(q.audit.map(|a| a.creator))
    .bind(q.audit.map(|a| a.from))
    .bind(q.audit.map(|a| a.through))
    .bind(q.offset)
    .bind(q.limit)
    .fetch_all(&mut *conn)
    .await?;
    let default = crate::api_key_ips::DefaultAllowed::load(urls.settings)?;
    let mut keys = Vec::with_capacity(rows.len());
    for k in &rows {
        keys.push(json!({
            "id": k.id,
            "truncated_key": k.truncated_key,
            "scope_mode": scope_mode_name(k.scope_mode),
            "description": k.description,
            "created_at": time(k.created_at),
            "last_used_at": k.last_used_at.map(crate::topic_list::time_json),
            "revoked_at": k.revoked_at.map(crate::topic_list::time_json),
            "expires_at": k.expires_at.map(crate::topic_list::time_json),
            "ip_access": crate::api_key_ips::ip_access(&k.ips(), k.allowed_ips_include_default, &default),
            "user": basic_user(&mut *conn, urls, k.user_id).await?,
            "created_by": basic_user(&mut *conn, urls, k.created_by_id).await?,
        }));
    }
    Ok(keys)
}

fn wants_json(uri: &Uri, headers: &HeaderMap) -> bool {
    crate::routes::wants_json(uri.query(), headers) || uri.path().ends_with(".json")
}

/// Which API keys page.
enum Page {
    Index,
    Settings,
    New,
    Show(i32),
}

/// The API keys pages: the index's keys (its first page, as
/// store.findAll loads them), a key, the scopes for the new key's form,
/// or the user_api settings.
async fn page(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    headers: &HeaderMap,
    uri: &Uri,
    page: Page,
) -> Result<Response, AppError> {
    use crate::admin::api_keys_view::{self as view, Tab};
    let mut conn = state.pool.acquire().await?;
    let shell =
        super::pages::Shell::load(&mut conn, state, guardian, headers, "admin_api_keys").await?;
    let urls = Urls {
        config: &state.config,
        settings: &shell.settings,
    };
    let cx = shell.cx(state);
    let (tab, content) = match page {
        Page::Index => {
            // The route's query params (normalizeApiKeyFilters): an
            // invalid filter lists every key.
            let q = crate::params::parse_query(uri.query().unwrap_or_default());
            let filters = normalized_key_filters(&q).unwrap_or_default();
            let (filters, audit) = match audit_conditions(&filters) {
                Ok(audit) => (filters, audit),
                Err(_) => (Vec::new(), None),
            };
            let user = filter(&filters, "username").map(crate::avatar::normalize_username);
            let query = KeysQuery {
                uses_default: filter(&filters, "uses_default").is_some(),
                user: user.as_deref(),
                audit: audit.as_ref(),
                order: order_clause("created_at", false),
                offset: 0,
                limit: INDEX_LIMIT,
            };
            let keys = keys_doc(&mut conn, &urls, &query).await?;
            (Tab::Index, view::list(&cx, &keys, &filters))
        }
        Page::Show(id) => {
            let Some(k) = find(&mut conn, id).await? else {
                return Ok(crate::routes::topics::not_found_response(state));
            };
            let key = key_json(&mut conn, &urls, &k, None).await?;
            (Tab::Show, view::show(&cx, &key))
        }
        Page::New => {
            let default = crate::api_key_ips::DefaultAllowed::load(&shell.settings)?;
            (
                Tab::New,
                view::new(
                    &cx,
                    &scopes_doc(&shell.settings)?,
                    &default.formatted(),
                    default.invalid,
                ),
            )
        }
        Page::Settings => (
            Tab::Settings,
            super::advanced::area_settings(
                &mut conn,
                state,
                &shell,
                uri,
                json!({ "categories": "user_api" }),
            )
            .await?,
        ),
    };
    let main = format!("{}{}", view::strings(&cx), view::render(&cx, tab, &content));
    let (classes, title, script) = match tab {
        Tab::Index => (
            "admin-api admin-api-keys",
            Some("admin.config.api_keys.title"),
            "admin-api-keys.js",
        ),
        Tab::Show => ("admin-api admin-api-keys", None, "admin-api-keys.js"),
        Tab::New => ("admin-api admin-api-keys new", None, "admin-api-keys.js"),
        Tab::Settings => (
            "admin-api admin-api-keys settings",
            Some("settings"),
            "site-settings.js",
        ),
    };
    let main = crate::admin::view::contents(classes, &main);
    // The key and new routes have no title token: the page is Admin's.
    let title = title
        .map(|k| crate::admin::view::t(&state.i18n, k))
        .unwrap_or_default();
    shell.render(state, uri, &title, main, script, StatusCode::OK)
}

/// ApiKeysNew's scopes: /admin/api/keys/scopes.json's.
fn scopes_doc(settings: &SiteSettings) -> Result<Value, AppError> {
    let mut resources: Vec<&(String, Vec<(String, api_key_scopes::Mapping)>)> =
        api_key_scopes::scope_mappings().iter().collect();
    resources.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Map::new();
    for (resource, actions) in resources {
        if !api_key_scopes::resource_enabled(resource, settings)? {
            continue;
        }
        out.insert(
            resource.clone(),
            Value::Array(
                actions
                    .iter()
                    .map(|(name, m)| {
                        json!({
                            "scope_id": format!("{resource}:{name}"),
                            "key": name,
                            "name": name.replace('_', " "),
                            "params": m.restrictable_parameters(),
                            "urls": m.urls,
                        })
                    })
                    .collect(),
            ),
        );
    }
    Ok(Value::Object(out))
}

/// GET /admin/api/keys/scopes(.json): every resource's scopes, by
/// resource name.
pub async fn scopes(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if let Some(r) = admin_only(&state, &guardian) {
        return Ok(r);
    }
    refuse_html(&uri, &headers)?;
    let mut conn = state.pool.acquire().await?;
    let settings = settings(&state, &mut conn).await?;
    let default = crate::api_key_ips::DefaultAllowed::load(&settings)?;
    Ok(Json(json!({
        "scopes": scopes_doc(&settings)?,
        "default_allowed_ips": default.formatted(),
        "default_allowed_ips_invalid": default.invalid,
    }))
    .into_response())
}

/// GET /admin/api/keys/:id(.json): the key; as a page the key's, or the
/// new key's form and the settings tab, whose paths this matches too.
pub async fn show(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if let Some(r) = admin_only(&state, &guardian) {
        return Ok(r);
    }
    if !wants_json(&uri, &headers) {
        let page_for = match id.as_str() {
            "new" => Page::New,
            "settings" => Page::Settings,
            id => match id.parse::<i32>() {
                Ok(id) => Page::Show(id),
                Err(_) => return Ok(crate::routes::topics::not_found_response(&state)),
            },
        };
        return page(&state, &guardian, &headers, &uri, page_for).await;
    }
    let mut conn = state.pool.acquire().await?;
    let settings = settings(&state, &mut conn).await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let id = i32::try_from(crate::ruby::to_i(strip_json(&id))).unwrap_or(0);
    // ApiKey.find: a missing key is RecordNotFound, which Rails renders
    // as its debug page here.
    let Some(k) = find(&mut conn, id).await? else {
        return Err(Unsupported("showing an API key that does not exist").into());
    };
    Ok(Json(json!({"key": key_json(&mut conn, &urls, &k, None).await?})).into_response())
}

/// What `update_params` permits: the description (`params.permit(key:
/// [:description])[:key]`) and, when the key names them, the allowed IPs.
struct UpdateParams {
    description: Option<String>,
    has_description: bool,
    allowed_ips: Option<Acl>,
}

/// A key's allowlist as assigned: its entries and whether it includes
/// the site default.
#[derive(Clone)]
pub(crate) struct Acl {
    ips: Vec<Cidr>,
    include_default: bool,
}

/// `InvalidAllowedIps`: a 400 with the message.
fn invalid_allowed_ips(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"errors": [message], "error_type": "invalid_parameters"})),
    )
        .into_response()
}

/// `update_params`: Err with the response for a missing key
/// (InvalidParameters) or allowed IPs it refuses.
fn update_params(state: &AppState, p: &Map<String, Value>) -> Result<UpdateParams, Box<Response>> {
    let Some(Value::Object(k)) = p.get("key") else {
        return Err(Box::new(invalid_parameters(state)));
    };
    let allowed_ips = match k.contains_key("allowed_ips") {
        true => Some(
            parse_allowed_ips(state, k.get("allowed_ips"))
                .map_err(|e| Box::new(invalid_allowed_ips(e)))?,
        ),
        false => None,
    };
    Ok(UpdateParams {
        description: k.get("description").and_then(crate::params::scalar),
        has_description: k.contains_key("description"),
        allowed_ips,
    })
}

/// `parse_allowed_ips`: a string split on whitespace, commas and pipes,
/// or a list of strings; `default` (any case) includes the site default.
/// Only an explicit empty list blocks every address.
fn parse_allowed_ips(state: &AppState, raw: Option<&Value>) -> Result<Acl, String> {
    let t = |key: &str| state.i18n.t(key).unwrap_or(key).to_string();
    let entries: Vec<String> = match raw {
        Some(Value::String(s)) => {
            let entries: Vec<String> = s
                .split(|c: char| c.is_whitespace() || c == ',' || c == '|')
                .filter(|e| !e.is_empty())
                .map(str::to_string)
                .collect();
            if entries.is_empty() {
                return Err(t("admin.api.errors.blank_allowed_ip"));
            }
            entries
        }
        Some(Value::Array(a)) if a.iter().all(Value::is_string) => {
            let entries: Vec<String> = a
                .iter()
                .filter_map(Value::as_str)
                .map(|e| crate::ruby::strip(e).to_string())
                .collect();
            if entries.iter().any(String::is_empty) {
                return Err(t("admin.api.errors.blank_allowed_ip"));
            }
            entries
        }
        _ => return Err(t("admin.api.errors.invalid_allowed_ips")),
    };
    let mut include_default = false;
    let mut ips: Vec<Cidr> = Vec::new();
    for entry in &entries {
        if entry.eq_ignore_ascii_case(crate::api_key_ips::DEFAULT_TOKEN) {
            include_default = true;
            continue;
        }
        let Some(ip) = crate::api_key_ips::parse(entry) else {
            return Err(invalid_allowed_ip(state, entry));
        };
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    Ok(Acl {
        ips,
        include_default,
    })
}

/// `raise_invalid_allowed_ip!`: the entry without control or format
/// characters, truncated to MAX_ERROR_ENTRY_LENGTH.
fn invalid_allowed_ip(state: &AppState, entry: &str) -> String {
    static CONTROL: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}]+").unwrap());
    let safe = CONTROL.replace_all(entry, " ");
    let safe = crate::ruby::strip(&safe);
    if safe.is_empty() {
        return state
            .i18n
            .t("admin.api.errors.invalid_allowed_ips")
            .unwrap_or_default()
            .to_string();
    }
    // String#truncate(64): 61 characters and "...".
    let safe = if safe.chars().count() > 64 {
        format!("{}...", safe.chars().take(61).collect::<String>())
    } else {
        safe.to_string()
    };
    state
        .i18n
        .t_with("admin.api.errors.invalid_allowed_ip", &[("entry", &safe)])
        .unwrap_or_default()
}

/// `allowed_ips_are_valid`, as a full message: at most MAX_ALLOWED_IPS.
fn allowed_ips_error(state: &AppState, acl: &Acl) -> Option<String> {
    (acl.ips.len() > crate::api_key_ips::MAX_ENTRIES).then(|| {
        let max = crate::api_key_ips::MAX_ENTRIES.to_string();
        let message = state
            .i18n
            .t_with(
                "activerecord.errors.models.api_key.attributes.allowed_ips.too_many",
                &[("count", &max)],
            )
            .unwrap_or_default();
        let name = state
            .i18n
            .t("activerecord.attributes.api_key.allowed_ips")
            .unwrap_or("Allowed IPs");
        format!("{name} {message}")
    })
}

/// `expires_in_future`, as a full message.
fn expiry_error(
    state: &AppState,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<String> {
    expires_at.filter(|t| *t <= crate::clock::now()).map(|_| {
        let message = state
            .i18n
            .t("activerecord.errors.models.api_key.attributes.expires_at.in_the_past")
            .unwrap_or("must be in the future.");
        format!("Expires at {message}")
    })
}

/// `requested_expiry`: blank for none; else an ISO 8601 time with a zone
/// (Err: InvalidParameters(:expires_at)).
fn requested_expiry(key: &Map<String, Value>) -> Result<Option<chrono::DateTime<chrono::Utc>>, ()> {
    match key.get("expires_at") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => {
            static ZONE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"(?:Z|[+-][0-9]{2}:[0-9]{2})$").unwrap()
            });
            if !ZONE.is_match(s) {
                return Err(());
            }
            crate::ruby::time_iso8601(s).map(Some).ok_or(())
        }
        Some(_) => Err(()),
    }
}

/// `ApiKey.format_acl` of the key as saved, `invalid` never arising from
/// the inet column.
fn acl_text(ips: &[Cidr], include_default: bool) -> String {
    crate::api_key_ips::format_acl(ips, include_default).join(", ")
}

/// `validates :description, length: { maximum: 255 }`
fn description_error(state: &AppState, description: Option<&str>) -> Option<String> {
    let d = description?;
    (d.chars().count() > 255).then(|| {
        let message = state
            .i18n
            .t_count("errors.messages.too_long", 255, &[("count", "255")])
            .unwrap_or_else(|| "is too long (maximum is 255 characters)".to_string());
        format!("Description {message}")
    })
}

fn invalid_parameters(state: &AppState) -> Response {
    crate::routes::search::invalid_parameters(state, "Discourse::InvalidParameters")
}

/// StaffActionLogger#log_api_key and friends: subject the truncated key.
#[allow(clippy::too_many_arguments)]
async fn log(
    conn: &mut PgConnection,
    acting: i32,
    action: i32,
    truncated: &str,
    details: Option<&str>,
    previous_value: Option<&str>,
    new_value: Option<&str>,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO user_histories (action, acting_user_id, subject, details, previous_value, \
                                     new_value, admin_only, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, TRUE, clock_timestamp(), clock_timestamp())",
    )
    .bind(action)
    .bind(acting)
    .bind(truncated)
    .bind(details)
    .bind(previous_value)
    .bind(new_value)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `TimeWithZone#to_s`
fn ruby_time(t: chrono::NaiveDateTime) -> String {
    t.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// SecondFactor::Actions::CreateApiKey and RestoreApiKey (157bde306cf).
pub(crate) const CREATE_ACTION: &str = "SecondFactor::Actions::CreateApiKey";
const RESTORE_ACTION: &str = "SecondFactor::Actions::RestoreApiKey";

/// `ApiKeyChange#ensure_browser_session!`: signed in by the auth cookie,
/// not an API key, a user API key, a shared session or an impersonation.
fn browser_session(headers: &HeaderMap, guardian: &crate::guardian::Guardian) -> bool {
    let has = |name: &str| headers.contains_key(name);
    !has(crate::session::api_key::HEADER_API_KEY)
        && !has(crate::session::user_api_key::HEADER_USER_API_KEY)
        && !has("x-shared-session-key")
        && guardian.user().is_some_and(|u| !u.is_impersonating())
}

fn xhr(headers: &HeaderMap) -> bool {
    headers
        .get("x-requested-with")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("XMLHttpRequest"))
}

/// `CreateApiKey.privileged_target?`: a key for all users or an admin.
pub(crate) async fn privileged_target(
    conn: &mut PgConnection,
    user_id: Option<i32>,
) -> Result<bool, AppError> {
    let Some(id) = user_id else {
        return Ok(true);
    };
    let admin: Option<bool> = sqlx::query_scalar("SELECT admin FROM users WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(admin == Some(true))
}

/// `ApiKey.with_authorized_target!`'s locks: the actor and the key's user
/// by id; false when the user is gone (Discourse::NotFound).
pub(crate) async fn lock_users(
    conn: &mut PgConnection,
    actor: i32,
    target: Option<i32>,
) -> Result<bool, AppError> {
    let ids: Vec<i32> = [Some(actor), target].into_iter().flatten().collect();
    let found: Vec<i32> =
        sqlx::query_scalar("SELECT id FROM users WHERE id = ANY($1) ORDER BY id FOR UPDATE")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?;
    Ok(target.is_none_or(|t| found.contains(&t)))
}

/// A key to create: proposed by the request, or the intent a second
/// factor confirmed.
pub(crate) struct NewKey {
    pub user_id: Option<i32>,
    pub description: Option<String>,
    pub mode: Option<i32>,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// None: the column's defaults (no entries, the site default).
    pub acl: Option<Acl>,
    pub scopes: Vec<Scope>,
}

impl NewKey {
    /// `confirm_key_creation!`'s intent.
    fn intent(&self) -> Value {
        let acl = self.acl.clone().unwrap_or(Acl {
            ips: Vec::new(),
            include_default: true,
        });
        json!({
            "user_id": self.user_id,
            "description": self.description,
            "scope_mode": scope_mode_name(self.mode),
            "expires_at": self.expires_at.map(|t| t.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()),
            "allowed_ips": acl.ips.iter().map(crate::api_key_ips::format_ip).collect::<Vec<_>>(),
            "allowed_ips_include_default": acl.include_default,
            "scopes": self.scopes.iter().map(|(resource, action, allowed)| json!({
                "resource": resource,
                "action": action,
                "allowed_parameters": allowed,
            })).collect::<Vec<_>>(),
        })
    }

    /// `confirmed_key(intent)`: the values confirmed, not any the
    /// completing request sends.
    fn from_intent(intent: &Map<String, Value>) -> Result<NewKey, AppError> {
        let bad = || Unsupported("an unreadable API key confirmation");
        let ips = intent
            .get("allowed_ips")
            .and_then(Value::as_array)
            .ok_or_else(bad)?
            .iter()
            .map(|ip| {
                ip.as_str()
                    .and_then(crate::api_key_ips::parse)
                    .ok_or_else(bad)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mode = match intent.get("scope_mode").and_then(Value::as_str) {
            Some("global") => Some(0),
            Some("read_only") => Some(1),
            Some("granular") => Some(2),
            _ => None,
        };
        let scopes = intent
            .get("scopes")
            .and_then(Value::as_array)
            .ok_or_else(bad)?
            .iter()
            .map(|s| {
                let text = |k: &str| s.get(k).and_then(Value::as_str).map(str::to_string);
                Ok((
                    text("resource").ok_or_else(bad)?,
                    text("action").ok_or_else(bad)?,
                    s.get("allowed_parameters")
                        .filter(|v| !v.is_null())
                        .cloned(),
                ))
            })
            .collect::<Result<Vec<Scope>, Unsupported>>()?;
        Ok(NewKey {
            user_id: intent
                .get("user_id")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok()),
            description: intent
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string),
            mode,
            expires_at: intent
                .get("expires_at")
                .and_then(Value::as_str)
                .and_then(crate::ruby::time_iso8601),
            acl: Some(Acl {
                ips,
                include_default: intent
                    .get("allowed_ips_include_default")
                    .and_then(Value::as_bool)
                    .ok_or_else(bad)?,
            }),
            scopes,
        })
    }

    /// `key.valid?`'s full messages.
    pub(crate) fn errors(&self, state: &AppState) -> Vec<String> {
        let mut errors =
            validation_errors(state, self.description.as_deref(), self.mode, &self.scopes);
        if self.user_id.is_none() {
            errors.extend(all_users_scope_errors(state, &self.scopes));
        }
        errors.extend(expiry_error(state, self.expires_at));
        if let Some(acl) = &self.acl {
            errors.extend(allowed_ips_error(state, acl));
        }
        errors
    }
}

/// `proposed_key`: the request's key, or the response refusing it.
async fn proposed_key(
    state: &AppState,
    conn: &mut PgConnection,
    settings: &SiteSettings,
    p: &Map<String, Value>,
) -> Result<Result<NewKey, Response>, AppError> {
    let attrs = match update_params(state, p) {
        Ok(a) => a,
        Err(r) => return Ok(Err(*r)),
    };
    let key_params = p
        .get("key")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let scope_mode = key_params.get("scope_mode").and_then(crate::params::scalar);
    let scope_list: Vec<Value> = match key_params.get("scopes") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(Value::Object(o)) => o.values().cloned().collect(),
        Some(_) => return Err(Unsupported("API key scopes not given as a list").into()),
    };
    // validate_read_only_scopes!
    if scope_mode.as_deref() == Some("read_only") && scope_list.is_empty() {
        return Ok(Err(invalid_parameters(state)));
    }
    let mode = match scope_mode.as_deref() {
        None | Some("") => None,
        Some("global") => Some(0),
        Some("read_only") => Some(1),
        Some("granular") => Some(2),
        // ArgumentError on the enum: a 500 in Rails.
        Some(_) => return Err(Unsupported("an unknown API key scope_mode").into()),
    };
    let Ok(expires_at) = requested_expiry(&key_params) else {
        return Ok(Err(crate::routes::search::invalid_parameters(
            state,
            "expires_at",
        )));
    };
    let scopes = match build_scopes(settings, &scope_list)? {
        Ok(scopes) => scopes,
        Err(()) => {
            return Ok(Err(crate::routes::search::invalid_parameters(
                state, "scopes",
            )));
        }
    };
    let user_id = match key_params
        .get("username")
        .and_then(crate::params::scalar)
        .filter(|u| !u.trim().is_empty())
    {
        Some(username) => {
            let id: Option<i32> =
                sqlx::query_scalar("SELECT id FROM users WHERE username_lower = $1")
                    .bind(crate::avatar::normalize_username(&username))
                    .fetch_optional(&mut *conn)
                    .await?;
            match id {
                Some(id) => Some(id),
                None => return Ok(Err(crate::routes::topics::not_found_response(state))),
            }
        }
        None => None,
    };
    Ok(Ok(NewKey {
        user_id,
        description: attrs.description,
        mode,
        expires_at,
        acl: attrs.allowed_ips,
        scopes,
    }))
}

/// `run_second_factor!` without a nonce, for a change that needs the
/// acting admin's second factor: None when they have none (go ahead),
/// else the challenge staged and the response asking for it, or the
/// refusal of a request that is not a browser session's.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn second_factor_required(
    state: &AppState,
    conn: &mut PgConnection,
    settings: &SiteSettings,
    headers: &HeaderMap,
    guardian: &crate::guardian::Guardian,
    session_id: &str,
    initiator: Initiator,
    required: crate::second_factor_auth::Required<'_>,
    action: (&str, &str),
    browser_required: &str,
) -> Result<Option<Response>, AppError> {
    let actor = required.target_user_id;
    if !crate::second_factor_auth::any_method(&mut *conn, settings, actor).await? {
        return Ok(None);
    }
    if !browser_session(headers, guardian) {
        return Ok(Some(crate::routes::search::invalid_access_with(
            state,
            browser_required,
        )));
    }
    let action = Action {
        name: action.0,
        scope: json!(action.1),
    };
    let nonce =
        crate::second_factor_auth::start(&mut *conn, session_id, initiator, action, required)
            .await?;
    let base_url = Urls {
        config: &state.config,
        settings,
    }
    .base_url()?;
    Ok(Some(crate::second_factor_auth::required_response(
        xhr(headers),
        &base_url,
        &nonce,
    )))
}

/// `second_factor_auth_completed!`: the challenge's callback params, or
/// the response refusing the nonce or a request that is not a browser
/// session's.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn second_factor_completed(
    state: &AppState,
    conn: &mut PgConnection,
    headers: &HeaderMap,
    guardian: &crate::guardian::Guardian,
    session_id: &str,
    nonce: &str,
    initiator: Initiator,
    actor: i32,
    action: (&str, &str),
    browser_required: &str,
) -> Result<Result<Map<String, Value>, Response>, AppError> {
    let action = Action {
        name: action.0,
        scope: json!(action.1),
    };
    match crate::second_factor_auth::complete(
        &mut *conn, session_id, nonce, initiator, action, actor,
    )
    .await?
    {
        Err(bad) => Ok(Err(bad.response(&state.i18n))),
        Ok(_) if !browser_session(headers, guardian) => Ok(Err(
            crate::routes::search::invalid_access_with(state, browser_required),
        )),
        Ok(params) => Ok(Ok(params)),
    }
}

/// `I18n.l(time.utc, format: :utc_deadline)`
fn utc_deadline(t: chrono::DateTime<chrono::Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// POST /admin/api/keys(.json): a key for all users or for an admin
/// needs the acting admin's second factor when they have one; the
/// request is then replayed with the challenge's nonce and the key the
/// challenge confirmed is created.
pub async fn create(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    initiator: Initiator,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = crate::params::parse(uri.query(), &headers, &body);
    // AdminConstraint routes before the controller checks the token.
    if let Some(r) = admin_only(&state, &guardian) {
        return Ok(r);
    }
    if !crate::routes::session::csrf_ok(&state, &headers, &pairs(&p), uri.path(), "POST") {
        return Ok(crate::routes::session::bad_csrf());
    }
    let acting = guardian.user_id().unwrap_or_default();
    let mut conn = state.pool.acquire().await?;
    let settings = settings(&state, &mut conn).await?;
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let browser_required = "second_factor_auth.actions.create_api_key.browser_required";
    let nonce = p
        .get("second_factor_nonce")
        .and_then(crate::params::scalar)
        .filter(|n| !crate::ruby::is_blank(n));
    let confirmed = nonce.is_some();
    let new_key = match &nonce {
        Some(nonce) => {
            match second_factor_completed(
                &state,
                &mut conn,
                &headers,
                &guardian,
                &session_id,
                nonce,
                initiator,
                acting,
                (CREATE_ACTION, uri.path()),
                browser_required,
            )
            .await?
            {
                Ok(intent) => NewKey::from_intent(&intent)?,
                Err(r) => return finish(&state, &settings, &session, r),
            }
        }
        None => match proposed_key(&state, &mut conn, &settings, &p).await? {
            Ok(k) => k,
            Err(r) => return Ok(r),
        },
    };
    let mut tx = state.pool.begin().await?;
    if !lock_users(&mut tx, acting, new_key.user_id).await? {
        return Ok(crate::routes::topics::not_found_response(&state));
    }
    // render_json_error(api_key) before saving (0bfa69a8092): the errors
    // without save!'s error_type.
    let errors = new_key.errors(&state);
    if !errors.is_empty() {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "errors": errors })),
        )
            .into_response());
    }
    if !confirmed && privileged_target(&mut tx, new_key.user_id).await? {
        let username: Option<String> = match new_key.user_id {
            Some(id) => {
                sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?
            }
            None => None,
        };
        let i18n = &state.i18n;
        let target = match &username {
            Some(u) => i18n.t_with(
                "second_factor_auth.actions.create_api_key.single_user",
                &[("username", u)],
            ),
            None => i18n
                .t("second_factor_auth.actions.create_api_key.all_users")
                .map(str::to_string),
        }
        .unwrap_or_default();
        let expiry = match new_key.expires_at {
            Some(t) => i18n.t_with(
                "second_factor_auth.actions.create_api_key.expires",
                &[("date", &utc_deadline(t))],
            ),
            None => i18n
                .t("second_factor_auth.actions.create_api_key.never_expires")
                .map(str::to_string),
        }
        .unwrap_or_default();
        let base = state.config.globals.relative_url_root();
        let required = crate::second_factor_auth::Required {
            callback_method: "POST",
            callback_path: uri.path(),
            callback_params: new_key.intent(),
            target_user_id: acting,
            description: Some(format!("{target} {expiry}")),
            redirect_url: Some(format!("{base}/admin/api/keys/new")),
        };
        if let Some(r) = second_factor_required(
            &state,
            &mut tx,
            &settings,
            &headers,
            &guardian,
            &session_id,
            initiator,
            required,
            (CREATE_ACTION, uri.path()),
            browser_required,
        )
        .await?
        {
            tx.commit().await?;
            return finish(&state, &settings, &session, r);
        }
    }
    let (k, key) = insert(&mut tx, acting, &new_key).await?;
    tx.commit().await?;
    after_acl_change(&state, true).await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let serialized = key_json(&mut conn, &urls, &k, Some(&key)).await?;
    let body = if confirmed {
        json!({"generated_api_key": key, "key": serialized})
    } else {
        json!({ "key": serialized })
    };
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    finish(&state, &settings, &session, response)
}

/// The response with the session cookie, when the challenge changed it.
pub(crate) fn finish(
    state: &AppState,
    settings: &SiteSettings,
    session: &crate::session::forum::ForumSession,
    response: Response,
) -> Result<Response, AppError> {
    let cookie = session.set_cookie(state, settings)?;
    crate::routes::accounts::with_session_cookie(response, cookie)
}

/// `refresh_empty_default_problem_check` (an after_commit): with an
/// empty site default, a key that includes it changing reruns the check.
pub(crate) async fn after_acl_change(state: &AppState, relevant: bool) -> Result<(), AppError> {
    if !relevant {
        return Ok(());
    }
    let mut conn = state.pool.acquire().await?;
    let settings = settings(state, &mut conn).await?;
    if !crate::api_key_ips::DefaultAllowed::load(&settings)?
        .ips
        .is_empty()
    {
        return Ok(());
    }
    crate::problem_checks::run_now(&mut conn, state, "api_key_default_allowed_ips_empty").await
}

/// An ApiKeyScope to save: resource, action and allowed parameters.
pub(crate) type Scope = (String, String, Option<Value>);

/// `ApiKeyScope.build_from_params`: Err where a scope is not a hash, or
/// names no mapping (InvalidParameters.new(:scopes), 612ca6d1d7e).
pub(crate) fn build_scopes(
    settings: &SiteSettings,
    scope_list: &[Value],
) -> Result<Result<Vec<Scope>, ()>, AppError> {
    let mut scopes: Vec<Scope> = Vec::new();
    for s in scope_list {
        if !s.is_object() {
            return Ok(Err(()));
        }
        let scope_id = s
            .get("scope_id")
            .and_then(crate::params::scalar)
            .unwrap_or_default();
        let mut parts = scope_id.split(':');
        let (Some(resource), Some(action)) = (parts.next(), parts.next()) else {
            return Ok(Err(()));
        };
        let Some(mapping) = api_key_scopes::enabled_mapping(resource, action, settings)? else {
            return Ok(Err(()));
        };
        let allowed = mapping.restrictable_parameters().map(|names| {
            let mut out = Map::new();
            for name in names {
                // Blank values dropped; Ruby's split(",") drops trailing
                // empty pieces.
                if let Some(v) = s.get(&name).and_then(crate::params::scalar)
                    && !v.trim().is_empty()
                {
                    let mut pieces: Vec<&str> = v.split(',').collect();
                    while pieces.last().is_some_and(|x| x.is_empty()) {
                        pieces.pop();
                    }
                    out.insert(
                        name,
                        Value::Array(pieces.into_iter().map(|x| json!(x)).collect()),
                    );
                }
            }
            Value::Object(out)
        });
        scopes.push((resource.to_string(), action.to_string(), allowed));
    }
    Ok(Ok(scopes))
}

/// `all_users_scopes_restricted`: a key for all users must restrict the
/// parameters its scopes say it must.
fn all_users_scope_errors(state: &AppState, scopes: &[Scope]) -> Vec<String> {
    let mut errors = Vec::new();
    for (resource, action, allowed) in scopes {
        let required = api_key_scopes::mapping(resource, action)
            .and_then(|m| m.required_params_for_all_users.as_ref());
        let missing: Vec<&str> = required
            .into_iter()
            .flatten()
            .filter(|param| {
                let values = allowed.as_ref().and_then(|a| a.get(param.as_str()));
                !values.and_then(Value::as_array).is_some_and(|v| {
                    v.iter()
                        .any(|v| v.as_str().is_some_and(|s| !crate::ruby::is_blank(s)))
                })
            })
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            errors.push(
                state
                    .i18n
                    .t_with(
                        "activerecord.errors.models.api_key.base.all_users_scope_requires_parameters",
                        &[
                            ("scope_name", &format!("{resource}:{action}")),
                            ("parameters", &missing.join(", ")),
                        ],
                    )
                    .unwrap_or_default(),
            );
        }
    }
    errors
}

/// `ApiKey#valid?`: the description's length, then the scope mode's
/// scopes, as full messages.
pub(crate) fn validation_errors(
    state: &AppState,
    description: Option<&str>,
    mode: Option<i32>,
    scopes: &[Scope],
) -> Vec<String> {
    // save!'s validations: the description, then the scope mode's scopes.
    let mut errors = Vec::new();
    if let Some(e) = description_error(state, description) {
        errors.push(e);
    }
    match mode {
        Some(2) if scopes.is_empty() => errors.push(format!(
            "Api key scopes {}",
            state
                .i18n
                .t("activerecord.errors.models.api_key.base.at_least_one_granular_scope")
                .unwrap_or("at least one must be selected")
        )),
        Some(1) if !(scopes.len() == 1 && scopes[0].0 == "global" && scopes[0].1 == "read") => {
            errors.push(format!(
                "Api key scopes {}",
                state
                    .i18n
                    .t("activerecord.errors.models.api_key.base.read_only_scope")
                    .unwrap_or("must be the global read scope")
            ))
        }
        _ => {}
    }
    errors
}

/// `ApiKey#save` (a new key, its scopes) and StaffActionLogger#log_api_key
/// with its loggable changes. The record and its plain key.
pub(crate) async fn insert(
    tx: &mut PgConnection,
    acting: i32,
    new_key: &NewKey,
) -> Result<(KeyRow, String), AppError> {
    let key = format!(
        "{}{}",
        crate::accounts::random_hex(),
        crate::accounts::random_hex()
    );
    let truncated = key[..4].to_string();
    let hash = crate::session::user_api_key::hash_key(&key);
    let inets: Option<Vec<String>> = new_key
        .acl
        .as_ref()
        .map(|a| a.ips.iter().map(crate::api_key_ips::to_inet).collect());
    let include_default = new_key.acl.as_ref().is_none_or(|a| a.include_default);
    let k: KeyRow = sqlx::query_as(&format!(
        "INSERT INTO api_keys (user_id, created_by_id, created_at, updated_at, description, key_hash, \
                               truncated_key, scope_mode, expires_at, allowed_ips, \
                               allowed_ips_include_default) \
         VALUES ($1, $2, now(), now(), $3, $4, $5, $6, $7, $8::inet[], $9) RETURNING {KEY_COLUMNS}"
    ))
    .bind(new_key.user_id)
    .bind(acting)
    .bind(&new_key.description)
    .bind(&hash)
    .bind(&truncated)
    .bind(new_key.mode)
    .bind(new_key.expires_at.map(|t| t.naive_utc()))
    .bind(&inets)
    .bind(include_default)
    .fetch_one(&mut *tx)
    .await?;
    for (resource, action, allowed) in &new_key.scopes {
        sqlx::query(
            "INSERT INTO api_key_scopes (api_key_id, resource, action, allowed_parameters, created_at, updated_at) \
             VALUES ($1, $2, $3, $4::json, now(), now())",
        )
        .bind(k.id)
        .bind(resource)
        .bind(action)
        .bind(allowed.as_ref().map(Value::to_string))
        .execute(&mut *tx)
        .await?;
    }
    // saved_changes, sorted, without updated_at; the allowlist as admins
    // write it (loggable_changes).
    let mut changes: Vec<(String, String)> = vec![
        ("created_at".into(), ruby_time(k.created_at)),
        ("created_by_id".into(), acting.to_string()),
        ("id".into(), k.id.to_string()),
        ("key_hash".into(), hash.clone()),
        ("truncated_key".into(), truncated.clone()),
    ];
    if let Some(d) = &new_key.description {
        changes.push(("description".into(), d.to_string()));
    }
    if let Value::String(m) = scope_mode_name(new_key.mode) {
        changes.push(("scope_mode".into(), m));
    }
    if let Some(u) = new_key.user_id {
        changes.push(("user_id".into(), u.to_string()));
    }
    if let Some(t) = k.expires_at {
        changes.push(("expires_at".into(), ruby_time(t)));
    }
    if let Some(acl) = &new_key.acl {
        changes.push((
            "allowed_ips".into(),
            acl_text(&acl.ips, acl.include_default),
        ));
    }
    changes.sort();
    let new_value = changes
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join(", ");
    log(
        &mut *tx,
        acting,
        API_KEY_CREATE,
        &truncated,
        None,
        None,
        Some(&new_value),
    )
    .await?;
    Ok((k, key))
}

/// PUT /admin/api/keys/:id(.json): the description and the allowed IPs,
/// logged (even when unchanged).
pub async fn update(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = crate::params::parse(uri.query(), &headers, &body);
    if let Some(r) = admin_only(&state, &guardian) {
        return Ok(r);
    }
    if !crate::routes::session::csrf_ok(&state, &headers, &pairs(&p), uri.path(), "PUT") {
        return Ok(crate::routes::session::bad_csrf());
    }
    let acting = guardian.user_id().unwrap_or_default();
    let attrs = match update_params(&state, &p) {
        Ok(a) => a,
        Err(r) => return Ok(*r),
    };
    let id = i32::try_from(crate::ruby::to_i(strip_json(&id))).unwrap_or(0);
    let mut tx = state.pool.begin().await?;
    let Some(k): Option<KeyRow> = sqlx::query_as(&format!(
        "SELECT {KEY_COLUMNS} FROM api_keys WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(Unsupported("updating an API key that does not exist").into());
    };
    // Only a description the request names is assigned.
    let mut errors = Vec::new();
    if attrs.has_description {
        errors.extend(description_error(&state, attrs.description.as_deref()));
    }
    if let Some(acl) = &attrs.allowed_ips {
        errors.extend(allowed_ips_error(&state, acl));
    }
    if !errors.is_empty() {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "errors": errors })),
        )
            .into_response());
    }
    let description_changed = attrs.has_description && attrs.description != k.description;
    let old_ips = k.ips();
    // `allowed_ips=`: a list differing by entry or prefix, or replacing a
    // NULL column, is a change.
    let acl_changed = attrs.allowed_ips.as_ref().is_some_and(|acl| {
        k.allowed_ips.is_none()
            || acl.ips != old_ips
            || acl.include_default != k.allowed_ips_include_default
    });
    let mut previous: Vec<(String, String)> = Vec::new();
    let mut new: Vec<(String, String)> = Vec::new();
    if acl_changed && let Some(acl) = &attrs.allowed_ips {
        let inets: Vec<String> = acl.ips.iter().map(crate::api_key_ips::to_inet).collect();
        sqlx::query(
            "UPDATE api_keys SET allowed_ips = $2::inet[], allowed_ips_include_default = $3, \
                    updated_at = now() WHERE id = $1",
        )
        .bind(k.id)
        .bind(&inets)
        .bind(acl.include_default)
        .execute(&mut *tx)
        .await?;
        previous.push((
            "allowed_ips".into(),
            acl_text(&old_ips, k.allowed_ips_include_default),
        ));
        new.push((
            "allowed_ips".into(),
            acl_text(&acl.ips, acl.include_default),
        ));
    }
    if description_changed {
        sqlx::query("UPDATE api_keys SET description = $2, updated_at = now() WHERE id = $1")
            .bind(k.id)
            .bind(&attrs.description)
            .execute(&mut *tx)
            .await?;
        previous.push((
            "description".into(),
            k.description.clone().unwrap_or_default(),
        ));
        new.push((
            "description".into(),
            attrs.description.clone().unwrap_or_default(),
        ));
    }
    let join = |pairs: &[(String, String)]| {
        pairs
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    log(
        &mut tx,
        acting,
        API_KEY_UPDATE,
        &k.truncated_key,
        None,
        Some(&join(&previous)),
        Some(&join(&new)),
    )
    .await?;
    tx.commit().await?;
    let include_default_changed = attrs
        .allowed_ips
        .as_ref()
        .is_some_and(|a| a.include_default != k.allowed_ips_include_default);
    after_acl_change(&state, include_default_changed).await?;
    let mut conn = state.pool.acquire().await?;
    let settings = settings(&state, &mut conn).await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let k = find(&mut conn, id)
        .await?
        .ok_or(Unsupported("an API key that vanished"))?;
    Ok(Json(json!({"key": key_json(&mut conn, &urls, &k, None).await?})).into_response())
}

/// DELETE /admin/api/keys/:id(.json): the key (its scopes stay, as
/// `has_many :api_key_scopes` has no `dependent:`), logged.
pub async fn destroy(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = crate::params::parse(uri.query(), &headers, &body);
    if let Some(r) = admin_only(&state, &guardian) {
        return Ok(r);
    }
    if !crate::routes::session::csrf_ok(&state, &headers, &pairs(&p), uri.path(), "DELETE") {
        return Ok(crate::routes::session::bad_csrf());
    }
    let acting = guardian.user_id().unwrap_or_default();
    let mut conn = state.pool.acquire().await?;
    let id = i32::try_from(crate::ruby::to_i(strip_json(&id))).unwrap_or(0);
    let Some(k) = find(&mut conn, id).await? else {
        return Err(Unsupported("destroying an API key that does not exist").into());
    };
    let mut tx = state.pool.begin().await?;
    sqlx::query("DELETE FROM api_keys WHERE id = $1")
        .bind(k.id)
        .execute(&mut *tx)
        .await?;
    log(
        &mut tx,
        acting,
        API_KEY_DESTROY,
        &k.truncated_key,
        None,
        None,
        None,
    )
    .await?;
    tx.commit().await?;
    after_acl_change(&state, k.allowed_ips_include_default).await?;
    Ok(Json(json!({"success": "OK"})).into_response())
}

/// The log of a revoke or restore (log_api_key_revoke, _restore).
pub(crate) async fn log_revoked(
    state: &AppState,
    conn: &mut PgConnection,
    acting: i32,
    truncated: &str,
    revoke: bool,
) -> Result<(), AppError> {
    let details = state
        .i18n
        .t(if revoke {
            "staff_action_logs.api_key.revoked"
        } else {
            "staff_action_logs.api_key.restored"
        })
        .unwrap_or_default()
        .to_string();
    log(
        conn,
        acting,
        API_KEY_UPDATE,
        truncated,
        Some(&details),
        None,
        None,
    )
    .await
}

/// The key as the revoke and restore actions render it.
async fn revoked_response(state: &AppState, id: i32) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings = settings(state, &mut conn).await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let k = find(&mut conn, id)
        .await?
        .ok_or(Unsupported("an API key that vanished"))?;
    Ok(Json(json!({"api_key": key_json(&mut conn, &urls, &k, None).await?})).into_response())
}

/// POST /admin/api/keys/:id/revoke(.json): revoked_at set, logged.
pub async fn revoke(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = crate::params::parse(uri.query(), &headers, &body);
    // AdminConstraint routes before the controller checks the token.
    if let Some(r) = admin_only(&state, &guardian) {
        return Ok(r);
    }
    if !crate::routes::session::csrf_ok(&state, &headers, &pairs(&p), uri.path(), "POST") {
        return Ok(crate::routes::session::bad_csrf());
    }
    let acting = guardian.user_id().unwrap_or_default();
    let mut conn = state.pool.acquire().await?;
    let id = i32::try_from(crate::ruby::to_i(&id)).unwrap_or(0);
    let Some(k) = find(&mut conn, id).await? else {
        return Ok(crate::routes::topics::not_found_response(&state));
    };
    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "UPDATE api_keys SET revoked_at = now, updated_at = now FROM clock_timestamp() AS now WHERE id = $1",
    )
    .bind(k.id)
    .execute(&mut *tx)
    .await?;
    log_revoked(&state, &mut tx, acting, &k.truncated_key, true).await?;
    tx.commit().await?;
    after_acl_change(&state, k.allowed_ips_include_default).await?;
    revoked_response(&state, id).await
}

/// `Time#utc.iso8601(6)`
fn iso8601_6(t: chrono::NaiveDateTime) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// POST /admin/api/keys/:id/undo-revoke(.json): revoked_at cleared,
/// logged. Restoring a key for all users or for an admin needs the
/// acting admin's second factor when they have one; the challenge
/// confirms the key as it was (its user and revoke time), and the
/// replayed request answers with where to go next.
pub async fn undo_revoke(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    initiator: Initiator,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = crate::params::parse(uri.query(), &headers, &body);
    // AdminConstraint routes before the controller checks the token.
    if let Some(r) = admin_only(&state, &guardian) {
        return Ok(r);
    }
    if !crate::routes::session::csrf_ok(&state, &headers, &pairs(&p), uri.path(), "POST") {
        return Ok(crate::routes::session::bad_csrf());
    }
    let acting = guardian.user_id().unwrap_or_default();
    let mut conn = state.pool.acquire().await?;
    let settings = settings(&state, &mut conn).await?;
    let id = i32::try_from(crate::ruby::to_i(&id)).unwrap_or(0);
    // ApiKey.find: RecordNotFound is a 404.
    let Some(original) = find(&mut conn, id).await? else {
        return Ok(crate::routes::topics::not_found_response(&state));
    };
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let browser_required = "second_factor_auth.actions.restore_api_key.browser_required";
    let scope = format!("api-key:{}", original.id);
    let nonce = p
        .get("second_factor_nonce")
        .and_then(crate::params::scalar)
        .filter(|n| !crate::ruby::is_blank(n));
    let intent = match &nonce {
        Some(nonce) => match second_factor_completed(
            &state,
            &mut conn,
            &headers,
            &guardian,
            &session_id,
            nonce,
            initiator,
            acting,
            (RESTORE_ACTION, scope.as_str()),
            browser_required,
        )
        .await?
        {
            Ok(intent) => Some(intent),
            Err(r) => return finish(&state, &settings, &session, r),
        },
        None => None,
    };
    let target_id = match &intent {
        Some(i) => i
            .get("user_id")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok()),
        None => original.user_id,
    };
    let mut tx = state.pool.begin().await?;
    if !lock_users(&mut tx, acting, target_id).await? {
        return Ok(crate::routes::topics::not_found_response(&state));
    }
    let k: KeyRow = sqlx::query_as(&format!(
        "SELECT {KEY_COLUMNS} FROM api_keys WHERE id = $1 FOR UPDATE"
    ))
    .bind(original.id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Unsupported("an API key that vanished"))?;
    if k.user_id != target_id {
        return Ok(crate::routes::search::invalid_access(&state));
    }
    if let Some(intent) = &intent {
        let same_key = intent.get("key_id").and_then(Value::as_i64) == Some(i64::from(k.id));
        let same_revoke = intent.get("revoked_at").and_then(Value::as_str)
            == k.revoked_at.map(iso8601_6).as_deref();
        if !same_key || !same_revoke {
            return Ok(crate::routes::search::invalid_access(&state));
        }
    } else if let Some(revoked_at) = k.revoked_at
        && privileged_target(&mut tx, target_id).await?
    {
        // confirm_key_restore!: back to the key, or to the list (with its
        // filters) it was restored from.
        let base = state.config.globals.relative_url_root();
        let mut redirect_url = format!("{base}/admin/api/keys/{}", k.id);
        if p.get("return_to")
            .and_then(crate::params::scalar)
            .as_deref()
            == Some("list")
        {
            redirect_url = format!("{base}/admin/api/keys");
            if let Some(Value::Object(f)) = p.get("filters") {
                let filters = match normalized_key_filters(f) {
                    Ok(filters) => filters,
                    Err(name) => {
                        return Ok(crate::routes::search::invalid_parameters(&state, name));
                    }
                };
                if let Err(name) = audit_conditions(&filters) {
                    return Ok(crate::routes::search::invalid_parameters(&state, name));
                }
                if !filters.is_empty() {
                    let mut pairs: Vec<(&str, &str)> =
                        filters.iter().map(|(k, v)| (*k, v.as_str())).collect();
                    pairs.sort();
                    let enc =
                        |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
                    let query = pairs
                        .iter()
                        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
                        .collect::<Vec<_>>()
                        .join("&");
                    redirect_url = format!("{redirect_url}?{query}");
                }
            }
        }
        let required = crate::second_factor_auth::Required {
            callback_method: "POST",
            callback_path: uri.path(),
            callback_params: json!({
                "key_id": k.id,
                "user_id": k.user_id,
                "revoked_at": iso8601_6(revoked_at),
                "redirect_url": redirect_url,
            }),
            target_user_id: acting,
            description: state.i18n.t_with(
                "second_factor_auth.actions.restore_api_key.description",
                &[("key", &k.truncated_key)],
            ),
            redirect_url: Some(redirect_url.clone()),
        };
        if let Some(r) = second_factor_required(
            &state,
            &mut tx,
            &settings,
            &headers,
            &guardian,
            &session_id,
            initiator,
            required,
            (RESTORE_ACTION, scope.as_str()),
            browser_required,
        )
        .await?
        {
            tx.commit().await?;
            return finish(&state, &settings, &session, r);
        }
    }
    let restored = k.revoked_at.is_some();
    if restored {
        sqlx::query("UPDATE api_keys SET revoked_at = NULL, updated_at = now() WHERE id = $1")
            .bind(k.id)
            .execute(&mut *tx)
            .await?;
        log_revoked(&state, &mut tx, acting, &k.truncated_key, false).await?;
    }
    tx.commit().await?;
    after_acl_change(&state, restored && k.allowed_ips_include_default).await?;
    let response = match &intent {
        Some(i) => Json(json!({
            "success": "OK",
            "redirect_url": i.get("redirect_url").cloned().unwrap_or(Value::Null),
        }))
        .into_response(),
        None => revoked_response(&state, id).await?,
    };
    finish(&state, &settings, &session, response)
}
