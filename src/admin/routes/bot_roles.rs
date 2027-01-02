//! Admin::BotRolesController: granting, changing and revoking a bot's
//! staff roles; and BotAdminConfirmationsController, the emailed link
//! that makes a bot an admin.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method as HttpMethod, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use crate::bot_roles::{
    self, Attributes, Bot, Confirmed, Intent, Manager, Refusal, Role, confirmation,
};
use crate::params;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState};

/// SecondFactor::Actions::GrantBotAdmin
const ACTION: &str = "SecondFactor::Actions::GrantBotAdmin";
const BROWSER_REQUIRED: &str = "bot_roles.browser_required";

fn refused(state: &AppState, refusal: Refusal) -> Response {
    use crate::routes::search::{invalid_access, invalid_access_with, invalid_parameters};
    match refusal {
        Refusal::NotFound => crate::routes::topics::not_found_response(state),
        Refusal::InvalidAccess => invalid_access(state),
        Refusal::Stale | Refusal::Expired => invalid_access_with(state, "bot_roles.stale_grant"),
        Refusal::InvalidDeadline => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "errors": [state.i18n.t("bot_roles.invalid_deadline")] })),
        )
            .into_response(),
        Refusal::InvalidParameters(name) => invalid_parameters(state, name),
    }
}

/// A request past the filters: who acts, and on which bot.
struct Target {
    actor: i32,
    bot: Bot,
    role: Role,
    settings: SiteSettings,
}

/// The route's constraints, then `ensure_browser_admin` and `load_bot`.
async fn target(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    user_id: &str,
    role: &str,
) -> Result<Result<Target, Response>, AppError> {
    let not_found = || Ok(Err(crate::routes::topics::not_found_response(state)));
    // AdminConstraint, and the route's :role and :user_id.
    let role = Role::parse(role.strip_suffix(".json").unwrap_or(role));
    let digits = user_id.strip_prefix('-').unwrap_or(user_id);
    let numeric = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    let (true, true, Some(role), Some(actor)) =
        (guardian.is_admin(), numeric, role, guardian.user_id())
    else {
        return not_found();
    };
    if guardian.is_delegated() {
        return Ok(Err(crate::routes::search::invalid_access_with(
            state,
            BROWSER_REQUIRED,
        )));
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let manager = Manager::of(&mut conn, &settings, guardian).await?;
    if !manager.is_some_and(|m| m.can_manage()) {
        return Ok(Err(crate::routes::search::invalid_access(state)));
    }
    let bot = match user_id.parse::<i32>() {
        Ok(id) => Bot::find(&mut conn, id).await?,
        Err(_) => None,
    };
    let Some(bot) = bot.filter(Bot::eligible) else {
        return not_found();
    };
    Ok(Ok(Target {
        actor,
        bot,
        role,
        settings,
    }))
}

fn form_pairs(p: &Map<String, Value>) -> Vec<(String, String)> {
    p.iter()
        .filter_map(|(k, v)| params::scalar(v).map(|v| (k.clone(), v)))
        .collect()
}

/// PUT /admin/users/:user_id/bot_roles/:role(.json): a moderator role is
/// granted or changed at once; an admin's goes through the acting
/// admin's second factor, or an email to them without one.
pub async fn update(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    initiator: crate::second_factor_auth::Initiator,
    Path((user_id, role)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    use crate::second_factor_auth as auth;
    let p = params::parse(uri.query(), &headers, &body);
    if guardian.is_admin()
        && !crate::routes::session::csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "PUT")
    {
        return Ok(crate::routes::session::bad_csrf());
    }
    let t = match target(&state, &guardian, &user_id, &role).await? {
        Ok(t) => t,
        Err(r) => return Ok(r),
    };
    let get = |k: &str| p.get(k).and_then(params::scalar);
    let attributes = Attributes {
        timeframe: get("timeframe"),
        expires_at: get("expires_at"),
        return_to: get("return_to"),
        return_id: get("return_id"),
    };
    let actor = (t.actor, true);
    if t.role == Role::Moderator {
        // Intent.prepare locks on its own; the grant then checks again.
        let mut tx = state.pool.begin().await?;
        let prepared = Intent::prepare(
            &mut tx,
            &state,
            &t.settings,
            t.bot.id,
            t.role,
            actor,
            &attributes,
        )
        .await?;
        let intent = match prepared {
            Ok(intent) => intent,
            Err(refusal) => return Ok(refused(&state, refusal)),
        };
        tx.commit().await?;
        let mut tx = state.pool.begin().await?;
        return Ok(
            match bot_roles::grant(&mut tx, &state, &t.settings, &intent, actor, None).await? {
                Ok(_) => {
                    tx.commit().await?;
                    Json(json!({ "success": "OK" })).into_response()
                }
                Err(refusal) => refused(&state, refusal),
            },
        );
    }

    // run_second_factor!(GrantBotAdmin)
    let mut session = crate::session::forum::load_forum_session(&state, &headers);
    let session_id = session.server_session_id();
    let action = auth::Action {
        name: ACTION,
        scope: json!(format!("bot:{}:admin", t.bot.id)),
    };
    let mut tx = state.pool.begin().await?;
    let nonce = get("second_factor_nonce").filter(|n| !crate::ruby::is_blank(n));
    let response = if let Some(nonce) = nonce {
        // The challenge is spent whether or not the grant goes through.
        let completed =
            auth::complete(&mut tx, &session_id, &nonce, initiator, action, t.actor).await?;
        tx.commit().await?;
        tx = state.pool.begin().await?;
        match completed {
            Err(bad) => bad.response(&state.i18n),
            Ok(callback) => {
                let intent = Intent::from_json(&callback)?;
                let token = callback
                    .get("confirmation_token")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let confirmed = Confirmed {
                    method: confirmation::Method::TwoFactor,
                    token,
                };
                match bot_roles::grant(
                    &mut tx,
                    &state,
                    &t.settings,
                    &intent,
                    actor,
                    Some(confirmed),
                )
                .await?
                {
                    Ok(bot) => {
                        let path = bot_roles::return_path(
                            &mut tx,
                            &state,
                            &t.settings,
                            &intent,
                            &bot,
                            true,
                        )
                        .await?;
                        tx.commit().await?;
                        Json(json!({
                            "success": "OK",
                            "email_confirmation_required": false,
                            "redirect_url": path,
                        }))
                        .into_response()
                    }
                    Err(refusal) => refused(&state, refusal),
                }
            }
        }
    } else {
        let two_factor = auth::any_method(&mut tx, &t.settings, t.actor).await?;
        let method = if two_factor {
            confirmation::Method::TwoFactor
        } else {
            confirmation::Method::Email
        };
        let published = confirmation::publish(
            &mut tx,
            &state,
            &t.settings,
            &t.bot,
            actor,
            &attributes,
            method,
        )
        .await?;
        match published {
            Err(refusal) => refused(&state, refusal),
            Ok(_) if !two_factor => {
                tx.commit().await?;
                Json(json!({
                    "success": "OK",
                    "email_confirmation_required": true,
                    "redirect_url": null,
                }))
                .into_response()
            }
            Ok((intent, token)) => {
                let label = bot_roles::timeframe_label(
                    &state.i18n,
                    &intent.timeframe,
                    intent.expires_at.as_deref(),
                );
                let mut callback = intent.to_json();
                callback.insert("confirmation_token".into(), json!(token));
                let nonce = auth::start(
                    &mut tx,
                    &session_id,
                    initiator,
                    action,
                    auth::Required {
                        callback_method: "PUT",
                        callback_path: uri.path(),
                        callback_params: Value::Object(callback),
                        target_user_id: t.actor,
                        description: state.i18n.t_with(
                            "second_factor_auth.actions.grant_bot_admin.description",
                            &[("username", &t.bot.username), ("timeframe", &label)],
                        ),
                        redirect_url: Some(intent.redirect_url),
                    },
                )
                .await?;
                tx.commit().await?;
                // rescue_from SecondFactorRequired: always JSON here.
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "second_factor_challenge_nonce": nonce })),
                )
                    .into_response()
            }
        }
    };
    let cookie = session.set_cookie(&state, &t.settings)?;
    crate::routes::accounts::with_session_cookie(response, cookie)
}

/// DELETE /admin/users/:user_id/bot_roles/:role(.json)
pub async fn destroy(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path((user_id, role)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let p = params::parse(uri.query(), &headers, &body);
    if guardian.is_admin()
        && !crate::routes::session::csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "DELETE")
    {
        return Ok(crate::routes::session::bad_csrf());
    }
    let t = match target(&state, &guardian, &user_id, &role).await? {
        Ok(t) => t,
        Err(r) => return Ok(r),
    };
    let mut tx = state.pool.begin().await?;
    let done = bot_roles::revoke(
        &mut tx,
        &state,
        &t.settings,
        t.bot.id,
        t.role,
        (t.actor, true),
        None,
    )
    .await?;
    Ok(match done {
        Ok(()) => {
            tx.commit().await?;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(refusal) => refused(&state, refusal),
    })
}

/// GET|POST /u/confirm-bot-admin/:token
pub async fn confirm(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(token): Path<String>,
    method: HttpMethod,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let post = method == HttpMethod::POST;
    let (token, json_format) = match token.strip_suffix(".json") {
        Some(t) => (t, true),
        None => (
            token.as_str(),
            headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|a| a.contains("application/json")),
        ),
    };
    if token.len() != 32
        || !token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Ok(crate::routes::topics::not_found_response(&state));
    }
    let p = params::parse(uri.query(), &headers, &body);
    if post
        && !crate::routes::session::csrf_ok(&state, &headers, &form_pairs(&p), uri.path(), "POST")
    {
        return Ok(crate::routes::session::bad_csrf());
    }
    if !bot_roles::browser(&guardian) || headers.contains_key("x-shared-session-key") {
        return Ok(crate::routes::search::invalid_access_with(
            &state,
            BROWSER_REQUIRED,
        ));
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let page = match confirmation::find(&mut conn, token).await? {
        None => Err(Refusal::Expired),
        Some((c, _)) if guardian.user_id().is_some_and(|id| id != c.actor_id) => {
            Err(Refusal::InvalidAccess)
        }
        Some((c, bot)) => match c.ensure_current(&mut conn, &settings, &bot).await? {
            Err(refusal) => Err(refusal),
            Ok(()) => c.role_deadline().map(|deadline| (c, bot, deadline)),
        },
    };
    let page = match page {
        Ok((c, bot, deadline)) if post => {
            let mut tx = state.pool.begin().await?;
            let confirmed = Confirmed {
                method: confirmation::Method::Email,
                token: &c.token,
            };
            let done = bot_roles::grant(
                &mut tx,
                &state,
                &settings,
                &c.intent,
                (c.actor_id, true),
                Some(confirmed),
            )
            .await?;
            match done {
                Ok(_) => {
                    tx.commit().await?;
                    Ok((c, bot, deadline))
                }
                Err(refusal) => Err(refusal),
            }
        }
        page => page,
    };
    let i18n = &state.i18n;
    let t = |key: &str| {
        i18n.t(&format!("bot_roles.confirm.{key}"))
            .unwrap_or_default()
            .to_string()
    };
    let esc = |s: &str| html_escape::encode_quoted_attribute(s).into_owned();
    let mut html = format!(
        "<div id=\"simple-container\" class=\"simple-page confirm-admin\">\n  <h1>{}</h1>\n",
        esc(&t("title"))
    );
    let mut vs = crate::routes::session::viewer_state(&state, &headers, &settings, &guardian)?;
    let expired = match page {
        Err(Refusal::InvalidAccess) => {
            return Ok(crate::routes::search::invalid_access(&state));
        }
        Err(_) => {
            if json_format {
                return Ok(
                    (StatusCode::GONE, Json(json!({ "errors": [t("expired")] }))).into_response(),
                );
            }
            html.push_str(&format!("    <p>{}</p>\n", esc(&t("expired"))));
            true
        }
        Ok((c, bot, deadline)) => {
            let path =
                bot_roles::return_path(&mut conn, &state, &settings, &c.intent, &bot, true).await?;
            if json_format {
                return Ok(Json(json!({ "success": "OK", "redirect_url": path })).into_response());
            }
            if post {
                html.push_str(&format!(
                    "    <p>{}</p>\n    <div class=\"simple-page__actions\">\n      <a class=\"btn btn-primary\" href=\"{}\">{}</a>\n    </div>\n",
                    esc(&i18n
                        .t_with("bot_roles.confirm.complete", &[("username", &bot.username)])
                        .unwrap_or_default()),
                    esc(&path),
                    esc(&t("return")),
                ));
            } else {
                let label = bot_roles::timeframe_label(
                    i18n,
                    &c.intent.timeframe,
                    c.intent.expires_at.as_deref(),
                );
                html.push_str(&format!(
                    "    <p>{}</p>\n",
                    esc(&i18n
                        .t_with(
                            "bot_roles.confirm.description",
                            &[("username", &bot.username), ("timeframe", &label)]
                        )
                        .unwrap_or_default())
                ));
                if let Some(end) = deadline.filter(|_| c.intent.timeframe != "custom") {
                    html.push_str(&format!(
                        "      <p>{}</p>\n",
                        esc(&i18n
                            .t_with(
                                "bot_roles.confirm.ends",
                                &[("date", &bot_roles::format_deadline(end))]
                            )
                            .unwrap_or_default())
                    ));
                }
                // The form's token: the viewer's, else an anonymous session's.
                let csrf = match &vs.viewer {
                    Some(viewer) => viewer.csrf_token.clone(),
                    None => {
                        let (csrf, set_cookie) =
                            crate::routes::session::anonymous_csrf(&state, &headers, &settings)?;
                        vs.set_cookie = set_cookie;
                        csrf
                    }
                };
                let grant = esc(&t("grant"));
                html.push_str(&format!(
                    "    <form action=\"{}/u/confirm-bot-admin/{token}\" accept-charset=\"UTF-8\" method=\"post\"><input type=\"hidden\" name=\"authenticity_token\" value=\"{}\" />\n      <div class=\"simple-page__actions\">\n        <input type=\"submit\" name=\"commit\" value=\"{grant}\" class=\"btn btn-primary\" data-disable-with=\"{grant}\" />\n        <a class=\"btn btn-default\" href=\"{}\">{}</a>\n      </div>\n</form>",
                    state.config.globals.relative_url_root(),
                    esc(&csrf),
                    esc(&path),
                    esc(&t("cancel")),
                ));
            }
            false
        }
    };
    html.push_str("</div>\n");
    let mut response =
        crate::routes::email::render_page(&state, &mut conn, &settings, &uri, &guardian, html, vs)
            .await?;
    if expired {
        *response.status_mut() = StatusCode::GONE;
    }
    // add_noindex_header
    response.headers_mut().insert(
        header::HeaderName::from_static("x-robots-tag"),
        header::HeaderValue::from_static("noindex"),
    );
    Ok(response)
}
