//! UsersController#pick_avatar, #select_avatar and #destroy_user_image
//! (app/controllers/users_controller.rb): the avatar selector's save, a
//! selectable avatar picked, and a profile or card background removed.

use axum::Json;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::session::{bad_csrf, csrf_ok};
use crate::guardian::Guardian;
use crate::params;
use crate::site_settings::SiteSettings;
use crate::url::Urls;
use crate::user_avatar::ensure_user_avatar;
use crate::user_updater::{self, Target};
use crate::{AppError, AppState};

/// `AVATAR_TYPES_WITH_UPLOAD`
const AVATAR_TYPES_WITH_UPLOAD: [&str; 4] = ["uploaded", "custom", "gravatar", "current"];

fn form_pairs(map: &Map<String, Value>) -> Vec<(String, String)> {
    map.iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect()
}

fn failed() -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "failed": "FAILED" })),
    )
        .into_response()
}

fn success() -> Response {
    Json(json!({ "success": "OK" })).into_response()
}

/// What every action starts with: the CSRF check, a session, the user
/// (fetch_user_from_params) and `guardian.ensure_can_edit!(user)`.
enum Start {
    Respond(Response),
    Go {
        params: Map<String, Value>,
        user: Target,
    },
}

/// The request an action was routed with.
struct Incoming<'a> {
    headers: &'a HeaderMap,
    uri: &'a Uri,
    body: &'a Bytes,
    method: &'a str,
}

async fn start(
    state: &AppState,
    conn: &mut PgConnection,
    guardian: &Guardian,
    username: &str,
    request: Incoming<'_>,
) -> Result<Start, AppError> {
    let Incoming {
        headers,
        uri,
        body,
        method,
    } = request;
    let p = params::parse(uri.query(), headers, body);
    if !csrf_ok(state, headers, &form_pairs(&p), uri.path(), method) {
        return Ok(Start::Respond(bad_csrf()));
    }
    if guardian.is_anonymous() {
        return Ok(Start::Respond(super::login_required::not_logged_in(state)));
    }
    let Some(user) = user_updater::find_target(&mut *conn, guardian, username).await? else {
        return Ok(Start::Respond(super::topics::not_found_response(state)));
    };
    if !user_updater::can_edit_user(guardian, &user) {
        return Ok(Start::Respond(super::search::invalid_access(state)));
    }
    Ok(Start::Go { params: p, user })
}

/// `user.in_any_groups?(group_ids)` for a user other than the viewer.
pub(crate) async fn user_in_any_groups(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    user_id: i32,
    group_ids: &[i64],
) -> Result<bool, AppError> {
    let granular = settings
        .get("granular_anonymous_and_logged_in_groups_permissions")?
        .truthy();
    if (!granular && group_ids.contains(&0)) || group_ids.contains(&5) {
        return Ok(true);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM group_users WHERE user_id = $1 AND group_id::bigint = ANY($2))",
    )
    .bind(user_id)
    .bind(group_ids)
    .fetch_one(conn)
    .await?)
}

/// `SiteSetting.use_site_small_logo_as_system_avatar = false`, when the
/// system user picks an avatar.
async fn stop_logo_as_system_avatar(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
) -> Result<(), AppError> {
    crate::site_setting_update::set(
        conn,
        &state.bus,
        settings,
        &state.site_setting_defs,
        &state.i18n,
        "use_site_small_logo_as_system_avatar",
        &json!(false),
    )
    .await?
    .map_err(|message| AppError::from(std::io::Error::other(message)))?;
    Ok(())
}

/// PUT /u/:username/preferences/avatar/pick
pub async fn pick(
    state: AppState,
    guardian: Guardian,
    username: String,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let mut tx = state.pool.begin().await?;
    let (p, user) = match start(
        &state,
        &mut tx,
        &guardian,
        &username,
        Incoming {
            headers: &headers,
            uri: &uri,
            body: &body,
            method: "PUT",
        },
    )
    .await?
    {
        Start::Respond(r) => return Ok(r),
        Start::Go { params, user } => (params, user),
    };
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    let kind = params::string(&p, "type")
        .filter(|t| !crate::ruby::is_blank(t))
        .unwrap_or_else(|| "system".into());
    if !can_pick_avatar_source(&mut tx, &settings, &user, &kind).await? {
        return Ok(failed());
    }
    match kind.as_str() {
        "associated_account" => {
            // user.user_avatar&.pick_associated_account(params[:associated_account_id])
            let has_avatar: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM user_avatars WHERE user_id = $1)")
                    .bind(user.id)
                    .fetch_one(&mut *tx)
                    .await?;
            let raw = params::string(&p, "associated_account_id").unwrap_or_default();
            let account_id = crate::ruby::to_i(&raw);
            if !has_avatar
                || !crate::user_avatar::pick_associated_account(
                    &mut tx, &state, &settings, &user, account_id,
                )
                .await?
            {
                return Ok(failed());
            }
        }
        "system" => {
            crate::user_avatar::pick_for_user(&mut tx, &state, &settings, &user, None, "current")
                .await?
        }
        k => {
            let raw = params::string(&p, "upload_id").unwrap_or_default();
            let id = i32::try_from(crate::ruby::to_i(&raw)).unwrap_or(0);
            if k == "current" {
                let current: Option<i32> =
                    sqlx::query_scalar("SELECT uploaded_avatar_id FROM users WHERE id = $1")
                        .bind(user.id)
                        .fetch_one(&mut *tx)
                        .await?;
                if current != Some(id) {
                    return Ok(failed());
                }
            }
            let upload: Option<PickedUpload> = sqlx::query_as(
                "SELECT id, user_id, secure, access_control_post_id FROM uploads WHERE id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(upload) = upload else {
                let message = state.i18n.t("avatar.missing").unwrap_or_default();
                return Ok((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "errors": [message] })),
                )
                    .into_response());
            };
            if !can_pick_avatar(&mut tx, &settings, &guardian, user.id, &upload).await? {
                return Ok(super::search::invalid_access(&state));
            }
            crate::user_avatar::pick_for_user(&mut tx, &state, &settings, &user, Some(id), k)
                .await?;
        }
    }
    if user.id == crate::avatar::SYSTEM_USER_ID {
        stop_logo_as_system_avatar(&mut tx, &state, &settings).await?;
    }
    tx.commit().await?;
    Ok(success())
}

/// `guardian.can_pick_avatar_source?(user, type)` (Discourse
/// 2b6dd368623), past `can_edit?`: none while a login provider owns
/// avatars; the system avatar always; an upload (a gravatar only when
/// gravatars are on) for the system user or uploaded_avatars_allowed_groups;
/// a connected account's for those groups as selectable_avatars_mode lets.
async fn can_pick_avatar_source(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    user: &Target,
    kind: &str,
) -> Result<bool, AppError> {
    if settings.get("auth_overrides_avatar")?.truthy()
        || settings.get("discourse_connect_overrides_avatar")?.truthy()
    {
        return Ok(false);
    }
    let allowed = settings.group_ids("uploaded_avatars_allowed_groups")?;
    match kind {
        "system" => return Ok(true),
        k if AVATAR_TYPES_WITH_UPLOAD.contains(&k) => {
            if k == "gravatar" && !settings.get("gravatar_enabled")?.truthy() {
                return Ok(false);
            }
            if user.id == crate::avatar::SYSTEM_USER_ID {
                return Ok(true);
            }
            return user_in_any_groups(conn, settings, user.id, &allowed).await;
        }
        "associated_account" => {
            if !user_in_any_groups(conn, settings, user.id, &allowed).await? {
                return Ok(false);
            }
        }
        _ => return Ok(false),
    }
    let staff = user.admin || user.moderator;
    let mode = settings.get("selectable_avatars_mode")?.to_s();
    Ok(match mode.as_str() {
        "no_one" => false,
        "staff" => staff,
        m => match m.strip_prefix("tl").and_then(|n| n.parse::<i32>().ok()) {
            Some(level) if m.len() == 3 && (1..=4).contains(&level) => {
                staff || user.trust_level >= level
            }
            _ => true,
        },
    })
}

#[derive(sqlx::FromRow)]
struct PickedUpload {
    id: i32,
    user_id: Option<i32>,
    secure: bool,
    access_control_post_id: Option<i64>,
}

/// `guardian.can_pick_avatar?(user_avatar, upload)`: an avatar is public,
/// so what the member uploaded elsewhere is for staff to pick only if they
/// can see it (`can_see_upload?`).
async fn can_pick_avatar(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    user_id: i32,
    upload: &PickedUpload,
) -> Result<bool, AppError> {
    if guardian.is_admin() {
        return Ok(true);
    }
    let contains: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM user_avatars WHERE user_id = $1 \
         AND (gravatar_upload_id = $2 OR custom_upload_id = $2)) \
         OR EXISTS (SELECT 1 FROM users WHERE id = $1 AND uploaded_avatar_id = $2)",
    )
    .bind(user_id)
    .bind(upload.id)
    .fetch_one(&mut *conn)
    .await?;
    let me = guardian.user_id();
    if contains || (upload.user_id.is_some() && upload.user_id == me) {
        return Ok(true);
    }
    if upload.user_id == Some(user_id) {
        let visible = match upload.access_control_post_id {
            None => !upload.secure,
            Some(post_id) => {
                let post_id = i32::try_from(post_id).unwrap_or(0);
                crate::composer::messages::can_see_post(&mut *conn, settings, guardian, post_id)
                    .await?
            }
        };
        if visible {
            return Ok(true);
        }
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM user_uploads WHERE upload_id = $1 AND user_id = $2)",
    )
    .bind(upload.id)
    .bind(me.unwrap_or(0))
    .fetch_one(conn)
    .await?)
}

/// PUT /u/:username/preferences/avatar/select: one of selectable_avatars.
pub async fn select(
    state: AppState,
    guardian: Guardian,
    username: String,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let mut tx = state.pool.begin().await?;
    let (p, user) = match start(
        &state,
        &mut tx,
        &guardian,
        &username,
        Incoming {
            headers: &headers,
            uri: &uri,
            body: &body,
            method: "PUT",
        },
    )
    .await?
    {
        Start::Respond(r) => return Ok(r),
        Start::Go { params, user } => (params, user),
    };
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    // guardian.can_edit_avatar?(user) (Discourse 2b6dd368623)
    if settings.get("auth_overrides_avatar")?.truthy()
        || settings.get("discourse_connect_overrides_avatar")?.truthy()
    {
        return Ok(failed());
    }
    let Some(url) = params::string(&p, "url").filter(|u| !crate::ruby::is_blank(u)) else {
        return Ok(failed());
    };
    if settings.get("selectable_avatars_mode")?.to_s() == "disabled" {
        return Ok(failed());
    }
    let selectable: Vec<i64> = settings
        .get("selectable_avatars")?
        .to_s()
        .split('|')
        .map(crate::ruby::to_i)
        .filter(|id| *id != 0)
        .collect();
    if selectable.is_empty() {
        return Ok(failed());
    }
    let Some((upload_id, _)) = crate::upload_references::get_from_url(&mut tx, &url).await? else {
        return Ok(failed());
    };
    // SiteSetting.selectable_avatars: the uploads that still exist.
    if !selectable.contains(&i64::from(upload_id)) {
        return Ok(failed());
    }
    let is_system = user.id == crate::avatar::SYSTEM_USER_ID;
    if is_system {
        stop_logo_as_system_avatar(&mut tx, &state, &settings).await?;
    }
    // user.pick_avatar!(upload.id): the avatar row keeps no custom upload
    // of it (Discourse 2b6dd368623).
    crate::user_avatar::pick_for_user(
        &mut tx,
        &state,
        &settings,
        &user,
        Some(upload_id),
        "current",
    )
    .await?;
    // user.avatar_template, read after the setting changed.
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let template = crate::avatar::template_for(&mut tx, &urls, user.id)
        .await?
        .unwrap_or_default();
    // user.custom_avatar_template: the avatar row's custom upload's.
    let custom: Option<i32> =
        sqlx::query_scalar("SELECT custom_upload_id FROM user_avatars WHERE user_id = $1")
            .bind(user.id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let custom_template = match custom {
        Some(id) => Some(
            crate::avatar::class_avatar_template(&urls, &user.username, Some(id))
                .map_err(crate::avatar::AvatarError::into_app)?,
        ),
        None => None,
    };
    tx.commit().await?;
    Ok(Json(json!({
        "avatar_template": template,
        "custom_avatar_template": custom_template,
        "uploaded_avatar_id": upload_id,
    }))
    .into_response())
}

/// DELETE /u/:username/preferences/user_image: a profile or card
/// background removed (UserProfile#clear_profile_background and
/// #clear_card_background).
pub async fn destroy_user_image(
    state: AppState,
    guardian: Guardian,
    username: String,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let mut tx = state.pool.begin().await?;
    let (p, user) = match start(
        &state,
        &mut tx,
        &guardian,
        &username,
        Incoming {
            headers: &headers,
            uri: &uri,
            body: &body,
            method: "DELETE",
        },
    )
    .await?
    {
        Start::Respond(r) => return Ok(r),
        Start::Go { params, user } => (params, user),
    };
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    let Some(kind) = params::string(&p, "type").filter(|t| !crate::ruby::is_blank(t)) else {
        return Ok(super::accounts::param_missing("type"));
    };
    let column = match kind.as_str() {
        "profile_background" => "profile_background_upload_id",
        "card_background" => "card_background_upload_id",
        _ => return Ok(super::search::invalid_parameters(&state, "type")),
    };
    let (profile, card): (Option<i32>, Option<i32>) = sqlx::query_as(&format!(
        "UPDATE user_profiles SET {column} = NULL WHERE user_id = $1 \
         RETURNING profile_background_upload_id, card_background_upload_id"
    ))
    .bind(user.id)
    .fetch_one(&mut *tx)
    .await?;
    // after_save :trigger_badges, then the backgrounds' references.
    crate::badge_granter::queue_user_change(&mut tx, &settings, user.id).await?;
    let ids: Vec<i64> = [profile, card]
        .into_iter()
        .flatten()
        .map(i64::from)
        .collect();
    crate::upload_references::ensure_exist_many(&mut tx, "UserProfile", user.id.into(), &ids)
        .await?;
    tx.commit().await?;
    Ok(success())
}

/// POST /user_avatar/:username/refresh_gravatar(.json)
/// (UserAvatarsController#refresh_gravatar): the gravatar fetched again,
/// its upload id and template answered (nulls when there is none).
pub async fn refresh_gravatar(
    axum::extract::State(state): axum::extract::State<AppState>,
    crate::session::current::AuthGuardian(guardian): crate::session::current::AuthGuardian,
    axum::extract::Path(username): axum::extract::Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if !csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST") {
        return Ok(bad_csrf());
    }
    let username = username.strip_suffix(".json").unwrap_or(&username);
    let mut conn = state.pool.acquire().await?;
    let user: Option<(i32, String)> =
        sqlx::query_as("SELECT id, username FROM users WHERE username_lower = $1")
            .bind(username.to_lowercase())
            .fetch_optional(&mut *conn)
            .await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    // guardian.ensure_can_edit_avatar!(user) (Discourse 2b6dd368623),
    // before the user is known to exist.
    let Some((user_id, username)) =
        user.filter(|(id, _)| guardian.is_me(*id) || guardian.is_staff())
    else {
        return Ok(super::search::invalid_access(&state));
    };
    if settings.get("auth_overrides_avatar")?.truthy()
        || settings.get("discourse_connect_overrides_avatar")?.truthy()
    {
        return Ok(super::search::invalid_access(&state));
    }
    ensure_user_avatar(&mut conn, user_id).await?;
    let avatar_id: i32 = sqlx::query_scalar("SELECT id FROM user_avatars WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await?;
    crate::user_avatar::update_gravatar(&state, &mut conn, &settings, avatar_id, false).await?;
    let gravatar: Option<i32> =
        sqlx::query_scalar("SELECT gravatar_upload_id FROM user_avatars WHERE id = $1")
            .bind(avatar_id)
            .fetch_one(&mut *conn)
            .await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    Ok(Json(match gravatar {
        Some(id) => json!({
            "gravatar_upload_id": id,
            "gravatar_avatar_template": crate::avatar::class_avatar_template(&urls, &username, Some(id))
                .map_err(crate::avatar::AvatarError::into_app)?,
        }),
        None => json!({ "gravatar_upload_id": null, "gravatar_avatar_template": null }),
    })
    .into_response())
}
