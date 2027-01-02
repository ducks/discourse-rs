//! Port of app/controllers/posts_controller.rb#create, #update,
//! #revisions, #latest_revision and #short_link.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::session::{bad_csrf, csrf_ok};
use crate::params;
use crate::posting::Ctx;
use crate::posting::create::{self, NewPost, Outcome};
use crate::posting::revise::{self, Changes};
use crate::posting::revise_topic::TopicFields;
use crate::posting::revisions::{self, RevisionResult, Which};
use crate::pretty_text::Host;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::topic_view::{Options, TopicView};
use crate::url::Urls;
use crate::{AppError, AppState, Unsupported};

/// `create_params` that this slice does not write: refused, not ignored.
const UNPORTED_CREATE_PARAMS: [&str; 12] = [
    "target_usernames",
    "shared_draft",
    "is_warning",
    "image_sizes",
    "embed_url",
    "created_at",
    "external_id",
    "auto_track",
    "visible",
    "locale",
    "skip_validations",
    "featured_link",
];

fn json_error(status: StatusCode, errors: Vec<String>) -> Response {
    (status, Json(json!({"errors": errors}))).into_response()
}

/// The scalar params, for the CSRF token lookup.
fn form_pairs(map: &Map<String, Value>) -> Vec<(String, String)> {
    map.iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect()
}

/// `editable_topic_custom_fields` of `meta_data`, then of
/// `topic_custom_fields`: the fields plugins let anyone set, or the message
/// refusing the rest.
fn editable_topic_custom_fields(
    settings: &SiteSettings,
    p: &Map<String, Value>,
) -> Result<Result<Vec<(String, String)>, String>, AppError> {
    use crate::plugins::ai::ai_bot::{TOPIC_AI_LLM_MODEL_ID_FIELD, topic_agent_validator};
    let editable: &[&str] = if crate::plugins::ai::enabled(settings)? {
        &topic_agent_validator::EDITABLE_FIELDS
    } else {
        &[]
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for key in ["meta_data", "topic_custom_fields"] {
        let fields = match p.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(s)) if crate::ruby::is_blank(s) => continue,
            Some(Value::Object(fields)) => fields,
            Some(_) => return Err(Unsupported("topic custom fields that aren't a hash").into()),
        };
        let refused: Vec<&str> = fields
            .keys()
            .map(String::as_str)
            .filter(|k| !editable.contains(k))
            .collect();
        if !refused.is_empty() {
            return Ok(Err(format!(
                "The following keys in :{key} are not permitted: {}",
                refused.join(", ")
            )));
        }
        for (name, value) in fields {
            if let Some(value) = params::scalar(value) {
                out.retain(|(n, _)| n != name);
                out.push((name.clone(), value));
            }
        }
    }
    // An integer field is kept as one; the validator refuses the rest.
    for (name, value) in &mut out {
        if name == TOPIC_AI_LLM_MODEL_ID_FIELD
            && crate::plugins::ai::ai_bot::conversation_route::parse_id(value).is_some()
        {
            *value = crate::ruby::to_i(value).to_string();
        }
    }
    Ok(Ok(out))
}

/// POST /posts(.json)
pub async fn create(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    if guardian.is_anonymous() {
        return Ok(super::login_required::not_logged_in(&state));
    }
    // reject_too_many_tags!(:tags)
    {
        let mut conn = state.pool.acquire().await?;
        let settings =
            SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
        if let Some(error) = crate::tagging::too_many_tags(&settings, &state.i18n, p.get("tags"))? {
            return Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, vec![error]));
        }
    }
    if let Some(key) = UNPORTED_CREATE_PARAMS.iter().find(|k| p.contains_key(**k)) {
        tracing::warn!(param = key, "posts#create param not ported");
        return Err(
            Unsupported("posts#create params beyond raw, topic, title, category and tags").into(),
        );
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    drop(conn);
    let integer = |k: &str| params::integer(&p, k);
    let boolean = |k: &str| crate::ruby::cast_boolean(params::string(&p, k).as_deref());
    // create_params: no_bump for those who may skip the bump, whisper for
    // whisperers, and the WordPress munging of unlist_topic into visible
    // (any value but "false" unlists).
    let no_bump = boolean("no_bump") == Some(true);
    if no_bump && !guardian.can_skip_bump() {
        return Ok(super::search::invalid_parameters(&state, "no_bump"));
    }
    let whisper = boolean("whisper") == Some(true);
    if whisper && !guardian.is_whisperer(&settings)? {
        return Ok(super::search::invalid_access_with(
            &state,
            "invalid_whisper_access",
        ));
    }
    let visible = params::string(&p, "unlist_topic").map(|v| v == "false");
    let api = headers.contains_key(crate::session::api_key::HEADER_API_KEY);
    // archetype: a private message to target_recipients, split as
    // create_params does: the groups the user may message, then the rest
    // as usernames (emails among them refused later).
    let mut pm_groups = Vec::new();
    let pm_recipients = match params::string(&p, "archetype").as_deref() {
        None | Some("") | Some("regular") => None,
        Some("private_message") => {
            let raw = params::string(&p, "target_recipients").unwrap_or_default();
            let mut names: Vec<String> = raw.split(',').map(str::to_lowercase).collect();
            // Ruby's split drops trailing empty pieces.
            while names.last().is_some_and(String::is_empty) {
                names.pop();
            }
            let mut conn = state.pool.acquire().await?;
            pm_groups =
                crate::posting::group_messages::messageable_names(&mut conn, &guardian, &names)
                    .await?;
            names.retain(|n| !pm_groups.contains(n));
            Some(names)
        }
        Some(_) => return Err(Unsupported("archetypes other than private messages").into()),
    };
    let topic_custom_fields = match editable_topic_custom_fields(&settings, &p)? {
        Ok(fields) => fields,
        Err(refused) => return Ok(super::search::invalid_parameters(&state, &refused)),
    };
    let args = NewPost {
        topic_custom_fields,
        raw: params::string(&p, "raw").unwrap_or_default(),
        topic_id: integer("topic_id").map(|v| v as i32),
        title: params::string(&p, "title"),
        category: params::string(&p, "category"),
        reply_to_post_number: integer("reply_to_post_number").map(|v| v as i32),
        typing_duration_msecs: integer("typing_duration_msecs"),
        composer_open_duration_msecs: integer("composer_open_duration_msecs"),
        composer_version: integer("composer_version").map(|v| v as i32),
        user_agent: headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        pm_recipients,
        pm_groups,
        email: None,
        // is_api?: an admin API key (the session middleware checked it).
        advance_draft: !api,
        draft_key: params::string(&p, "draft_key"),
        tags_payload: p.get("tags").cloned(),
        // TopicCreator reads them; a reply ignores them.
        tags: if integer("topic_id").is_some() {
            None
        } else {
            crate::tagging::parse_param(p.get("tags"))?
        },
        first_post_checks: !api,
        // create_params permits import_mode on API requests only, "true"
        // as true and anything else as false.
        import_mode: api && params::string(&p, "import_mode").as_deref() == Some("true"),
        from_composer: true,
        whisper,
        no_bump,
        visible,
        // discourse-ai's permitted post create params.
        ai_requested: crate::plugins::ai::ai_bot::schedule::Requested {
            agent_id: params::string(&p, "ai_agent_id"),
            llm_model_id: params::string(&p, "ai_llm_model_id"),
        },
        // discourse-post-voting's NewPostManager handler, on its permitted
        // create_as_post_voting param.
        subtype: if crate::plugins::post_voting::enabled(&settings)? {
            crate::plugins::post_voting::lifecycle::new_topic_subtype(
                integer("topic_id").map(|v| v as i32),
                params::string(&p, "create_as_post_voting").as_deref(),
                params::string(&p, "archetype").as_deref(),
            )
            .map(str::to_string)
        } else {
            None
        },
        ..Default::default()
    };
    let nested = params::string(&p, "nested_post")
        .is_some_and(|v| v != "false" && !crate::ruby::is_blank(&v));
    crate::heap::on_heap(|| create_with(&state, &settings, &guardian, args, nested)).await
}

/// NewPostManager over the arguments, answered with NewPostResultSerializer:
/// a post on its own unless `nested` (backwards_compatible_json).
pub(super) async fn create_with(
    state: &AppState,
    settings: &SiteSettings,
    guardian: &crate::guardian::Guardian,
    args: NewPost,
    nested: bool,
) -> Result<Response, AppError> {
    let cook_host = Host::from_state(state);
    let ctx = Ctx {
        host: &cook_host,
        settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    // In import mode PostCreator leaves the post's topic unreloaded, so
    // the reply's serialized posts_count is the one from before it.
    let stale_posts_count: Option<i32> = match args.topic_id.filter(|_| args.import_mode) {
        Some(topic_id) => {
            sqlx::query_scalar("SELECT posts_count FROM topics WHERE id = $1")
                .bind(topic_id)
                .fetch_optional(&state.pool)
                .await?
        }
        None => None,
    };
    match crate::heap::on_heap(|| create::create(&state.pool, &ctx, guardian, args)).await? {
        Outcome::Created { post_id } => {
            let mut post = crate::heap::on_heap(|| {
                serialize_post(state, settings, guardian, post_id, false, true)
            })
            .await?;
            if let (Some(count), Value::Object(p)) = (stale_posts_count, &mut post) {
                p.insert("posts_count".into(), json!(count));
            }
            // Rails serializes the post object it created, whose reads the
            // creator's post timing bumped only in the database.
            if let Value::Object(p) = &mut post {
                p.insert("reads".into(), json!(0));
                p.insert("readers_count".into(), json!(0));
            }
            if nested {
                post = json!({"action": "create_post", "post": post, "success": true});
            }
            Ok((StatusCode::OK, Json(post)).into_response())
        }
        Outcome::Invalid(errors) => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"action": "create_post", "errors": errors})),
        )
            .into_response()),
        Outcome::Refused { action, errors } => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"action": action, "errors": errors})),
        )
            .into_response()),
        Outcome::InvalidRaw(errors) => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"action": "created_post", "errors": [errors]})),
        )
            .into_response()),
        Outcome::Enqueued(enqueued) => {
            let status = if enqueued.errors.is_empty() {
                StatusCode::OK
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            Ok((status, Json(enqueued.json())).into_response())
        }
        Outcome::Forbidden => Ok(super::search::invalid_access(state)),
        Outcome::InvalidParameter(name) => Ok(super::search::invalid_parameters(state, name)),
        Outcome::RateLimited(refused) => Ok(refused.into_response(&state.i18n)),
    }
}

/// PostSerializer for one post, as create and update answer.
pub(super) async fn serialize_post(
    state: &AppState,
    settings: &SiteSettings,
    guardian: &crate::guardian::Guardian,
    post_id: i32,
    with_link_counts: bool,
    with_raw_and_draft_sequence: bool,
) -> Result<Value, AppError> {
    let mut conn = state.pool.acquire().await?;
    let urls = Urls {
        config: &state.config,
        settings,
    };
    let mut view = TopicView {
        conn: &mut conn,
        settings,
        i18n: &state.i18n,
        guardian,
        urls: &urls,
        options: Options {
            page: 0,
            post_number: None,
            ..Default::default()
        },
        post_types: Vec::new(),
        logo_small_url: None,
    };
    Ok(view
        .serialize_single_post(post_id, with_link_counts, with_raw_and_draft_sequence, true)
        .await?)
}

/// PostSerializer for one post outside a topic view and without the
/// viewer's actions (`post_actions` nil), as plugin controllers render it.
pub(super) async fn serialize_post_alone(
    state: &AppState,
    settings: &SiteSettings,
    guardian: &crate::guardian::Guardian,
    post_id: i32,
) -> Result<Value, AppError> {
    let mut conn = state.pool.acquire().await?;
    let urls = Urls {
        config: &state.config,
        settings,
    };
    let mut view = TopicView {
        conn: &mut conn,
        settings,
        i18n: &state.i18n,
        guardian,
        urls: &urls,
        options: Options {
            page: 0,
            post_number: None,
            ..Default::default()
        },
        post_types: Vec::new(),
        logo_small_url: None,
    };
    Ok(view
        .serialize_single_post(post_id, false, false, false)
        .await?)
}

/// Rails' `(.:format)` on the last segment.
fn strip_format(segment: &str) -> &str {
    segment.strip_suffix(".json").unwrap_or(segment)
}

/// PUT /posts/:id(.json)
pub async fn update(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let id = strip_format(&id).to_string();
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "PUT") {
        return Ok(bad_csrf());
    }
    if guardian.is_anonymous() {
        return Ok(super::login_required::not_logged_in(&state));
    }
    let Some(Value::Object(post_params)) = p.get("post").filter(|v| match v {
        Value::Object(m) => !m.is_empty(),
        _ => false,
    }) else {
        return Ok(json_error(
            StatusCode::BAD_REQUEST,
            vec!["param is missing or the value is empty or invalid: post".into()],
        ));
    };
    // topic_id is what Ember's composer sends along, unread.
    for key in post_params.keys() {
        if !matches!(
            key.as_str(),
            "raw"
                | "edit_reason"
                | "original_text"
                | "raw_old"
                | "topic_id"
                | "locale"
                | "category_id"
                | "bypass_bump"
                | "reply_to_post_number"
        ) {
            return Err(Unsupported(
                "posts#update fields beyond raw, edit_reason, locale, category_id and reply_to_post_number",
            )
            .into());
        }
    }
    if p.get("image_sizes").is_some_and(|v| match v {
        Value::Object(m) => !m.is_empty(),
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        _ => true,
    }) {
        return Err(Unsupported("posts#update image_sizes (process_post's image sizes)").into());
    }
    let Ok(post_id) = id.parse::<i32>() else {
        return Ok(super::topics::not_found_response(&state));
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let cook_host = Host::from_state(&state);
    let ctx = Ctx {
        host: &cook_host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    type Found = (
        Option<i32>,
        bool,
        chrono::NaiveDateTime,
        i32,
        i32,
        Option<String>,
        i32,
    );
    let exists: Option<Found> = sqlx::query_as(
        "SELECT user_id, deleted_at IS NOT NULL, created_at, topic_id, post_number, locale, \
                post_type \
             FROM posts WHERE id = $1",
    )
    .bind(post_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((author, deleted, created_at, topic_id, post_number, locale, post_type)) = exists
    else {
        return Ok(super::topics::not_found_response(&state));
    };
    if deleted {
        if guardian.is_staff() {
            return Err(Unsupported("editing deleted posts").into());
        }
        return Ok(super::topics::not_found_response(&state));
    }
    // can_edit?: the visibility the guardian needs, without the 404.
    let can_edit = match revisions::find_post(&mut conn, &ctx, &guardian, post_id).await? {
        Some(access) => access.can_edit(&ctx, &guardian)?,
        None => false,
    };
    if !can_edit
        && author == guardian.user_id()
        && guardian.edit_time_limit_expired(&settings, created_at)?
    {
        return Ok(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            vec![ctx.t("too_late_to_edit")],
        ));
    }
    if !can_edit {
        return Ok(super::search::invalid_access(&state));
    }
    // changes[:raw] is always there: none sent is a blank raw.
    let raw = Some(
        post_params
            .get("raw")
            .and_then(params::scalar)
            .unwrap_or_default(),
    );
    let original_text = post_params
        .get("original_text")
        .or_else(|| post_params.get("raw_old"))
        .and_then(params::scalar)
        .filter(|t| !t.trim().is_empty());
    if let Some(original) = original_text {
        let current: String = sqlx::query_scalar("SELECT raw FROM posts WHERE id = $1")
            .bind(post_id)
            .fetch_one(&mut *conn)
            .await?;
        if original != current {
            return Ok(json_error(
                StatusCode::CONFLICT,
                vec![ctx.t("edit_conflict")],
            ));
        }
    }
    // changes[:locale]: always sent, so a post with a locale loses it
    // when none comes.
    let new_locale = post_params
        .get("locale")
        .and_then(params::scalar)
        .filter(|l| !l.is_empty());
    if new_locale != locale {
        return Err(Unsupported("changing a post's locale").into());
    }
    // A first post takes the title and category as posts#create does.
    let mut topic = TopicFields::default();
    if post_number == 1 {
        let (topic_title, topic_category): (String, Option<i32>) =
            sqlx::query_as("SELECT title, category_id FROM topics WHERE id = $1")
                .bind(topic_id)
                .fetch_one(&mut *conn)
                .await?;
        if let Some(title) = p.get("title").filter(|v| !v.is_null()) {
            let title =
                params::scalar(title).ok_or(Unsupported("posts#update title of another shape"))?;
            if title != topic_title
                && !super::topic_update::can_edit_topic(&mut conn, &settings, &guardian, topic_id)
                    .await?
            {
                return Ok(super::search::invalid_access(&state));
            }
            topic.title = Some(title);
        }
        if let Some(category) = post_params.get("category_id").filter(|v| !v.is_null()) {
            let category = params::scalar(category)
                .ok_or(Unsupported("posts#update category_id of another shape"))?;
            let category_id = crate::ruby::to_i(&category) as i32;
            if category_id != topic_category.unwrap_or(0) {
                if !super::topic_update::can_edit_topic(&mut conn, &settings, &guardian, topic_id)
                    .await?
                {
                    return Ok(super::search::invalid_access(&state));
                }
                let exists: bool =
                    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM categories WHERE id = $1)")
                        .bind(category_id)
                        .fetch_one(&mut *conn)
                        .await?;
                if !exists && category_id != 0 {
                    return Ok(json_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        vec![ctx.t("category.errors.not_found")],
                    ));
                }
                if !crate::posting::revise_topic::can_move_topic_to_category(
                    &mut conn,
                    &settings,
                    &guardian,
                    category_id,
                )
                .await?
                {
                    return Ok(super::search::invalid_access(&state));
                }
            }
            topic.category_id = Some(category_id);
        }
    }
    // bypass_bump, for those who may update bumped_at.
    let bypass_bump = match p
        .get("bypass_bump")
        .or_else(|| post_params.get("bypass_bump"))
    {
        Some(v) if guardian.is_staff() || guardian.has_trust_level(4) => {
            let v = params::scalar(v).ok_or(Unsupported("bypass_bump of another shape"))?;
            crate::ruby::cast_boolean(Some(&v)) == Some(true)
        }
        _ => false,
    };
    // changes[:reply_to_post_number] when the key is sent: blank for none
    // (the revisor's `presence`), else its to_i.
    let reply_to_post_number = match post_params.get("reply_to_post_number") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => {
            let v =
                params::scalar(v).ok_or(Unsupported("reply_to_post_number of another shape"))?;
            Some(if v.trim().is_empty() {
                None
            } else {
                Some(crate::ruby::to_i(&v) as i32)
            })
        }
    };
    drop(conn);
    let changes = Changes {
        raw,
        edit_reason: post_params.get("edit_reason").and_then(params::scalar),
        topic,
        bypass_bump,
        reply_to_post_number,
        // Staff edits to small action posts aren't validated.
        skip_validations: post_type == crate::posting::post_types::SMALL_ACTION
            && guardian.is_staff(),
        ..Default::default()
    };
    match revise::revise(&state.pool, &ctx, &guardian, post_id, changes).await? {
        revise::Outcome::Invalid(errors) => {
            Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, errors))
        }
        revise::Outcome::RateLimited(refused) => Ok(refused.into_response(&state.i18n)),
        // posts#update checks raw_old itself and passes no expected_raw.
        revise::Outcome::EditConflict => {
            Err(Unsupported("an expected_raw conflict on posts#update").into())
        }
        revise::Outcome::Revised => {
            let post = serialize_post(&state, &settings, &guardian, post_id, true, true).await?;
            Ok((StatusCode::OK, Json(json!({"post": post}))).into_response())
        }
    }
}

/// GET /posts/:id/revisions/:revision(.json) and .../revisions/latest(.json)
pub async fn revision(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path((id, revision)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let revision = strip_format(&revision);
    let which = if revision == "latest" {
        Which::Latest
    } else if !revision.is_empty() && revision.chars().all(|c| c.is_ascii_digit()) {
        Which::Number(revision.to_string())
    } else {
        // The route's `revision: /\d+/` constraint: no route matches.
        return Ok(super::topics::not_found_response(&state));
    };
    let Ok(post_id) = id.parse::<i32>() else {
        return Ok(super::topics::not_found_response(&state));
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let cook_host = Host::from_state(&state);
    let ctx = Ctx {
        host: &cook_host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    Ok(
        match revisions::show(&mut conn, &ctx, &guardian, post_id, which).await? {
            RevisionResult::Found(json) => (StatusCode::OK, Json(json)).into_response(),
            RevisionResult::NotFound => super::topics::not_found_response(&state),
            RevisionResult::InvalidRevision => {
                super::search::invalid_parameters(&state, "revision")
            }
            RevisionResult::Forbidden => super::search::invalid_access(&state),
        },
    )
}

/// GET /posts/:id(.json) (posts#show): the post as by_number gives it,
/// found by its id (the review queue's edit loads it). A past version
/// (`version`) isn't ported.
pub async fn show(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Response, AppError> {
    if uri
        .query()
        .is_some_and(|q| q.split('&').any(|p| p.starts_with("version=")))
    {
        return Err(Unsupported("posts#show of a past version").into());
    }
    // Post.where(id:): a param that isn't a number finds nothing.
    let Ok(post_id) = strip_format(&id).parse::<i32>() else {
        return Ok(super::topics::not_found_response(&state));
    };
    display_post(&state, &guardian, post_id).await
}

/// GET /posts/by_number/:topic_id/:post_number(.json) (posts#by_number):
/// the post at that number as render_post_json gives it (PostSerializer
/// with `raw` and the viewer's actions), found with deleted ones as
/// find_post_using does: a deleted post, or one in a deleted topic, for
/// those who can moderate the topic. Quote expansion reads it. A past
/// version (`version`) isn't ported.
pub async fn by_number(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path((topic_id, post_number)): Path<(String, String)>,
    uri: Uri,
) -> Result<Response, AppError> {
    if uri
        .query()
        .is_some_and(|q| q.split('&').any(|p| p.starts_with("version=")))
    {
        return Err(Unsupported("posts#by_number of a past version").into());
    }
    let (Ok(topic_id), Ok(post_number)) = (
        topic_id.parse::<i32>(),
        strip_format(&post_number).parse::<i32>(),
    ) else {
        return Ok(super::topics::not_found_response(&state));
    };
    let mut conn = state.pool.acquire().await?;
    // finder.with_deleted.first
    let post_id: Option<i32> = sqlx::query_scalar(
        "SELECT id FROM posts WHERE topic_id = $1 AND post_number = $2 ORDER BY id LIMIT 1",
    )
    .bind(topic_id)
    .bind(post_number)
    .fetch_optional(&mut *conn)
    .await?;
    drop(conn);
    let Some(post_id) = post_id else {
        return Ok(super::topics::not_found_response(&state));
    };
    display_post(&state, &guardian, post_id).await
}

/// `find_post_using` past its finder, then `display_post`:
/// render_post_json for a post the viewer may see.
async fn display_post(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    post_id: i32,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let cook_host = Host::from_state(state);
    let ctx = Ctx {
        host: &cook_host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    if revisions::find_post_with_deleted(&mut conn, &ctx, guardian, post_id)
        .await?
        .is_none()
    {
        return Ok(super::topics::not_found_response(state));
    }
    drop(conn);
    let mut post = serialize_post(state, &settings, guardian, post_id, false, true).await?;
    // render_post_json gives the serializer no draft_sequence.
    if let Value::Object(p) = &mut post {
        p.shift_remove("draft_sequence");
    }
    Ok(Json(post).into_response())
}

/// `raw_email_for_post`: `Post.unscoped.find` (deleted posts too), then
/// `ensure_can_see!` and `ensure_can_view_raw_email!`; the stored raw
/// email, or the response that refuses it.
async fn raw_email_for_post(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    id: &str,
) -> Result<Result<Option<String>, Response>, AppError> {
    // requires_login
    if !guardian.is_authenticated() {
        return Ok(Err(super::login_required::not_logged_in(state)));
    }
    let Ok(post_id) = i32::try_from(crate::ruby::to_i(id)) else {
        return Ok(Err(super::topics::not_found_response(state)));
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let row: Option<(i32, Option<String>)> =
        sqlx::query_as("SELECT topic_id, raw_email FROM posts WHERE id = $1")
            .bind(post_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((topic_id, raw_email)) = row else {
        return Ok(Err(super::topics::not_found_response(state)));
    };
    let Some(post) = crate::topic_guardian::PostCtx::load(&mut conn, post_id).await? else {
        return Ok(Err(super::topics::not_found_response(state)));
    };
    // can_see_post?: an admin sees any; else the topic (deleted ones
    // included, as post_topic_including_deleted finds them) first.
    let can_see = guardian.is_admin() || {
        let topic_can_see =
            match crate::topic_guardian::TopicCtx::load(&mut conn, &settings, guardian, topic_id)
                .await?
            {
                Some(ctx) => {
                    let secure = guardian.secure_category_ids(&mut conn, &settings).await?;
                    guardian.can_see_topic(&settings, &ctx, true, &secure)?
                }
                None => false,
            };
        guardian.can_see_post(&settings, &post, topic_can_see)?
    };
    if !can_see || !guardian.in_setting_groups(&settings, "view_raw_email_allowed_groups")? {
        let mut response = super::search::invalid_access(state);
        response
            .extensions_mut()
            .insert(super::not_found::ErrorPage {
                status: StatusCode::FORBIDDEN,
                forbidden: true,
                custom_message: None,
            });
        return Ok(Err(response));
    }
    Ok(Ok(raw_email))
}

/// GET /posts/:id/raw-email(.json) (posts#raw_email): the stored raw email
/// with its decoded text and HTML parts (`Email.extract_parts`).
pub async fn raw_email(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    // check_xhr: a page load gets the app.
    if !super::session::is_xhr_or_json(&headers, uri.path()) {
        return Ok(super::session::render_empty());
    }
    let raw = match raw_email_for_post(&state, &guardian, &id).await? {
        Ok(raw) => raw,
        Err(response) => return Ok(response),
    };
    let (text, html) = crate::email::raw_preview::extract_parts(raw.as_deref(), false)?;
    Ok(Json(json!({ "raw_email": raw, "text_part": text, "html_part": html })).into_response())
}

/// `raw_email_preview`'s Content-Security-Policy: the document may show
/// its embedded images and print, and nothing else.
const RAW_EMAIL_PREVIEW_CSP: &str = "sandbox allow-modals; default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'";

/// GET /posts/:id/raw-email/preview (posts#raw_email_preview): the HTML
/// part as a standalone document (`Email::HtmlPreview`), for the viewer's
/// frame and its "Open HTML" tab, isolated by its response headers; not
/// found when the message has no HTML part.
pub async fn raw_email_preview(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let raw = match raw_email_for_post(&state, &guardian, &id).await? {
        Ok(raw) => raw,
        Err(response) => return Ok(response),
    };
    let (_, html) = crate::email::raw_preview::extract_parts(raw.as_deref(), true)?;
    let Some(html) = html.filter(|h| !h.trim().is_empty()) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    Ok((
        [
            (header::CONTENT_SECURITY_POLICY, RAW_EMAIL_PREVIEW_CSP),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_DNS_PREFETCH_CONTROL, "off"),
            // no_store, under the private, revalidating header Discourse sends.
            (
                header::CACHE_CONTROL,
                "no-store, must-revalidate, private, max-age=0",
            ),
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        ],
        html,
    )
        .into_response())
}

/// GET /p/:post_id(/:user_id) (posts#short_link): a 302 to the post's
/// URL (Post#url, /t/:slug/:topic_id/:post_number), where the topic page
/// jumps to it. A trashed post is not found (Trashable's default scope);
/// one the viewer may not see is InvalidAccess. The user id only stuffs
/// the request for IncomingLink, which this request never records.
pub async fn short_link(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    Path(params): Path<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let post_id = params
        .iter()
        .find(|(k, _)| k == "post_id")
        .map(|(_, v)| crate::ruby::to_i(v))
        .unwrap_or(0);
    let Ok(post_id) = i32::try_from(post_id) else {
        return Ok(super::topics::not_found_response(&state));
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let Some(post) = crate::topic_guardian::PostCtx::load(&mut conn, post_id).await? else {
        return Ok(super::topics::not_found_response(&state));
    };
    if post.trashed() {
        return Ok(super::topics::not_found_response(&state));
    }
    // post.topic, under Topic's default scope too.
    let topic: Option<(i32, Option<String>)> = sqlx::query_as(
        "SELECT t.id, t.slug FROM topics t JOIN posts p ON p.topic_id = t.id \
         WHERE p.id = $1 AND t.deleted_at IS NULL",
    )
    .bind(post_id)
    .fetch_optional(&mut *conn)
    .await?;
    // can_see_post?: an admin sees any; else can_see_post_topic? first.
    let can_see = if guardian.is_admin() {
        true
    } else {
        let topic_can_see = match &topic {
            Some((id, _)) => {
                match crate::topic_guardian::TopicCtx::load(&mut conn, &settings, &guardian, *id)
                    .await?
                {
                    Some(ctx) => {
                        let secure = guardian.secure_category_ids(&mut conn, &settings).await?;
                        guardian.can_see_topic(&settings, &ctx, true, &secure)?
                    }
                    None => false,
                }
            }
            None => false,
        };
        guardian.can_see_post(&settings, &post, topic_can_see)?
    };
    if !can_see {
        // InvalidAccess: a page request gets the 403 page.
        let mut response = super::search::invalid_access(&state);
        response
            .extensions_mut()
            .insert(super::not_found::ErrorPage {
                status: StatusCode::FORBIDDEN,
                forbidden: true,
                custom_message: None,
            });
        return Ok(response);
    }
    let path = match &topic {
        // Topic#slug computes one from the title when none is stored.
        Some((id, Some(slug))) if !slug.is_empty() => {
            format!("/t/{slug}/{id}/{}", post.post_number)
        }
        Some(_) => {
            return Err(Unsupported("a short link to a topic without a stored slug").into());
        }
        None => "/404".to_string(),
    };
    let base_path = state.config.globals.relative_url_root();
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost");
    Ok((
        StatusCode::FOUND,
        [(header::LOCATION, format!("http://{host}{base_path}{path}"))],
    )
        .into_response())
}

/// GET /raw/:topic_id/:post_number (posts#markdown_num): a post's raw
/// markdown as plain text, for whoever can see it; the composer reads it
/// to edit. The topic's whole markdown and a revision's are not ported.
pub async fn raw(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path((topic_id, post_number)): Path<(String, String)>,
    uri: Uri,
) -> Result<Response, AppError> {
    if uri.query().is_some_and(|q| q.contains("revision=")) {
        return Err(Unsupported("raw of a revision").into());
    }
    let (Ok(topic_id), Ok(post_number)) = (
        topic_id.parse::<i32>(),
        strip_format(&post_number).parse::<i32>(),
    ) else {
        return Ok(super::topics::not_found_response(&state));
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let post_id: Option<i32> = sqlx::query_scalar(
        "SELECT id FROM posts WHERE topic_id = $1 AND post_number = $2 AND deleted_at IS NULL",
    )
    .bind(topic_id)
    .bind(post_number)
    .fetch_optional(&mut *conn)
    .await?;
    let cook_host = Host::from_state(&state);
    let ctx = Ctx {
        host: &cook_host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let visible = match post_id {
        Some(id) => revisions::find_post(&mut conn, &ctx, &guardian, id)
            .await?
            .is_some_and(|a| a.can_see_post),
        None => false,
    };
    if !visible {
        return Ok(super::topics::not_found_response(&state));
    }
    let raw: String = sqlx::query_scalar("SELECT raw FROM posts WHERE id = $1")
        .bind(post_id)
        .fetch_one(&mut *conn)
        .await?;
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], raw).into_response())
}

/// `Post#reply_ids(guardian)`: each reply's id and level, by id. `secured`
/// is `Post.secured` over `p`. With `to_single_post`, a post that replies
/// to more than one is left out.
pub(crate) async fn reply_levels(
    conn: &mut sqlx::PgConnection,
    secured: &str,
    post_id: i32,
    topic_id: i32,
    to_single_post: bool,
) -> Result<Vec<(i32, i32)>, sqlx::Error> {
    /// `Post::MAX_REPLY_LEVEL`
    const MAX_REPLY_LEVEL: i32 = 1000;
    /// `Post::MAX_REPLY_IDS`
    const MAX_REPLY_IDS: i32 = 10_000;
    /// `Post::MAX_REPLY_EDGES`
    const MAX_REPLY_EDGES: i32 = 50_000;
    // The counts are their own branch, which keeps Postgres off a nested
    // loop over the aggregate.
    let counts = if to_single_post {
        "UNION ALL (SELECT NULL::int, r.reply_post_id, COUNT(*) FROM bounded_reachable AS reached \
           JOIN post_replies AS r ON r.reply_post_id = reached.id \
         WHERE r.post_id <> r.reply_post_id GROUP BY r.reply_post_id)"
    } else {
        ""
    };
    let rows: Vec<(Option<i32>, i32, Option<i64>)> = sqlx::query_as(&format!(
        "WITH RECURSIVE reachable(id) AS ( \
           SELECT $1::int \
           UNION \
           SELECT r.reply_post_id FROM reachable AS reached \
             JOIN post_replies AS r ON r.post_id = reached.id \
             JOIN posts AS p ON p.id = r.reply_post_id \
           WHERE r.post_id <> r.reply_post_id AND p.topic_id = $2 \
         ), bounded_reachable(id) AS MATERIALIZED (SELECT id FROM reachable LIMIT $3) \
         (SELECT r.post_id, r.reply_post_id, NULL::bigint FROM bounded_reachable AS parent \
            JOIN post_replies AS r ON r.post_id = parent.id \
            JOIN bounded_reachable AS child ON child.id = r.reply_post_id \
          WHERE r.post_id <> r.reply_post_id LIMIT $4) {counts}"
    ))
    .bind(post_id)
    .bind(topic_id)
    .bind(MAX_REPLY_IDS + 1)
    .bind(MAX_REPLY_EDGES)
    .fetch_all(&mut *conn)
    .await?;
    let mut edges: HashMap<i32, Vec<i32>> = HashMap::new();
    let mut counts: HashMap<i32, i64> = HashMap::new();
    for (parent, reply, count) in rows {
        match parent {
            Some(parent) => edges.entry(parent).or_default().push(reply),
            None => {
                counts.insert(reply, count.unwrap_or_default());
            }
        }
    }

    let mut levels: BTreeMap<i32, i32> = BTreeMap::new();
    let mut frontier = vec![post_id];
    for level in 1..=MAX_REPLY_LEVEL {
        let mut discovered = Vec::new();
        for reply in frontier.iter().filter_map(|id| edges.get(id)).flatten() {
            if let Entry::Vacant(entry) = levels.entry(*reply) {
                entry.insert(level);
                discovered.push(*reply);
            }
        }
        if discovered.is_empty() {
            break;
        }
        frontier = discovered;
    }
    if to_single_post {
        levels.retain(|id, _| counts.get(id) == Some(&1));
    }
    if levels.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<i32> = levels.keys().copied().collect();
    let seen: HashSet<i32> = sqlx::query_scalar(&format!(
        "SELECT p.id FROM posts p WHERE p.id = ANY($1) AND p.deleted_at IS NULL AND {secured}"
    ))
    .bind(&ids)
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect();
    Ok(levels
        .into_iter()
        .filter(|(id, _)| seen.contains(id))
        .collect())
}

/// The first 20 direct replies after a post number, `secured` over `p`.
pub(crate) async fn direct_reply_ids(
    conn: &mut sqlx::PgConnection,
    secured: &str,
    post_id: i32,
    after: i64,
) -> Result<Vec<i32>, sqlx::Error> {
    const MAX_POST_REPLIES: i64 = 20;
    sqlx::query_scalar(&format!(
        "SELECT p.id FROM post_replies r JOIN posts p ON p.id = r.reply_post_id \
         WHERE r.post_id = $1 AND p.deleted_at IS NULL AND p.post_number >= $2 AND {secured} \
         ORDER BY p.post_number LIMIT $3"
    ))
    .bind(post_id)
    .bind(after.saturating_add(1))
    .bind(MAX_POST_REPLIES)
    .fetch_all(conn)
    .await
}

/// GET /posts/:id/reply-ids(.json) (posts#reply_ids): `Post#reply_ids`,
/// the replies to the post and theirs up to MAX_REPLY_LEVEL deep, each
/// with its level, by id. A post that replies to more than one post is
/// left out (only_replies_to_single_post), as is one `Post.secured` hides.
pub async fn reply_ids(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let Ok(post_id) = strip_format(&id).parse::<i32>() else {
        return Ok(super::topics::not_found_response(&state));
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let cook_host = Host::from_state(&state);
    let ctx = Ctx {
        host: &cook_host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let Some(access) =
        revisions::find_post_with_deleted(&mut conn, &ctx, &guardian, post_id).await?
    else {
        return Ok(super::topics::not_found_response(&state));
    };
    let secured = guardian
        .visible_posts_clause(&mut conn, &settings, "p")
        .await?
        .unwrap_or_else(|| "TRUE".to_string());
    let replies = reply_levels(&mut conn, &secured, post_id, access.topic_id, true).await?;
    let replies: Vec<Value> = replies
        .into_iter()
        .map(|(id, level)| json!({ "id": id, "level": level }))
        .collect();
    Ok(Json(replies).into_response())
}

/// GET /posts/:post_id/replies(.json): the post's direct replies after
/// post number `?after=` (at least 1), `Post.secured`, by post number, at
/// most MAX_POST_REPLIES, as TopicViewPostsSerializer's post_stream posts.
pub async fn replies(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Response, AppError> {
    let Ok(post_id) = strip_format(&id).parse::<i32>() else {
        return Ok(super::topics::not_found_response(&state));
    };
    let query = params::parse_query(uri.query().unwrap_or_default());
    let after = params::string(&query, "after")
        .map_or(0, |s| crate::ruby::to_i(&s))
        .max(1);
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let cook_host = Host::from_state(&state);
    let ctx = Ctx {
        host: &cook_host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let Some(access) =
        revisions::find_post_with_deleted(&mut conn, &ctx, &guardian, post_id).await?
    else {
        return Ok(super::topics::not_found_response(&state));
    };
    let secured = guardian
        .visible_posts_clause(&mut conn, &settings, "p")
        .await?
        .unwrap_or_else(|| "TRUE".to_string());
    let post_ids = direct_reply_ids(&mut conn, &secured, post_id, after).await?;
    if post_ids.is_empty() {
        return Ok(Json(json!([])).into_response());
    }
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let mut view = TopicView {
        conn: &mut conn,
        settings: &settings,
        i18n: &state.i18n,
        guardian: &guardian,
        urls: &urls,
        options: Options {
            post_ids: Some(post_ids),
            include_suggested: Some(false),
            raise_access_errors: true,
            ..Default::default()
        },
        post_types: Vec::new(),
        logo_small_url: None,
    };
    let mut rendered = match view.render(access.topic_id).await {
        Ok(r) => r,
        Err(crate::topic_view::TopicViewError::NotFound) => {
            return Ok(super::topics::not_found_response(&state));
        }
        Err(crate::topic_view::TopicViewError::InvalidAccess) => {
            return Ok(super::search::invalid_access(&state));
        }
        Err(crate::topic_view::TopicViewError::NotLoggedIn) => {
            return Ok(super::login_required::not_logged_in(&state));
        }
        Err(e) => return Err(e.into()),
    };
    Ok(Json(rendered.json["post_stream"]["posts"].take()).into_response())
}

/// The path's last segment: the name a collection route (`merge_posts`)
/// is to the member routes Rails gives its other verbs to.
pub(super) fn last_segment(uri: &Uri) -> String {
    uri.path()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// GET on a collection route's path: posts#show with the name as `:id`.
pub async fn show_named(
    state: State<AppState>,
    guardian: AuthGuardian,
    uri: Uri,
) -> Result<Response, AppError> {
    let id = last_segment(&uri);
    show(state, guardian, Path(id), uri).await
}

/// PUT on another collection route's path: posts#update with the name as
/// `:id`.
pub async fn update_named(
    state: State<AppState>,
    guardian: AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let id = last_segment(&uri);
    update(state, guardian, Path(id), headers, uri, body).await
}
