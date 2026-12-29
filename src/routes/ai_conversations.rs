//! discourse-ai's AiBot::ConversationsController
//! (app/controllers/discourse_ai/ai_bot/conversations_controller.rb): a
//! member's conversations with the bot, a new one, and starring them, and
//! the page that shows them.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::session::{bad_csrf, csrf_ok};
use crate::params;
use crate::plugins::ai::agents::errors::{Errors, Numericality};
use crate::plugins::ai::ai_bot::conversation_route::{self, Modality, RouteError, Source};
use crate::plugins::ai::ai_bot::{
    TOPIC_AI_AGENT_ID_FIELD, TOPIC_AI_LLM_MODEL_ID_FIELD, conversations, page,
};
use crate::posting::create::NewPost;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::topic_list::{Mode, TopicListSerializer};
use crate::url::Urls;
use crate::{AppError, AppState};

const BASE: &str = page::PATH;

/// The actions' `requires_plugin` and `requires_login`: the site's settings
/// and the member.
async fn member(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
) -> Result<Result<(SiteSettings, i32), Response>, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if !crate::plugins::ai::enabled(&settings)? {
        return Ok(Err(super::topics::not_found_response(state)));
    }
    Ok(match guardian.user_id() {
        Some(id) => Ok((settings, id)),
        None => Err(super::login_required::not_logged_in(state)),
    })
}

fn failed(status: StatusCode, errors: Option<Vec<String>>) -> Response {
    let mut body = json!({ "failed": "FAILED" });
    if let Some(errors) = errors {
        body["errors"] = json!(errors);
    }
    (status, Json(body)).into_response()
}

fn csrf(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    p: &Map<String, Value>,
    verb: &str,
) -> bool {
    let pairs: Vec<(String, String)> = p
        .iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect();
    csrf_ok(state, headers, &pairs, uri.path(), verb)
}

/// GET /discourse-ai/ai-bot/conversations.json
pub async fn index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    let (settings, user_id) = match member(&state, &guardian).await? {
        Ok(found) => found,
        Err(refused) => return Ok(refused),
    };
    let p = params::parse(uri.query(), &headers, &Bytes::new());
    let mut errors = Errors::new(
        &state.i18n,
        "discourse_ai/ai_bot/list_conversations/contract",
    );
    let mut number = |name: &str, default: i64, rules: Numericality| {
        // The attribute is cast first: "abc" is 0, a blank is nil.
        let value = match p.get(name) {
            None => Some(default),
            Some(_) => params::string(&p, name)
                .filter(|v| !crate::ruby::is_blank(v))
                .map(|v| crate::ruby::to_i(&v)),
        };
        errors.numericality(name, &json!(value), false, &rules);
        value.unwrap_or(default)
    };
    let page = number(
        "page",
        0,
        Numericality {
            greater_than_or_equal_to: Some(0.0),
            ..Default::default()
        },
    );
    let per_page = number(
        "per_page",
        conversations::DEFAULT_PER_PAGE,
        Numericality {
            greater_than: Some(0.0),
            less_than_or_equal_to: Some(conversations::MAX_PER_PAGE),
            ..Default::default()
        },
    );
    if !errors.is_empty() {
        return Ok(failed(StatusCode::BAD_REQUEST, Some(errors.messages)));
    }
    let mut conn = state.pool.acquire().await?;
    let list = conversations::list(&mut conn, user_id, page, per_page).await?;
    // ConversationListSerializer
    let mut serializer = TopicListSerializer {
        conn: &mut conn,
        settings: &settings,
        i18n: &state.i18n,
        guardian: &guardian,
        urls: &Urls {
            config: &state.config,
            settings: &settings,
        },
        more_topics_url: None,
        category_id: None,
        group_id: None,
        prefetched: Default::default(),
    };
    let mut out = Vec::new();
    for topic in &list.topics {
        let mut json = serializer
            .serialize_topic(topic, &[], false, Mode::Reviewable)
            .await?;
        let starred_at = list.starred_at.get(&topic.id);
        json["ai_conversation_starred"] = json!(starred_at.is_some());
        json["ai_conversation_starred_at"] =
            json!(starred_at.map(|at| at.format("%Y-%m-%dT%H:%M:%SZ").to_string()));
        out.push(json);
    }
    Ok(Json(json!({
        "meta": { "page": page, "per_page": per_page, "has_more": list.has_more },
        "conversations": out,
    }))
    .into_response())
}

/// GET /discourse-ai/ai-bot/conversations: the page (the route and
/// controller discourse-ai-bot-conversations), or the list when JSON is
/// asked for. Visitors get the preview, or the login page without one.
pub async fn page(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, AppError> {
    if super::wants_json(uri.query(), &headers) {
        return index(State(state), AuthGuardian(guardian), headers, uri).await;
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if !crate::plugins::ai::enabled(&settings)? {
        return Ok(super::topics::not_found_response(&state));
    }
    if guardian.is_anonymous()
        && !crate::plugins::ai::ai_bot::keys::anonymous_preview(&settings, &guardian)?
    {
        drop(conn);
        return super::login_required::login_page(&state, &settings, &headers, &uri).await;
    }
    let mut frame = super::groups::frame(
        &state,
        &mut conn,
        &settings,
        &guardian,
        &headers,
        &uri,
        crate::sidebar::Active::Route(page::ROUTE.into()),
    )
    .await?;
    let panel = page::Panel::load(&mut conn, &settings, &state.i18n, &guardian, None).await?;
    let base_path = state.config.globals.relative_url_root();
    let chrome = &mut frame.site.chrome;
    chrome.use_ai_conversations_panel(base_path, &panel);
    chrome.add_body_class("ai-bot-conversations-page");
    let main = if guardian.is_anonymous() {
        page::preview_html(&state.i18n)
    } else {
        page::page_html(&mut conn, &settings, &state.i18n, &guardian).await?
    };
    super::groups::finish(frame, &settings, String::new(), main)
}

/// POST /discourse-ai/ai-bot/conversations
pub async fn create(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf(&state, &headers, &uri, &p, "POST") {
        return Ok(bad_csrf());
    }
    let (settings, _) = match member(&state, &guardian).await? {
        Ok(found) => found,
        Err(refused) => return Ok(refused),
    };
    let required = |name: &str| params::string(&p, name).filter(|v| !crate::ruby::is_blank(v));
    // conversation_route
    let Some(target) = required("target_username") else {
        return Ok(super::accounts::param_missing("target_username"));
    };
    let mut conn = state.pool.acquire().await?;
    let recipient: Option<i32> =
        sqlx::query_scalar("SELECT id FROM users WHERE username_lower = $1")
            .bind(target.to_lowercase())
            .fetch_optional(&mut *conn)
            .await?;
    if recipient.is_none() {
        return Ok(super::search::invalid_parameters(&state, "target_username"));
    }
    let route = conversation_route::Request {
        settings: &settings,
        i18n: &state.i18n,
        user: &guardian,
        modality: Modality::PersonalMessage,
        agent_id: params::string(&p, "ai_agent_id"),
        llm_model_id: params::string(&p, "ai_llm_model_id"),
        topic_id: None,
        recipient_user_id: recipient,
        speaker_id: None,
        selection_source: Source::Request,
        allow_general_fallback: true,
    };
    let route = match route.resolve(&mut conn).await {
        Ok(route) => route,
        Err(RouteError::Refused { message, .. }) => {
            return Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "errors": [message] })),
            )
                .into_response());
        }
        Err(RouteError::App(error)) => return Err(error),
    };
    let speaker: String = sqlx::query_scalar("SELECT username_lower FROM users WHERE id = $1")
        .bind(route.speaker_id)
        .fetch_one(&mut *conn)
        .await?;
    drop(conn);
    let Some(raw) = required("raw") else {
        return Ok(super::accounts::param_missing("raw"));
    };
    let mut topic_custom_fields = vec![(
        TOPIC_AI_AGENT_ID_FIELD.to_string(),
        route.agent.id.to_string(),
    )];
    if let Some((model, _)) = &route.model {
        topic_custom_fields.push((
            TOPIC_AI_LLM_MODEL_ID_FIELD.to_string(),
            model.id.to_string(),
        ));
    }
    let args = NewPost {
        raw,
        title: Some(crate::plugins::ai::t(
            &state.i18n,
            "discourse_ai.ai_bot.default_pm_prefix",
            &[],
        )),
        pm_recipients: Some(vec![speaker]),
        ai_personal_message: true,
        topic_custom_fields,
        user_agent: headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        advance_draft: true,
        first_post_checks: true,
        from_composer: true,
        ..Default::default()
    };
    super::posts::create_with(&state, &settings, &guardian, args, false).await
}

/// PUT /discourse-ai/ai-bot/conversations/:topic_id/starred
pub async fn update_starred(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(topic_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf(&state, &headers, &uri, &p, "PUT") {
        return Ok(bad_csrf());
    }
    let (settings, user_id) = match member(&state, &guardian).await? {
        Ok(found) => found,
        Err(refused) => return Ok(refused),
    };
    let Some(starred) = crate::ruby::cast_boolean(params::string(&p, "starred").as_deref()) else {
        let mut errors = Errors::new(
            &state.i18n,
            "discourse_ai/ai_bot/update_conversation_star/contract",
        );
        errors.add("starred", "inclusion", &[]);
        return Ok(failed(StatusCode::BAD_REQUEST, Some(errors.messages)));
    };
    let topic_id = i32::try_from(crate::ruby::to_i(&topic_id)).unwrap_or(0);
    let mut tx = state.pool.begin().await?;
    if !conversations::owned(&mut tx, user_id, topic_id).await?
        || guardian
            .can_see_topic_ids(&mut tx, &settings, &[topic_id])
            .await?
            .is_empty()
    {
        return Ok(super::topics::not_found_response(&state));
    }
    if !starred {
        conversations::unstar(&mut tx, user_id, topic_id).await?;
    } else if !conversations::star(&mut tx, user_id, topic_id).await? {
        return Ok(failed(StatusCode::UNPROCESSABLE_ENTITY, None));
    }
    tx.commit().await?;
    Ok(Json(json!({ "success": "OK", "starred": starred })).into_response())
}

pub(crate) fn routes(mut router: axum::Router<AppState>) -> axum::Router<AppState> {
    use axum::routing::{get, put};
    router = router
        .route(&format!("{BASE}.json"), get(index).post(create))
        .route(BASE, get(self::page).post(create));
    for suffix in ["", ".json"] {
        router = router.route(
            &format!("{BASE}/{{topic_id}}/starred{suffix}"),
            put(update_starred),
        );
    }
    router
}
