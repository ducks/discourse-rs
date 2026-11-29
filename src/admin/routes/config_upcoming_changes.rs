//! Admin::Config::UpcomingChangesController: the upcoming changes page
//! (90g6) and its JSON (UpcomingChanges::List), the opt-in toggle
//! (UpcomingChanges::Toggle) and the opt-in groups
//! (SiteSetting::UpsertGroups). Staff reach it (StaffConstraint); the
//! services' policies leave moderators an InvalidAccess.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sqlx::PgConnection;

use super::pages::{Shell, wants_json};
use crate::routes::session::bad_csrf;
use crate::session::current::AuthGuardian;
use crate::site_settings::{Definition, SiteSettings, Value as SettingValue};
use crate::upcoming_changes::{self as changes, event_types};
use crate::{AppError, AppState, Unsupported, params};

/// The statuses the page lists (the route's `filter_statuses`).
const PAGE_STATUSES: [&str; 4] = ["experimental", "alpha", "beta", "stable"];

fn failed_contract(errors: Vec<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "failed": "FAILED", "errors": errors })),
    )
        .into_response()
}

fn success() -> Response {
    Json(json!({ "success": "OK" })).into_response()
}

/// A settings update (config_branding::update_settings), boxed.
type BoxedUpdate<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Result<(), String>, AppError>> + Send + 'a>,
>;

/// A service's on_failure: failed_json, unprocessable.
fn failed() -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "failed": "FAILED" })),
    )
        .into_response()
}

/// The names of these group ids (`Group.where(id:).pluck(:name)`).
async fn names_of(conn: &mut PgConnection, ids: &[i32]) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT name FROM groups WHERE id = ANY($1)")
        .bind(ids)
        .fetch_all(conn)
        .await
}

/// UpcomingChanges::Toggle#allowed_enabled_for_target: a linked group
/// setting takes no groups here; otherwise the audience the change ends up
/// with (the given groups, else its current ones) must fit
/// `allow_enabled_for`.
async fn toggle_target_allowed(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    def: &Definition,
    enabled: bool,
    names: Option<&[String]>,
) -> Result<bool, AppError> {
    if changes::group_setting_name(def).is_some() {
        return Ok(names.is_none());
    }
    let names = match names {
        Some(names) => names.to_vec(),
        None if !enabled => return Ok(true),
        None if changes::groups_target_allowed(def) => {
            let rows = changes::site_setting_group_ids(&mut *conn).await?;
            names_of(&mut *conn, &changes::group_ids_for(def, settings, &rows)).await?
        }
        None => Vec::new(),
    };
    if names.is_empty() && !enabled {
        return Ok(!changes::staff_and_specific_groups(def));
    }
    let staff = changes::staff_group_name(&mut *conn).await?;
    Ok(changes::group_scope_allowed(def, &names, &staff))
}

/// The change's site_setting_groups row set to these groups (removed when
/// none): the previous and the new `|`-joined ids, for the log.
async fn save_groups(
    conn: &mut PgConnection,
    name: &str,
    mut ids: Vec<i32>,
) -> Result<(Option<String>, String), sqlx::Error> {
    let previous: Option<Option<String>> =
        sqlx::query_scalar("SELECT group_ids FROM site_setting_groups WHERE name = $1")
            .bind(name)
            .fetch_optional(&mut *conn)
            .await?;
    ids.sort_unstable();
    let value = ids.iter().map(i32::to_string).collect::<Vec<_>>().join("|");
    if ids.is_empty() {
        sqlx::query("DELETE FROM site_setting_groups WHERE name = $1")
            .bind(name)
            .execute(&mut *conn)
            .await?;
    } else {
        sqlx::query(
            "INSERT INTO site_setting_groups (name, group_ids, created_at, updated_at) \
             VALUES ($1, $2, now(), now()) \
             ON CONFLICT (name) DO UPDATE SET group_ids = EXCLUDED.group_ids, updated_at = now()",
        )
        .bind(name)
        .bind(&value)
        .execute(&mut *conn)
        .await?;
    }
    Ok((previous.flatten(), value))
}

/// StaffActionLogger#log_site_setting_groups_change
async fn log_groups_change(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    acting: i32,
    name: &str,
    previous: Option<String>,
    new: &str,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO user_histories (action, acting_user_id, subject, previous_value, new_value, \
         admin_only, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, clock_timestamp(), clock_timestamp())",
    )
    .bind(crate::staff_action_logs::action_id(
        "change_site_setting_groups",
    ))
    .bind(acting)
    .bind(name)
    .bind(previous)
    .bind(new)
    .bind(crate::staff_action_logs::admin_only(
        "change_site_setting_groups",
        settings,
    )?)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// ActiveModel's boolean cast: blank is nil, then "false", "f", "0",
/// "off" (any case) are false and everything else true.
fn cast_bool(v: Option<&Value>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::Null => None,
        Value::Number(n) => Some(n.as_f64() != Some(0.0)),
        other => {
            let s = params::scalar(other)?;
            if s.is_empty() {
                return None;
            }
            Some(!matches!(
                s.to_lowercase().as_str(),
                "false" | "f" | "0" | "off"
            ))
        }
    }
}

/// The settings and the labels' context, for the list.
pub(crate) async fn list_for(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    statuses: &[String],
) -> Result<Vec<Value>, AppError> {
    let urls = crate::url::Urls {
        config: &state.config,
        settings,
    };
    let cx = crate::admin::site_settings::Context {
        defs: &state.site_setting_defs,
        settings,
        i18n: &state.i18n,
        globals: &state.config.globals,
        base_path: state.config.globals.relative_url_root(),
        urls: &urls,
    };
    changes::list(conn, &cx, statuses).await
}

/// GET /admin/config/upcoming-changes(.json): the list for the page's
/// xhr, else the page.
pub async fn index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    if !guardian.is_staff() {
        return Ok(crate::routes::topics::not_found_response(&state));
    }
    if !guardian.is_admin() {
        return Ok(crate::routes::search::invalid_access(&state));
    }
    let Some(user_id) = guardian.user_id() else {
        return Ok(crate::routes::topics::not_found_response(&state));
    };
    let mut conn = state.pool.acquire().await?;
    if wants_json(&uri, &headers) {
        let p = params::parse(uri.query(), &headers, &body);
        let statuses: Vec<String> = params::string(&p, "filter_statuses")
            .map(|s| s.split(',').map(str::to_string).collect())
            .unwrap_or_default();
        let settings =
            SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
        let list = list_for(&mut conn, &state, &settings, &statuses).await?;
        changes::update_last_visited(&mut conn, user_id).await?;
        return Ok(Json(json!({ "upcoming_changes": list })).into_response());
    }
    let shell = Shell::load(
        &mut conn,
        &state,
        &guardian,
        &headers,
        "admin_upcoming_changes",
    )
    .await?;
    let statuses: Vec<String> = PAGE_STATUSES.iter().map(|s| s.to_string()).collect();
    let list = list_for(&mut conn, &state, &shell.settings, &statuses).await?;
    changes::update_last_visited(&mut conn, user_id).await?;
    let cx = shell.cx(&state);
    let query = params::parse_query(uri.query().unwrap_or(""));
    let view = crate::admin::upcoming_changes_view::Filters {
        text: params::string(&query, "changeNamesFilter").unwrap_or_default(),
        status: params::string(&query, "status"),
        kind: params::string(&query, "type"),
        impact_role: params::string(&query, "impactRole"),
        enabled: params::string(&query, "enabled"),
    };
    let content = crate::admin::upcoming_changes_view::page(&cx, &list, &view);
    let strings = crate::admin::ui::strings(
        &cx,
        "admin-upcoming-changes-strings",
        crate::admin::upcoming_changes_view::STRINGS,
    );
    let main = crate::admin::view::contents(
        "admin-config upcoming-changes",
        &format!("{content}{strings}"),
    );
    let title = crate::admin::view::t(cx.i18n, "admin.config.upcoming_changes.title");
    shell.render(
        &state,
        &uri,
        &title,
        main,
        "admin-upcoming-changes.js",
        StatusCode::OK,
    )
}

/// The change's setting, when it is an upcoming change.
fn change_def<'a>(state: &'a AppState, name: &str) -> Option<&'a Definition> {
    state
        .site_setting_defs
        .get(name)
        .filter(|d| d.is_upcoming_change())
}

/// `SiteSetting.<change> = enabled` (add_override!): the override saved;
/// when the stored value changed, the clients told (unless the change has
/// groups) and the site_setting_changed handlers run.
async fn set_change(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    def: &Definition,
    enabled: bool,
) -> Result<(), AppError> {
    let old = changes::current_value(&mut *conn, def).await?;
    crate::site_setting_update::save_override(&mut *conn, def, if enabled { "t" } else { "f" })
        .await?;
    if old == enabled {
        return Ok(());
    }
    let name = def.name.as_str();
    let rows = changes::site_setting_group_ids(&mut *conn).await?;
    let has_groups = changes::has_groups(def, &changes::group_ids_for(def, settings, &rows));
    if def.client && !has_groups {
        let fresh =
            SiteSettings::load(&mut *conn, &state.site_setting_defs, &state.config.globals).await?;
        state
            .bus
            .publish(
                &mut *conn,
                "/client_settings",
                &json!({ "name": name, "value": fresh.get(name)?, "scoped_to": null }),
                None,
            )
            .await?;
    }
    // A plugin's enabled_site_setting: its plugin's handlers, and (when
    // turned on) its changes marked as already notified about.
    let Some(plugin) = def.plugin.as_deref() else {
        return Ok(());
    };
    if state.site_setting_defs.enabled_setting_of(plugin) != Some(name) {
        return Ok(());
    }
    match name {
        "live_enabled" => {
            return Err(Unsupported("toggling live (its plugin's enable handlers)").into());
        }
        "enable_discourse_workflows" if enabled => {
            return Err(Unsupported(
                "enabling workflows (DiscourseWorkflows::PluginEnableHandler)",
            )
            .into());
        }
        _ => {}
    }
    if enabled {
        let plugin_changes: Vec<&str> = state
            .site_setting_defs
            .upcoming_change_names()
            .into_iter()
            .filter(|n| {
                state
                    .site_setting_defs
                    .get(n)
                    .is_some_and(|d| d.plugin.as_deref() == Some(plugin))
            })
            .collect();
        changes::backfill_notified_events(
            &mut *conn,
            settings,
            &state.site_setting_defs,
            &plugin_changes,
        )
        .await?;
    }
    Ok(())
}

/// SiteSetting::Action::RemoveAndReplaceUncategorizedToggled (as of
/// Discourse a9f8c119c71): enabling demotes the special Uncategorized
/// category in place (the site's state snapshotted onto the newest opt-in
/// event first), then deletes it when the site never allowed uncategorized
/// topics and it is still the empty seed; disabling restores a snapshot
/// that allowed them.
async fn uncategorized_toggled(
    conn: &mut PgConnection,
    state: &AppState,
    enabled: bool,
) -> Result<(), AppError> {
    const NAME: &str = "remove_and_replace_uncategorized";
    const SKIP_DEFINITION: &str = "skip_category_definition";
    const SNAPSHOT_EVENTS: [i32; 2] = [
        event_types::MANUAL_OPT_IN,
        event_types::AUTOMATICALLY_PROMOTED,
    ];
    let defs = &state.site_setting_defs;
    let settings = SiteSettings::load(&mut *conn, defs, &state.config.globals).await?;
    // stored_snapshot: `snapshot_events.where.not(event_data: nil).last`,
    // the newest under UpcomingChangeEvent's default_scope
    // `order(:created_at)`.
    async fn stored_snapshot(conn: &mut PgConnection) -> Result<Option<Value>, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT event_data FROM upcoming_change_events WHERE upcoming_change_name = $1 \
             AND event_type = ANY($2) AND event_data IS NOT NULL \
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(NAME)
        .bind(SNAPSHOT_EVENTS)
        .fetch_optional(&mut *conn)
        .await?)
    }
    // set_and_log by the system user, a no-op when the value is unchanged.
    async fn set(
        conn: &mut PgConnection,
        state: &AppState,
        name: &str,
        value: SettingValue,
    ) -> Result<(), AppError> {
        let settings =
            SiteSettings::load(&mut *conn, &state.site_setting_defs, &state.config.globals).await?;
        let previous = settings.get(name)?.clone();
        if previous == value {
            return Ok(());
        }
        let def = state
            .site_setting_defs
            .get(name)
            .ok_or_else(|| crate::site_settings::SettingError::Unknown(name.into()))?;
        // SiteSettingExtension#log leaves out hidden settings, those an
        // enabled change hides too.
        if changes::hidden_while_enabled(&state.site_setting_defs, &settings, name) {
            let raw = serde_json::to_value(&value)?;
            return match crate::site_setting_update::set(
                &mut *conn,
                &state.bus,
                &settings,
                &state.site_setting_defs,
                &state.i18n,
                name,
                &raw,
            )
            .await?
            {
                Ok(_) => Ok(()),
                Err(message) => Err(std::io::Error::other(message).into()),
            };
        }
        crate::site_setting_update::set_and_log(&mut *conn, &state.bus, def, &previous, &value, -1)
            .await
    }
    if enabled {
        let former = settings.get("uncategorized_category_id")?.to_i();
        // demote, when the category is still special.
        let event: Option<i64> = if former == -1 {
            None
        } else {
            sqlx::query_scalar(
                "SELECT id FROM upcoming_change_events WHERE upcoming_change_name = $1 \
                 AND event_type = ANY($2) ORDER BY created_at DESC, id DESC LIMIT 1",
            )
            .bind(NAME)
            .bind(SNAPSHOT_EVENTS)
            .fetch_optional(&mut *conn)
            .await?
        };
        if let Some(event) = event {
            let allow = settings.get("allow_uncategorized_topics")?.truthy();
            let composer_default = settings.get("default_composer_category")?;
            if stored_snapshot(&mut *conn).await?.is_none() {
                let data = json!({
                    "allow_uncategorized_topics": allow,
                    "default_composer_category": composer_default,
                    "uncategorized_category_id": former,
                });
                sqlx::query(
                    "UPDATE upcoming_change_events SET event_data = $2, updated_at = now() WHERE id = $1",
                )
                .bind(event)
                .bind(&data)
                .execute(&mut *conn)
                .await?;
            }
            if allow && composer_default.is_blank() {
                set(
                    conn,
                    state,
                    "default_composer_category",
                    SettingValue::Str(former.to_string()),
                )
                .await?;
            }
            // upsert_custom_fields: the row updated, else created.
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM categories WHERE id = $1)")
                    .bind(former as i32)
                    .fetch_one(&mut *conn)
                    .await?;
            if exists {
                let updated = sqlx::query(
                    "UPDATE category_custom_fields SET value = 't', updated_at = now() \
                     WHERE category_id = $1 AND name = $2",
                )
                .bind(former as i32)
                .bind(SKIP_DEFINITION)
                .execute(&mut *conn)
                .await?
                .rows_affected();
                if updated == 0 {
                    sqlx::query(
                        "INSERT INTO category_custom_fields (category_id, name, value, created_at, updated_at) \
                         VALUES ($1, $2, 't', now(), now())",
                    )
                    .bind(former as i32)
                    .bind(SKIP_DEFINITION)
                    .execute(&mut *conn)
                    .await?;
                }
            }
            set(
                conn,
                state,
                "uncategorized_category_id",
                SettingValue::Int(-1),
            )
            .await?;
            set(
                conn,
                state,
                "allow_uncategorized_topics",
                SettingValue::Bool(false),
            )
            .await?;
        }
        let snapshot = stored_snapshot(&mut *conn).await?;
        return remove_unused_uncategorized(conn, state, snapshot).await;
    }
    let Some(snapshot) = stored_snapshot(&mut *conn).await? else {
        return Ok(());
    };
    if snapshot["allow_uncategorized_topics"] != true {
        return Ok(());
    }
    let former = snapshot["uncategorized_category_id"].as_i64().unwrap_or(-1);
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM categories WHERE id = $1)")
        .bind(former as i32)
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(());
    }
    set(
        conn,
        state,
        "uncategorized_category_id",
        SettingValue::Int(former),
    )
    .await?;
    set(
        conn,
        state,
        "allow_uncategorized_topics",
        SettingValue::Bool(true),
    )
    .await?;
    let default = match &snapshot["default_composer_category"] {
        Value::Number(n) => SettingValue::Int(n.as_i64().unwrap_or_default()),
        other => SettingValue::Str(params::scalar(other).unwrap_or_default()),
    };
    set(conn, state, "default_composer_category", default).await?;
    sqlx::query("DELETE FROM category_custom_fields WHERE category_id = $1 AND name = $2")
        .bind(former as i32)
        .bind(SKIP_DEFINITION)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// remove_unused_category: a site that never allowed uncategorized topics
/// loses the category once it is no longer special, if the system user may
/// delete it (CategoryDestroyer) and it is pristine: the seed's name in the
/// default locale, no group permissions, no topics, trashed ones included.
async fn remove_unused_uncategorized(
    conn: &mut PgConnection,
    state: &AppState,
    snapshot: Option<Value>,
) -> Result<(), AppError> {
    let Some(snapshot) = snapshot else {
        return Ok(());
    };
    if snapshot["allow_uncategorized_topics"] == true {
        return Ok(());
    }
    let Some(id) = snapshot["uncategorized_category_id"].as_i64() else {
        return Ok(());
    };
    let Some(category) =
        crate::categories::serializer::GuardedCategory::load(&mut *conn, id as i32).await?
    else {
        return Ok(());
    };
    let settings =
        SiteSettings::load(&mut *conn, &state.site_setting_defs, &state.config.globals).await?;
    let system = crate::session::current::SessionUser::load(&mut *conn, -1)
        .await?
        .ok_or(Unsupported("a site without its system user"))?;
    let guardian = crate::guardian::Guardian::for_user(&mut *conn, &system).await?;
    if !crate::categories::serializer::can_delete(&mut *conn, &settings, &guardian, &category)
        .await?
    {
        return Ok(());
    }
    let seed_name = state
        .i18n
        .t("uncategorized_category_name")
        .ok_or(Unsupported("a missing uncategorized_category_name"))?;
    let pristine: bool = sqlx::query_scalar(
        "SELECT c.name = $2 \
           AND NOT EXISTS (SELECT 1 FROM category_groups WHERE category_id = c.id) \
           AND NOT EXISTS (SELECT 1 FROM topics WHERE category_id = c.id) \
         FROM categories c WHERE c.id = $1",
    )
    .bind(category.id)
    .bind(seed_name)
    .fetch_one(&mut *conn)
    .await?;
    if !pristine {
        return Ok(());
    }
    let host = crate::pretty_text::Host::from_state(state);
    let cx = crate::category_writes::Cx {
        host: &host,
        bus: &state.bus,
        settings: &settings,
    };
    // CategoryDestroyer: category.lock!, the log, destroy!.
    sqlx::query("SELECT 1 FROM categories WHERE id = $1 FOR UPDATE")
        .bind(category.id)
        .execute(&mut *conn)
        .await?;
    crate::category_writes::log_deletion(&mut *conn, &cx, -1, category.id).await?;
    crate::category_writes::destroy(&mut *conn, &cx, category.id).await
}

/// PUT /admin/config/upcoming-changes/toggle(.json)
pub async fn toggle(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let Some(p) = super::config_about::params_of(&state, &headers, &uri, &body, "PUT") else {
        return Ok(bad_csrf());
    };
    if !guardian.is_staff() {
        return Ok(crate::routes::topics::not_found_response(&state));
    }
    // Admin::AdminController's ensure_admin, before the service.
    if !guardian.is_admin() {
        return Ok(crate::routes::search::invalid_access(&state));
    }
    let unavailable = crate::routes::topics::not_found_response(&state);
    toggle_change(&state, &guardian, &p, unavailable).await
}

/// UpcomingChanges::Toggle for a staff member's params: the contract, the
/// admin policy, then `unavailable` for a setting that is not an upcoming
/// change (NotFound here, InvalidAccess from the dashboard's
/// toggle_feature).
pub(crate) async fn toggle_change(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    p: &serde_json::Map<String, Value>,
    unavailable: Response,
) -> Result<Response, AppError> {
    let state = state.clone();
    // The contract.
    let name = params::string(p, "setting_name").unwrap_or_default();
    let enabled = cast_bool(p.get("enabled"));
    let mut errors = Vec::new();
    if crate::ruby::is_blank(&name) {
        errors.push("Setting name can't be blank".to_string());
    }
    if enabled.is_none() {
        errors.push("Enabled is not included in the list".to_string());
    }
    let Some(enabled) = enabled.filter(|_| errors.is_empty()) else {
        return Ok(failed_contract(errors));
    };
    let mut tx = state.pool.begin().await?;
    // The contract's before_validation: given group names normalized.
    let names = match p.get("group_names") {
        None | Some(Value::Null) => None,
        given => Some(
            changes::normalize_group_names(&mut tx, change_def(&state, &name), group_names(given))
                .await?,
        ),
    };
    if !guardian.is_admin() {
        return Ok(crate::routes::search::invalid_access(&state));
    }
    let Some(def) = change_def(&state, &name) else {
        return Ok(unavailable);
    };
    let acting = guardian
        .user_id()
        .ok_or(Unsupported("toggling a change without a user"))?;
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    if !toggle_target_allowed(&mut tx, &settings, def, enabled, names.as_deref()).await? {
        return Ok(failed());
    }
    // The group_ids model, every name a group.
    let group_ids = match &names {
        None => None,
        Some(names) => {
            let ids: Vec<i32> = sqlx::query_scalar("SELECT id FROM groups WHERE name = ANY($1)")
                .bind(names)
                .fetch_all(&mut *tx)
                .await?;
            if ids.len() != names.len() {
                return Ok(crate::routes::topics::not_found_response(&state));
            }
            Some(ids)
        }
    };
    if let Some(ids) = group_ids {
        let (previous, new) = save_groups(&mut tx, &name, ids).await?;
        log_groups_change(&mut tx, &settings, acting, &name, previous, &new).await?;
    }
    let previous = settings.get(&name)?.truthy();
    set_change(&mut tx, &state, &settings, def, enabled).await?;
    if changes::group_setting_name(def).is_none() && !changes::groups_target_allowed(def) {
        sqlx::query("DELETE FROM site_setting_groups WHERE name = $1")
            .bind(&name)
            .execute(&mut *tx)
            .await?;
    }
    // StaffActionLogger#log_upcoming_change_toggle
    let context = state
        .i18n
        .t("staff_action_logs.upcoming_changes.log_manually_toggled")
        .unwrap_or_default()
        .to_string();
    sqlx::query(
        "INSERT INTO user_histories (action, acting_user_id, subject, previous_value, new_value, \
         context, admin_only, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp(), clock_timestamp())",
    )
    .bind(crate::staff_action_logs::action_id(
        "upcoming_change_toggled",
    ))
    .bind(acting)
    .bind(&name)
    .bind(previous.to_string())
    .bind(enabled.to_string())
    .bind(context)
    .bind(crate::staff_action_logs::admin_only(
        "upcoming_change_toggled",
        &settings,
    )?)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO upcoming_change_events (event_type, upcoming_change_name, acting_user_id, \
         created_at, updated_at) VALUES ($1, $2, $3, clock_timestamp(), clock_timestamp())",
    )
    .bind(if enabled {
        event_types::MANUAL_OPT_IN
    } else {
        event_types::MANUAL_OPT_OUT
    })
    .bind(&name)
    .bind(acting)
    .execute(&mut *tx)
    .await?;
    // The :upcoming_change_enabled and :upcoming_change_disabled handlers.
    match name.as_str() {
        "enable_horizon_high_context_topic_cards" => {
            crate::routes::themes::horizon_high_context_toggled(&mut tx, &state, enabled).await?;
        }
        "remove_and_replace_uncategorized" => {
            uncategorized_toggled(&mut tx, &state, enabled).await?;
        }
        _ => {}
    }
    tx.commit().await?;
    Ok(success())
}

/// ActiveSupportTypeExtensions::Array's cast of `group_names`, blanks
/// dropped (the contract's before_validation).
fn group_names(v: Option<&Value>) -> Vec<String> {
    let items: Vec<String> = match v {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().filter_map(params::scalar).collect(),
        Some(Value::Object(map)) => map.values().filter_map(params::scalar).collect(),
        Some(other) => {
            let s = params::scalar(other).unwrap_or_default();
            // `split(/,(?!.*\|)|\|(?!.*,)/)`: on commas after the last pipe,
            // or pipes after the last comma.
            let last_pipe = s.rfind('|');
            let last_comma = s.rfind(',');
            let mut parts = Vec::new();
            let mut start = 0;
            for (i, c) in s.char_indices() {
                let split = match c {
                    ',' => last_pipe.is_none_or(|p| p < i),
                    '|' => last_comma.is_none_or(|p| p < i),
                    _ => false,
                };
                if split {
                    parts.push(s[start..i].to_string());
                    start = i + 1;
                }
            }
            parts.push(s[start..].to_string());
            // String#split drops the trailing empties.
            while parts.last().is_some_and(String::is_empty) {
                parts.pop();
            }
            parts
        }
    };
    items.into_iter().filter(|s| !s.is_empty()).collect()
}

/// PUT /admin/config/upcoming-changes/groups(.json)
pub async fn groups(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, AppError> {
    let Some(p) = super::config_about::params_of(&state, &headers, &uri, &body, "PUT") else {
        return Ok(bad_csrf());
    };
    if !guardian.is_staff() {
        return Ok(crate::routes::topics::not_found_response(&state));
    }
    // Admin::AdminController's ensure_admin, before the service.
    if !guardian.is_admin() {
        return Ok(crate::routes::search::invalid_access(&state));
    }
    let setting = params::string(&p, "setting").unwrap_or_default();
    if let Some(def) =
        change_def(&state, &setting).filter(|d| changes::group_setting_name(d).is_some())
    {
        return update_linked_groups(&state, &guardian, &p, def).await;
    }
    // SiteSetting::UpsertGroups
    if crate::ruby::is_blank(&setting) {
        return Ok(failed_contract(vec!["Setting can't be blank".into()]));
    }
    let mut tx = state.pool.begin().await?;
    let names = changes::normalize_group_names(
        &mut tx,
        state.site_setting_defs.get(&setting),
        group_names(p.get("group_names")),
    )
    .await?;
    if !guardian.is_admin() {
        return Ok(crate::routes::search::invalid_access(&state));
    }
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    // allowed_enabled_for_target
    if let Some(def) = change_def(&state, &setting) {
        let allowed = if changes::staff_and_specific_groups(def) && names.is_empty() {
            false
        } else if names.is_empty() && !settings.get(&setting)?.truthy() {
            true
        } else {
            let staff = changes::staff_group_name(&mut tx).await?;
            changes::group_scope_allowed(def, &names, &staff)
        };
        if !allowed {
            return Ok(failed());
        }
    }
    let acting = guardian
        .user_id()
        .ok_or(Unsupported("changing groups without a user"))?;
    let ids = if names.is_empty() {
        Vec::new()
    } else {
        let ids: Vec<i32> = sqlx::query_scalar("SELECT id FROM groups WHERE name = ANY($1)")
            .bind(&names)
            .fetch_all(&mut *tx)
            .await?;
        if ids.is_empty() {
            return Ok(crate::routes::topics::not_found_response(&state));
        }
        ids
    };
    // log_site_setting_groups_change raises for an unknown setting.
    if state.site_setting_defs.get(&setting).is_none() {
        return Ok(crate::routes::search::invalid_parameters(
            &state,
            "setting_name",
        ));
    }
    let (previous, new) = save_groups(&mut tx, &setting, ids).await?;
    log_groups_change(&mut tx, &settings, acting, &setting, previous, &new).await?;
    tx.commit().await?;
    Ok(success())
}

/// UpcomingChanges::UpdateGroups: a change whose audience is a linked
/// group_list setting has that setting updated (SiteSetting::Update, with
/// its validation and logging), answering the saved groups.
async fn update_linked_groups(
    state: &AppState,
    guardian: &crate::guardian::Guardian,
    p: &serde_json::Map<String, Value>,
    def: &Definition,
) -> Result<Response, AppError> {
    let mut names: Vec<String> = Vec::new();
    for name in group_names(p.get("group_names")) {
        if !crate::ruby::is_blank(&name) && !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return Ok(failed_contract(vec!["Group names can't be blank".into()]));
    }
    if !guardian.is_admin() {
        return Ok(crate::routes::search::invalid_access(state));
    }
    let defs = &state.site_setting_defs;
    let mut conn = state.pool.acquire().await?;
    let settings = SiteSettings::load(&mut conn, defs, &state.config.globals).await?;
    let group_setting = changes::group_setting_data(defs, &settings, def);
    let Some(linked) = group_setting["setting"].as_str() else {
        return Ok(crate::routes::topics::not_found_response(state));
    };
    let ids: Vec<i32> = sqlx::query_scalar("SELECT id FROM groups WHERE name = ANY($1)")
        .bind(&names)
        .fetch_all(&mut *conn)
        .await?;
    if ids.len() != names.len() {
        return Ok(crate::routes::topics::not_found_response(state));
    }
    // groups_are_allowed: none of the linked setting's disallowed groups.
    let disallowed: Vec<i32> = group_setting["disallowed_groups"]
        .as_str()
        .unwrap_or_default()
        .split('|')
        .map(|s| crate::ruby::to_i(s) as i32)
        .collect();
    if ids.iter().any(|id| disallowed.contains(id)) {
        return Ok(failed());
    }
    let value = ids.iter().map(i32::to_string).collect::<Vec<_>>().join("|");
    drop(conn);
    // Boxed: the setting update's future is too deep to check for Send inline.
    let update: BoxedUpdate<'_> = Box::pin(super::config_branding::update_settings(
        state,
        guardian,
        vec![(linked.to_string(), value, false)],
        &[],
    ));
    if let Err(message) = update.await? {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "failed": "FAILED", "errors": [message] })),
        )
            .into_response());
    }
    let mut conn = state.pool.acquire().await?;
    let settings = SiteSettings::load(&mut conn, defs, &state.config.globals).await?;
    let saved = changes::group_ids_for(def, &settings, &Default::default());
    let groups: Vec<String> =
        sqlx::query_scalar("SELECT name FROM groups WHERE id = ANY($1) ORDER BY id")
            .bind(&saved)
            .fetch_all(&mut *conn)
            .await?;
    Ok(Json(json!({
        "success": "OK",
        "groups": groups.join(","),
        "group_setting": changes::group_setting_data(defs, &settings, def),
    }))
    .into_response())
}

pub(crate) fn routes(mut router: axum::Router<AppState>) -> axum::Router<AppState> {
    use axum::routing::{get, put};
    for suffix in ["", ".json"] {
        router = router
            .route(
                &format!("/admin/config/upcoming-changes{suffix}"),
                get(index),
            )
            .route(
                &format!("/admin/config/upcoming-changes/toggle{suffix}"),
                put(toggle),
            )
            .route(
                &format!("/admin/config/upcoming-changes/groups{suffix}"),
                put(groups),
            );
    }
    router
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_names_split_as_the_array_type_does() {
        assert_eq!(group_names(Some(&json!(["staff", ""]))), vec!["staff"]);
        assert_eq!(group_names(Some(&json!("a,b"))), vec!["a", "b"]);
        assert_eq!(group_names(Some(&json!("a|b"))), vec!["a", "b"]);
        assert!(group_names(Some(&json!(""))).is_empty());
        assert!(group_names(None).is_empty());
    }

    #[test]
    fn enabled_casts_as_activemodel() {
        assert_eq!(cast_bool(Some(&json!("true"))), Some(true));
        assert_eq!(cast_bool(Some(&json!("false"))), Some(false));
        assert_eq!(cast_bool(Some(&json!(""))), None);
        assert_eq!(cast_bool(None), None);
    }
}
