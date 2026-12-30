//! discourse-ai's AiBot::SharedAiConversationsController
//! (app/controllers/discourse_ai/ai_bot/shared_ai_conversations_controller.rb):
//! a member's shared conversations, sharing one and taking it back, and
//! the page a share key opens, with its stylesheet and script.

use std::sync::LazyLock;

use askama::Template;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use super::session::{bad_csrf, csrf_ok};
use crate::guardian::Guardian;
use crate::params;
use crate::plugins::ai::ai_bot::sharing::{self, PATH, Shared, SharedPost, Target};
use crate::plugins::ai::t;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::url::Urls;
use crate::{AppError, AppState};

const SHARE_CSS: &str =
    include_str!("../../vendor/discourse/plugins/discourse-ai/public/ai-share/share.css");
const HIGHLIGHT_JS: &str =
    include_str!("../../vendor/discourse/plugins/discourse-ai/public/ai-share/highlight.min.js");

/// `share_asset_url`'s versions: the files' digests.
static SHARE_CSS_SHA1: LazyLock<String> = LazyLock::new(|| digest(SHARE_CSS));
static HIGHLIGHT_JS_SHA1: LazyLock<String> = LazyLock::new(|| digest(HIGHLIGHT_JS));

fn digest(content: &str) -> String {
    format!("{:x}", Sha1::digest(content.as_bytes()))
}

async fn settings(state: &AppState) -> Result<SiteSettings, AppError> {
    let mut conn = state.pool.acquire().await?;
    Ok(SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?)
}

/// `requires_plugin`, `requires_login` and `require_site_settings!`, which
/// the list and taking a share back need only the plugin for.
async fn member(
    state: &AppState,
    guardian: &Guardian,
    sharing: bool,
) -> Result<Result<(SiteSettings, i32), Response>, AppError> {
    let settings = settings(state).await?;
    if !crate::plugins::ai::enabled(&settings)? {
        return Ok(Err(super::topics::not_found_response(state)));
    }
    let Some(user_id) = guardian.user_id() else {
        return Ok(Err(super::login_required::not_logged_in(state)));
    };
    if sharing && !sharing::enabled(&settings)? {
        return Ok(Err(super::topics::not_found_response(state)));
    }
    Ok(Ok((settings, user_id)))
}

fn csrf(state: &AppState, headers: &HeaderMap, uri: &Uri, body: &Bytes, verb: &str) -> bool {
    let pairs: Vec<(String, String)> = params::parse(uri.query(), headers, body)
        .iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect();
    csrf_ok(state, headers, &pairs, uri.path(), verb)
}

fn topic_id(raw: &str) -> i32 {
    i32::try_from(crate::ruby::to_i(raw)).unwrap_or(0)
}

/// `/\A[1-9]\d{0,9}\z/`
fn is_user_id(raw: &str) -> bool {
    (1..=10).contains(&raw.len())
        && raw.bytes().all(|b| b.is_ascii_digit())
        && !raw.starts_with('0')
}

/// GET /discourse-ai/ai-bot/shared-ai-conversations
pub async fn index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    let (settings, user_id) = match member(&state, &guardian, false).await? {
        Ok(found) => found,
        Err(refused) => return Ok(refused),
    };
    let p = params::parse(uri.query(), &headers, &Bytes::new());
    let invalid = |name: &str| Ok(super::search::invalid_parameters(&state, name));
    let mut conn = state.pool.acquire().await?;
    let owner_id = match p.get("user_id") {
        None => user_id,
        Some(raw) => {
            let raw = params::scalar(raw).unwrap_or_default();
            if !is_user_id(&raw) {
                return invalid("user_id");
            }
            // can_inspect_ai_shares?: one's own, or an admin.
            let owner: Option<i32> = match raw.parse::<i32>() {
                Ok(id) => {
                    sqlx::query_scalar("SELECT id FROM users WHERE id = $1")
                        .bind(id)
                        .fetch_optional(&mut *conn)
                        .await?
                }
                Err(_) => None,
            };
            match owner.filter(|id| *id == user_id || guardian.is_admin()) {
                Some(id) => id,
                None => return Ok(super::search::invalid_access(&state)),
            }
        }
    };
    let order = match p.get("order") {
        None => "newest".to_string(),
        Some(order) => params::scalar(order).unwrap_or_default(),
    };
    if !matches!(order.as_str(), "newest" | "oldest") {
        return invalid("order");
    }
    let cursor = match p.get("cursor") {
        None => None,
        Some(raw) => {
            let raw = params::scalar(raw).unwrap_or_default();
            match sharing::parse_cursor(&raw, &order) {
                Some(cursor) => Some(cursor),
                None => return invalid("cursor"),
            }
        }
    };
    let can_manage = owner_id == user_id;
    let mut list = sharing::list(
        &mut conn,
        &settings,
        state.config.globals.relative_url_root(),
        owner_id,
        order == "newest",
        cursor,
        !can_manage,
    )
    .await?;
    list["user_id"] = json!(owner_id);
    list["can_manage"] = json!(can_manage);
    Ok(Json(list).into_response())
}

/// The topic asked for, or why it can't be shared.
async fn shareable(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    id: i32,
) -> Result<Result<Target, Response>, AppError> {
    let Some(topic) = Target::find(&mut *conn, id).await? else {
        return Ok(Err(super::topics::not_found_response(state)));
    };
    Ok(
        match sharing::share_error(conn, settings, guardian, &topic).await? {
            Some(error) => Err(super::search::invalid_access_with(state, error.key())),
            None => Ok(topic),
        },
    )
}

/// POST /discourse-ai/ai-bot/shared-ai-conversations
pub async fn create(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    if !csrf(&state, &headers, &uri, &body, "POST") {
        return Ok(bad_csrf());
    }
    let (settings, user_id) = match member(&state, &guardian, true).await? {
        Ok(found) => found,
        Err(refused) => return Ok(refused),
    };
    let p = params::parse(uri.query(), &headers, &body);
    let id = topic_id(&params::string(&p, "topic_id").unwrap_or_default());
    let mut tx = state.pool.begin().await?;
    let topic = match shareable(&state, &mut tx, &settings, &guardian, id).await? {
        Ok(topic) => topic,
        Err(refused) => return Ok(refused),
    };
    let limiter = crate::rate_limiter::RateLimiter::new(
        Some(crate::rate_limiter::LimitUser {
            id: user_id,
            staff: guardian.is_staff(),
        }),
        "share-ai-conversation",
        10,
        60,
    );
    if let Err(limit) = limiter
        .performed(&state.pool, state.config.rate_limits)
        .await?
    {
        return Ok(limit.into_response(&state.i18n));
    }
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let key = sharing::share(&mut tx, &settings, &state.i18n, &urls, user_id, &topic).await?;
    let Some(key) = key else {
        let error = t(
            &state.i18n,
            "discourse_ai.share_ai.errors.failed_to_share",
            &[],
        );
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "failed": "FAILED", "error": error })),
        )
            .into_response());
    };
    tx.commit().await?;
    Ok(Json(json!({ "success": "OK", "share_key": key })).into_response())
}

/// DELETE /discourse-ai/ai-bot/shared-ai-conversations/:share_key
pub async fn destroy(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(share_key): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    if !csrf(&state, &headers, &uri, &body, "DELETE") {
        return Ok(bad_csrf());
    }
    let (_, user_id) = match member(&state, &guardian, false).await? {
        Ok(found) => found,
        Err(refused) => return Ok(refused),
    };
    let key = share_key.strip_suffix(".json").unwrap_or(&share_key);
    let mut tx = state.pool.begin().await?;
    let shared = Shared::by_key(&mut tx, key)
        .await?
        .filter(|shared| shared.user_id == user_id || guardian.is_admin());
    let Some(shared) = shared else {
        return Ok(super::search::invalid_access(&state));
    };
    sharing::destroy(&mut tx, &shared).await?;
    tx.commit().await?;
    let message = t(
        &state.i18n,
        "discourse_ai.share_ai.errors.conversation_deleted",
        &[],
    );
    Ok(Json(json!({ "success": "OK", "message": message })).into_response())
}

/// GET /discourse-ai/ai-bot/shared-ai-conversations/preview/:topic_id
pub async fn preview(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let (settings, _) = match member(&state, &guardian, true).await? {
        Ok(found) => found,
        Err(refused) => return Ok(refused),
    };
    let mut conn = state.pool.acquire().await?;
    let topic = match shareable(&state, &mut conn, &settings, &guardian, topic_id(&id)).await? {
        Ok(topic) => topic,
        Err(refused) => return Ok(refused),
    };
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let data = sharing::build(&mut conn, &settings, &state.i18n, &urls, &topic, true).await?;
    let mut body = json!({
        "llm_name": data.llm_name,
        "title": data.title,
        "excerpt": data.excerpt,
        "context": data.context,
    });
    if let Some(key) = Shared::key_of(&mut conn, topic.id).await? {
        body["share_key"] = Value::String(key);
    }
    body["topic_id"] = json!(topic.id);
    Ok(Json(body).into_response())
}

/// show.html.erb
#[derive(Template)]
#[template(path = "ai_shared_conversation.html")]
struct Page<'a> {
    shared: &'a Shared,
    posts: Vec<PagePost<'a>>,
    title: String,
    description: String,
    url: String,
    base_url: String,
    site_title: String,
    show_model_name: bool,
    first_time: String,
    first_date: String,
    share_css: String,
    highlight_js: String,
    copied: String,
    copy_embed: String,
}

struct PagePost<'a> {
    post: &'a SharedPost,
    time: String,
    date: String,
}

/// A text as a script's string, unable to close the script.
fn js_string(text: &str) -> String {
    Value::from(text).to_string().replace('<', "\\u003c")
}

fn asset_url(state: &AppState, version: &str, name: &str) -> String {
    let path = format!("{PATH}/asset/{version}/{name}");
    let root = state.config.globals.relative_url_root();
    match state.config.globals.cdn_url() {
        Some(cdn) => format!("{cdn}{root}{path}"),
        // GlobalPath.cdn_path leaves the base path out without a CDN,
        // where the page would then miss its assets.
        None => format!("{root}{path}"),
    }
}

/// GET /discourse-ai/ai-bot/shared-ai-conversations/:share_key
pub async fn show(
    State(state): State<AppState>,
    Path(share_key): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    let settings = settings(&state).await?;
    if !sharing::enabled(&settings)? {
        return Ok(super::topics::not_found_response(&state));
    }
    let (key, as_json) = match share_key.strip_suffix(".json") {
        Some(key) => (key, true),
        None => (share_key.as_str(), super::wants_json(uri.query(), &headers)),
    };
    let mut conn = state.pool.acquire().await?;
    let Some(shared) = Shared::by_key(&mut conn, key).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    if !shared.publicly_visible(&mut conn, &settings).await? {
        return Ok(super::topics::not_found_response(&state));
    }
    let posts = shared.populated(&mut conn).await?;
    let mut response = if as_json {
        Json(shared.to_json(&posts)).into_response()
    } else {
        Html(page(&state, &settings, &shared, &posts, &uri)?).into_response()
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=60, public"),
    );
    headers.insert("X-Robots-Tag", HeaderValue::from_static("noindex"));
    Ok(response)
}

fn page(
    state: &AppState,
    settings: &SiteSettings,
    shared: &Shared,
    posts: &[SharedPost],
    uri: &Uri,
) -> Result<String, AppError> {
    let urls = Urls {
        config: &state.config,
        settings,
    };
    let site_title = settings.get("title")?.to_s();
    let locale = settings.get("default_locale")?.to_s();
    let posts: Vec<PagePost> = posts
        .iter()
        .map(|post| PagePost {
            post,
            time: post.created_at.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            date: post.created_at.format("%Y-%m-%d").to_string(),
        })
        .collect();
    let first = posts.first();
    let page = Page {
        title: t(
            &state.i18n,
            "discourse_ai.share_ai.title",
            &[("title", &shared.title), ("site_name", &site_title)],
        ),
        description: shared.formatted_excerpt(&state.i18n),
        url: format!("{}{}", urls.base_url_no_prefix()?, uri),
        base_url: urls.base_url()?,
        site_title,
        show_model_name: settings.get("ai_bot_show_model_name")?.truthy(),
        first_time: first.map(|p| p.time.clone()).unwrap_or_default(),
        first_date: first
            .map(|p| {
                crate::plugins::narrative_bot::certificate::localize_date(
                    &state.i18n.locale(&locale),
                    p.post.created_at.date_naive(),
                )
            })
            .unwrap_or_default(),
        share_css: asset_url(state, &SHARE_CSS_SHA1, "share.css"),
        highlight_js: asset_url(state, &HIGHLIGHT_JS_SHA1, "highlight.js"),
        copied: js_string(&t(&state.i18n, "discourse_ai.ai_artifact.copied", &[])),
        copy_embed: js_string(&t(&state.i18n, "discourse_ai.ai_artifact.copy_embed", &[])),
        shared,
        posts,
    };
    Ok(page.render().map_err(crate::html::HtmlError::from)?)
}

/// GET /discourse-ai/ai-bot/shared-ai-conversations/asset/:version/:name
pub async fn asset(
    State(state): State<AppState>,
    Path((_, name)): Path<(String, String)>,
) -> Result<Response, AppError> {
    if !sharing::enabled(&settings(&state).await?)? {
        return Ok(super::topics::not_found_response(&state));
    }
    let (content, kind) = match name.split('.').next() {
        Some("share") => (SHARE_CSS, "text/css; charset=utf-8"),
        Some("highlight") => (HIGHLIGHT_JS, "application/javascript; charset=utf-8"),
        _ => return Ok(super::topics::not_found_response(&state)),
    };
    Ok((
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "max-age=31556952, public, immutable"),
        ],
        content,
    )
        .into_response())
}

pub(crate) fn routes(mut router: axum::Router<AppState>) -> axum::Router<AppState> {
    use axum::routing::get;
    for suffix in ["", ".json"] {
        router = router.route(&format!("{PATH}{suffix}"), get(index).post(create));
    }
    router
        .route(&format!("{PATH}/{{share_key}}"), get(show).delete(destroy))
        .route(&format!("{PATH}/asset/{{version}}/{{name}}"), get(asset))
        .route(&format!("{PATH}/preview/{{topic_id}}"), get(preview))
}
