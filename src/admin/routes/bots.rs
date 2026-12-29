//! Admin::UsersController's bot actions: `new_bot` (GET
//! /admin/users/bots/new, StaffConstraint then ensure_admin) and
//! `create_bot` (POST /admin/users/bots, AdminConstraint) running
//! User::CreateBot: its contract, BotUser's reserved id, the account and its
//! audit log (with `interactive_bot`, d51d71902f6), and an optional
//! API key for the bot.

use axum::Json;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported};

/// `TrustLevel.valid_range`
const TRUST_LEVELS: std::ops::RangeInclusive<i64> = 0..=4;
/// `ApiKey.scope_modes`
const SCOPE_MODES: [&str; 3] = ["global", "read_only", "granular"];

async fn settings(state: &AppState, conn: &mut PgConnection) -> Result<SiteSettings, AppError> {
    Ok(SiteSettings::load(conn, &state.site_setting_defs, &state.config.globals).await?)
}

/// GET /admin/users/bots/new(.json): the form's defaults for an admin;
/// a moderator gets InvalidAccess, anyone else not found. The page itself
/// renders `default/empty` for Ember's form.
pub(crate) async fn new_bot(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<Response, AppError> {
    if let Some(mut r) = super::config_branding::admin_only(state, guardian) {
        // skip_before_action :check_xhr: a moderator's page load is the
        // forbidden page itself, not the app.
        if r.status() == StatusCode::FORBIDDEN {
            r.extensions_mut()
                .insert(crate::routes::not_found::ErrorPage {
                    status: StatusCode::FORBIDDEN,
                    forbidden: true,
                    custom_message: None,
                });
        }
        return Ok(r);
    }
    if !super::pages::wants_json(uri, headers) {
        return Err(Unsupported("the new bot page (Ember's form)").into());
    }
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    Ok(Json(json!({
        "default_trust_level": s.get("default_trust_level")?.to_i(),
        "name_required": s.get("full_name_requirement")?.to_s() == "required_at_signup",
    }))
    .into_response())
}

/// A permitted scalar (`permit` drops hashes and arrays).
fn scalar(v: &Value) -> bool {
    matches!(
        v,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
    )
}

/// `ActiveModel::Type::String#cast`: true and false as "t" and "f".
fn cast_string(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { "t" } else { "f" }.to_string()),
        other => crate::params::scalar(other),
    }
}

/// `ActiveSupportTypeExtensions::Boolean#cast`, strict: nil for what is
/// neither one of the true values nor of the false ones.
fn cast_strict_boolean(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_i64() {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ => None,
        },
        Value::String(s) => match s.as_str() {
            "1" | "t" | "T" | "true" | "TRUE" | "on" | "ON" => Some(true),
            "0" | "f" | "F" | "false" | "FALSE" | "off" | "OFF" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// `ActiveModel::Type::Integer#cast`: true is 1, false 0, a blank string
/// nil, anything else `to_i`.
fn cast_integer(v: &Value) -> Option<i64> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) if crate::ruby::is_blank(s) => None,
        Value::String(s) => Some(crate::ruby::to_i(s)),
        _ => None,
    }
}

/// `ActiveSupportTypeExtensions::Array#cast` of the key's scopes, as
/// `ApiKeyScope.build_from_params` then wraps them: a string split on
/// commas, a single value wrapped, numeric strings made integers.
fn cast_scopes(v: Option<&Value>) -> Vec<Value> {
    let numeric = |v: &Value| match v {
        Value::String(s) => crate::ruby::integer(s).map_or_else(|| v.clone(), |n| json!(n)),
        other => other.clone(),
    };
    match v {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().map(numeric).collect(),
        Some(Value::String(s)) => s.split(',').map(|piece| numeric(&json!(piece))).collect(),
        Some(other) => vec![other.clone()],
    }
}

/// The contract's errors as full messages: `Attribute message`, nested
/// attributes humanized with their parent (`Api key scope mode`).
fn message(state: &AppState, attribute: &str, key: &str, count: Option<i64>) -> String {
    let text = match count {
        Some(n) => state
            .i18n
            .t_count(key, n, &[("count", &n.to_string())])
            .unwrap_or_default(),
        None => state.i18n.t(key).unwrap_or(key).to_string(),
    };
    format!("{} {text}", crate::signup::humanize(attribute))
}

/// What the request asks for, past the contract.
pub(crate) struct Contract {
    name: Option<String>,
    username: String,
    trust_level: i32,
    /// `attribute :interactive_bot, :boolean, default: false, strict: true`
    interactive_bot: bool,
    api_key: Option<KeyContract>,
}

struct KeyContract {
    description: Option<String>,
    scope_mode: String,
    scopes: Vec<Value>,
}

/// User::CreateBot's params contract: Err holds its full messages.
pub(crate) fn contract(
    state: &AppState,
    s: &SiteSettings,
    bot: &Map<String, Value>,
    key: Option<&Map<String, Value>>,
) -> Result<Result<Contract, Vec<String>>, AppError> {
    let name = cast_string(bot.get("name"));
    let username = cast_string(bot.get("username"));
    // `default: -> { SiteSetting.default_trust_level }` only when not given.
    let trust_level = match bot.get("trust_level") {
        None => Some(s.get("default_trust_level")?.to_i()),
        Some(v) => cast_integer(v),
    };
    let mut errors = Vec::new();
    if s.get("full_name_requirement")?.to_s() == "required_at_signup"
        && name.as_deref().is_none_or(crate::ruby::is_blank)
    {
        errors.push(message(state, "name", "errors.messages.blank", None));
    }
    if username.as_deref().is_none_or(crate::ruby::is_blank) {
        errors.push(message(state, "username", "errors.messages.blank", None));
    }
    if !trust_level.is_some_and(|t| TRUST_LEVELS.contains(&t)) {
        errors.push(message(
            state,
            "trust_level",
            "errors.messages.inclusion",
            None,
        ));
    }
    let interactive_bot = match bot.get("interactive_bot") {
        None => Some(false),
        Some(v) => cast_strict_boolean(v),
    };
    if interactive_bot.is_none() {
        errors.push(message(
            state,
            "interactive_bot",
            "errors.messages.inclusion",
            None,
        ));
    }
    let api_key = key.map(|k| KeyContract {
        description: cast_string(k.get("description")),
        scope_mode: cast_string(k.get("scope_mode")).unwrap_or_default(),
        scopes: cast_scopes(k.get("scopes")),
    });
    if let Some(k) = &api_key {
        if k.description
            .as_deref()
            .is_some_and(|d| d.chars().count() > 255)
        {
            errors.push(message(
                state,
                "api_key_description",
                "errors.messages.too_long",
                Some(255),
            ));
        }
        if !SCOPE_MODES.contains(&k.scope_mode.as_str()) {
            errors.push(message(
                state,
                "api_key_scope_mode",
                "errors.messages.inclusion",
                None,
            ));
        }
    }
    if !errors.is_empty() {
        return Ok(Err(errors));
    }
    Ok(Ok(Contract {
        name,
        username: username.unwrap_or_default(),
        trust_level: trust_level.unwrap_or_default() as i32,
        interactive_bot: interactive_bot.unwrap_or_default(),
        api_key,
    }))
}

/// `BotUser.new("core").next_id`, committed before the creation's
/// transaction.
pub(crate) async fn reserve_bot_id(pool: &sqlx::PgPool) -> Result<i32, AppError> {
    let mut tx = pool.begin().await?;
    let id = crate::bot_user::next_id(&mut tx, "core").await?;
    tx.commit().await?;
    Ok(id)
}

/// `User.create`'s validations for the bot (enforce_username_restrictions,
/// no password, the email skipped): the username's format, then reserved
/// names and route clashes, then uniqueness among users and groups; the
/// name's length. Full messages.
async fn user_errors(
    conn: &mut PgConnection,
    state: &AppState,
    s: &SiteSettings,
    c: &Contract,
) -> Result<Vec<String>, AppError> {
    let mut errors: Vec<(&str, String)> = Vec::new();
    if let Some(e) =
        crate::signup::username_format_error(&mut *conn, s, &state.i18n, &c.username, false).await?
    {
        errors.push(("username", e));
    } else {
        if crate::signup::reserved_username(s, &c.username)? {
            errors.push((
                "username",
                state
                    .i18n
                    .t("login.reserved_username")
                    .unwrap_or_default()
                    .to_string(),
            ));
        }
        let lower = crate::accounts::normalize_username(&c.username)?;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM users WHERE username_lower = $1) \
             OR EXISTS (SELECT 1 FROM groups WHERE lower(name) = $1)",
        )
        .bind(&lower)
        .fetch_one(&mut *conn)
        .await?;
        if exists {
            errors.push((
                "username",
                state
                    .i18n
                    .t("user.username.unique")
                    .unwrap_or_default()
                    .to_string(),
            ));
        }
    }
    // `if: :will_save_change_to_name?`: a nil name is no change.
    if c.name.as_deref().is_some_and(|n| n.chars().count() > 255) {
        errors.push((
            "name",
            state
                .i18n
                .t_count("errors.messages.too_long", 255, &[("count", "255")])
                .unwrap_or_default(),
        ));
    }
    Ok(errors
        .into_iter()
        .map(|(attr, m)| {
            let label = state
                .i18n
                .t(&format!("activerecord.attributes.user.{attr}"))
                .map(str::to_string)
                .unwrap_or_else(|| crate::signup::humanize(attr));
            format!("{label} {m}")
        })
        .collect())
}

/// `render_json_error(obj)`: 422 with the messages.
pub(crate) fn json_errors(errors: Vec<String>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "errors": errors })),
    )
        .into_response()
}

/// `User::CreateBot.rate_limit!`: the response over the limit.
pub(crate) async fn rate_limited(
    state: &AppState,
    actor: i32,
) -> Result<Option<Response>, AppError> {
    let limiter = crate::rate_limiter::RateLimiter::new(
        Some(crate::rate_limiter::LimitUser {
            id: actor,
            staff: true,
        }),
        "create-bot",
        10,
        60,
    )
    .apply_limit_to_staff();
    Ok(limiter
        .performed(&state.pool, state.config.rate_limits)
        .await?
        .err()
        .map(|limit| limit.into_response(&state.i18n)))
}

/// `policy :site_not_archived` (can_create_bot is the admin check).
pub(crate) fn archived(state: &AppState, s: &SiteSettings) -> Result<Option<Response>, AppError> {
    if !s.get("site_archived")?.truthy() {
        return Ok(None);
    }
    let text = state
        .i18n
        .t("site_archived_error")
        .unwrap_or("This site is in archive mode. Interactions are disabled.");
    Ok(Some(
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "errors": [text], "error_type": "site_archived" })),
        )
            .into_response(),
    ))
}

/// The bot's id, and its API key with the plain text.
type Created = (i32, Option<(super::api_keys::KeyRow, String)>);

/// User::CreateBot's transaction: the bot, its log and the optional key.
/// The caller commits, with what depends on the bot; a refusal must roll
/// back.
pub(crate) async fn persist(
    tx: &mut PgConnection,
    state: &AppState,
    s: &SiteSettings,
    actor: i32,
    bot_id: i32,
    c: &Contract,
) -> Result<Result<Created, Response>, AppError> {
    let errors = user_errors(&mut *tx, state, s, c).await?;
    if !errors.is_empty() {
        return Ok(Err(json_errors(errors)));
    }
    // ApiKeyScope.build_from_params runs in the key's step, after the
    // user's; its InvalidParameters rolls the bot back.
    let key_plan = match &c.api_key {
        Some(k) => {
            let Ok(scopes) = super::api_keys::build_scopes(s, &k.scopes)? else {
                return Ok(Err(crate::routes::search::invalid_parameters(
                    state, "scopes",
                )));
            };
            let mode = SCOPE_MODES
                .iter()
                .position(|m| *m == k.scope_mode)
                .map(|i| i as i32);
            let description = k
                .description
                .clone()
                .filter(|d| !crate::ruby::is_blank(d))
                .unwrap_or_else(|| c.username.clone());
            let errors =
                super::api_keys::validation_errors(state, Some(&description), mode, &scopes);
            if !errors.is_empty() {
                return Ok(Err(json_errors(errors)));
            }
            Some((description, mode, scopes))
        }
        None => None,
    };
    let email = format!("{}@does-not-exist.invalid", crate::accounts::random_hex());
    let payloads = crate::web_hooks::Payloads {
        settings: s,
        i18n: &state.i18n,
        config: &state.config,
    };
    let user_id = crate::signup::insert_user(
        &mut *tx,
        s,
        &payloads,
        &crate::signup::NewUser {
            id: Some(bot_id),
            username: &c.username,
            name: c.name.as_deref(),
            email: &email,
            password: None,
            trust_level: c.trust_level,
            active: true,
            approved: true,
            approved_by_id: Some(actor),
            approval_recorded: true,
            admin: false,
            moderator: false,
            staged: false,
            interactive_bot: c.interactive_bot,
            locale: None,
            ip: None,
            custom_fields: &[],
        },
    )
    .await?;
    // StaffActionLogger#log_bot_creation
    sqlx::query(
        "INSERT INTO user_histories (action, acting_user_id, target_user_id, subject, details, \
                                     admin_only, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, clock_timestamp(), clock_timestamp())",
    )
    .bind(crate::staff_action_logs::action_id("create_bot"))
    .bind(actor)
    .bind(user_id)
    .bind(&c.username)
    .bind(format!(
        "trust_level: {}\ninteractive_bot: {}",
        c.trust_level, c.interactive_bot
    ))
    .bind(crate::staff_action_logs::admin_only("create_bot", s)?)
    .execute(&mut *tx)
    .await?;
    let key = match key_plan {
        Some((description, mode, scopes)) => Some(
            super::api_keys::insert(
                &mut *tx,
                actor,
                &super::api_keys::NewKey {
                    user_id: Some(user_id),
                    description: Some(description),
                    mode,
                    expires_at: None,
                    acl: None,
                    scopes,
                },
            )
            .await?,
        ),
        None => None,
    };
    Ok(Ok((user_id, key)))
}

/// PUT /admin/users/:id/interactive_bot(.json): User::UpdateBotInteractivity
pub(crate) async fn update_interactivity(
    state: AppState,
    guardian: crate::guardian::Guardian,
    user_id: &str,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    // AdminConstraint: nobody else has the route.
    if !guardian.is_admin() {
        return Ok(crate::routes::topics::not_found_response(&state));
    }
    let Some(p) = super::config_about::params_of(&state, &headers, &uri, &body, "PUT") else {
        return Ok(crate::routes::session::bad_csrf());
    };
    let actor = super::mcp::acting(&guardian)?;
    let mut tx = state.pool.begin().await?;
    let s = settings(&state, &mut tx).await?;
    // block_if_archived, ahead of the action.
    if let Some(r) = archived(&state, &s)? {
        return Ok(r);
    }
    let Some(interactive) = p.get("interactive_bot").and_then(cast_strict_boolean) else {
        return Ok(json_errors(vec![message(
            &state,
            "interactive_bot",
            "errors.messages.inclusion",
            None,
        )]));
    };
    let user_id = crate::ruby::to_i(user_id);
    let user: Option<(i32, String, bool)> =
        sqlx::query_as("SELECT id, username, interactive_bot FROM users WHERE id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((id, username, before)) = user else {
        return Ok(crate::routes::topics::not_found_response(&state));
    };
    // can_update_bot_interactivity?
    if id > 0 || id == -1 {
        return Ok(crate::routes::search::invalid_access(&state));
    }
    if before != interactive {
        sqlx::query(
            "UPDATE users SET interactive_bot = $2, updated_at = clock_timestamp() WHERE id = $1",
        )
        .bind(id)
        .bind(interactive)
        .execute(&mut *tx)
        .await?;
        // StaffActionLogger#log_bot_interactivity_change
        sqlx::query(
            "INSERT INTO user_histories (action, acting_user_id, target_user_id, subject, \
                                         previous_value, new_value, admin_only, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp(), clock_timestamp())",
        )
        .bind(crate::staff_action_logs::action_id(
            "change_bot_interactivity",
        ))
        .bind(actor)
        .bind(id)
        .bind(&username)
        .bind(before.to_string())
        .bind(interactive.to_string())
        .bind(crate::staff_action_logs::admin_only(
            "change_bot_interactivity",
            &s,
        )?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// POST /admin/users/bots(.json)
pub(crate) async fn create_bot(
    state: AppState,
    guardian: crate::guardian::Guardian,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    // AdminConstraint: nobody else has the route.
    if !guardian.is_admin() {
        return Ok(crate::routes::topics::not_found_response(&state));
    }
    let Some(p) = super::config_about::params_of(&state, &headers, &uri, &body, "POST") else {
        return Ok(crate::routes::session::bad_csrf());
    };
    let actor = super::mcp::acting(&guardian)?;
    if let Some(r) = rate_limited(&state, actor).await? {
        return Ok(r);
    }
    // `params.expect(bot: %i[name username trust_level interactive_bot] +
    // plugin params)` (chat registers none since d51d71902f6):
    // a hash with a permitted scalar, else ParameterMissing.
    let mut bot: Map<String, Value> = match p.get("bot") {
        Some(Value::Object(m)) => m
            .iter()
            .filter(|(k, v)| {
                matches!(
                    k.as_str(),
                    "name" | "username" | "trust_level" | "interactive_bot"
                ) && scalar(v)
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        _ => Map::new(),
    };
    if bot.is_empty() {
        return Ok(super::mcp::param_missing("bot"));
    }
    // Strong parameters drop what is not a scalar; it is refused, not
    // taken as left out.
    if p.get("bot")
        .is_some_and(|b| b.get("interactive_bot").is_some())
    {
        bot.entry("interactive_bot").or_insert(Value::Null);
    }
    // `key`, since `api_key` would be read as a credential.
    let key = match p.get("key") {
        None | Some(Value::Null) => None,
        Some(Value::Object(k)) => Some(k),
        Some(_) => return Ok(crate::routes::search::invalid_parameters(&state, "key")),
    };
    let mut conn = state.pool.acquire().await?;
    let s = settings(&state, &mut conn).await?;
    if let Some(r) = archived(&state, &s)? {
        return Ok(r);
    }
    let c = match contract(&state, &s, &bot, key)? {
        Ok(c) => c,
        Err(errors) => return Ok(json_errors(errors)),
    };
    let bot_id = reserve_bot_id(&state.pool).await?;
    drop(conn);

    let mut tx = state.pool.begin().await?;
    let (user_id, key) = match persist(&mut tx, &state, &s, actor, bot_id, &c).await? {
        Ok(made) => made,
        Err(r) => return Ok(r),
    };
    tx.commit().await?;

    let mut conn = state.pool.acquire().await?;
    let urls = crate::url::Urls {
        config: &state.config,
        settings: &s,
    };
    let show_cx = crate::admin::user_show::Context {
        settings: &s,
        defs: &state.site_setting_defs,
        i18n: &state.i18n,
        urls: &urls,
        globals: &state.config.globals,
        development: state.config.rails_env == crate::config::RailsEnv::Development,
    };
    let user = crate::admin::user_show::show(
        &mut conn,
        &show_cx,
        &guardian,
        user_id,
        crate::admin::user_show::ShowOptions {
            show: false,
            detailed: false,
        },
    )
    .await?
    .ok_or_else(|| std::io::Error::other("the bot just created"))?;
    let mut out = Map::new();
    out.insert("user".into(), user);
    if let Some((k, plain)) = &key {
        out.insert(
            "key".into(),
            super::api_keys::key_json(&mut conn, &urls, k, Some(plain)).await?,
        );
    }
    // location: admin_user_show_path(id:, username:)
    let location = format!(
        "{}/admin/users/{user_id}/{}",
        state.config.globals.relative_url_root(),
        c.username
    );
    Ok((
        StatusCode::CREATED,
        [(header::LOCATION, location)],
        Json(Value::Object(out)),
    )
        .into_response())
}
