//! Bot roles (157bde306cf): `BotRoleGrant`, a bot's admin or moderator
//! role with who granted it and when it ends, the Guardian's rules for
//! managing them, User::GrantBotRole and User::RevokeBotRole, and the
//! expiry both a request by the bot and `Jobs::ExpireBotRoles` run.

pub mod confirmation;
pub mod key_audit;

use chrono::{DateTime, Months, NaiveDateTime, SubsecRound, Utc};
use serde_json::{Map, Value, json};
use sqlx::{Acquire, PgConnection};

use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;
use crate::{AppError, AppState, Unsupported};

/// `Jobs::ExpireBotRoles`, every 5 minutes.
pub const EXPIRE_JOB: &str = "expire_bot_roles";
const SYSTEM_USER_ID: i32 = -1;
/// `find_in_batches`' size
const BATCH: i64 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Admin,
    Moderator,
}

impl Role {
    pub const ALL: [Role; 2] = [Role::Admin, Role::Moderator];

    pub fn parse(name: &str) -> Option<Role> {
        Role::ALL.into_iter().find(|r| r.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Moderator => "moderator",
        }
    }

    /// `enum :role`
    fn id(self) -> i32 {
        match self {
            Role::Admin => 0,
            Role::Moderator => 1,
        }
    }

    fn permission(self) -> crate::roles::Permission {
        match self {
            Role::Admin => crate::roles::Permission::Admin,
            Role::Moderator => crate::roles::Permission::Moderator,
        }
    }
}

/// Why a role was not changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NotFound,
    InvalidAccess,
    /// `BotRoleGrant::StaleGrant`
    Stale,
    /// `BotRoleGrant::InvalidDeadline`
    InvalidDeadline,
    InvalidParameters(&'static str),
    /// `BotAdminConfirmation::Expired`
    Expired,
}

/// The bot whose roles these are.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Bot {
    pub id: i32,
    pub username: String,
    pub admin: bool,
    pub moderator: bool,
}

const BOT_COLUMNS: &str = "id, username, admin, moderator";

impl Bot {
    /// `User.find_by(id:)`
    pub async fn find(conn: &mut PgConnection, id: i32) -> Result<Option<Bot>, sqlx::Error> {
        sqlx::query_as(&format!("SELECT {BOT_COLUMNS} FROM users WHERE id = $1"))
            .bind(id)
            .fetch_optional(conn)
            .await
    }

    async fn lock(conn: &mut PgConnection, id: i32) -> Result<Option<Bot>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {BOT_COLUMNS} FROM users WHERE id = $1 AND id <= 0 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(conn)
        .await
    }

    pub fn has(&self, role: Role) -> bool {
        match role {
            Role::Admin => self.admin,
            Role::Moderator => self.moderator,
        }
    }

    /// `bot? && !is_system_user?`
    pub fn eligible(&self) -> bool {
        self.id <= 0 && self.id != SYSTEM_USER_ID
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Grant {
    pub id: i64,
    pub user_id: i32,
    role: i32,
    pub granted_by_id: i32,
    pub timeframe: String,
    pub expires_at: Option<NaiveDateTime>,
    pub created_at: NaiveDateTime,
}

const GRANT_COLUMNS: &str = "id, user_id, role, granted_by_id, timeframe, expires_at, created_at";

impl Grant {
    pub fn role(&self) -> Role {
        if self.role == 0 {
            Role::Admin
        } else {
            Role::Moderator
        }
    }

    pub fn due(&self) -> bool {
        self.expires_at
            .is_some_and(|t| t <= crate::clock::now_naive())
    }
}

pub async fn grants_of(conn: &mut PgConnection, bot_id: i32) -> Result<Vec<Grant>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT {GRANT_COLUMNS} FROM bot_role_grants WHERE user_id = $1 ORDER BY id"
    ))
    .bind(bot_id)
    .fetch_all(conn)
    .await
}

/// `BotRoleGrant.manages_all_staff_roles?`: each staff role the bot has
/// came from a grant.
pub fn manages_all_staff_roles(bot: &Bot, grants: &[Grant]) -> bool {
    Role::ALL
        .into_iter()
        .all(|r| !bot.has(r) || grants.iter().any(|g| g.role() == r))
}

/// The guardian of who manages the roles. `browser` is false for an API
/// key, a user API key and a shared session.
#[derive(Debug, Clone)]
pub struct Manager {
    pub id: i32,
    can_manage: bool,
}

#[derive(sqlx::FromRow)]
struct ManagerRow {
    admin: bool,
    active: bool,
    suspended_till: Option<NaiveDateTime>,
    trust_level: i32,
    shadow: bool,
}

const MANAGER_COLUMNS: &str = "admin, active, suspended_till, trust_level, \
     EXISTS (SELECT 1 FROM anonymous_users a WHERE a.user_id = users.id AND a.active) AS shadow";

impl Manager {
    fn from_row(
        id: i32,
        row: &ManagerRow,
        settings: &SiteSettings,
        browser: bool,
    ) -> Result<Manager, AppError> {
        // User#anonymous?
        let anonymous =
            row.shadow && row.trust_level >= 1 && settings.get("allow_anonymous_mode")?.truthy();
        let suspended = row
            .suspended_till
            .is_some_and(|t| t > crate::clock::now_naive());
        Ok(Manager {
            id,
            can_manage: row.admin && id > 0 && row.active && !suspended && !anonymous && browser,
        })
    }

    /// `User.human_users.lock.find_by(id:)` with its guardian, or the
    /// guardian without the lock.
    async fn load(
        conn: &mut PgConnection,
        settings: &SiteSettings,
        id: i32,
        browser: bool,
        lock: bool,
    ) -> Result<Option<Manager>, AppError> {
        let row: Option<ManagerRow> = sqlx::query_as(&format!(
            "SELECT {MANAGER_COLUMNS} FROM users WHERE id = $1 AND id > 0 {}",
            if lock { "FOR UPDATE OF users" } else { "" }
        ))
        .bind(id)
        .fetch_optional(conn)
        .await?;
        row.map(|r| Manager::from_row(id, &r, settings, browser))
            .transpose()
    }

    /// The request's guardian; None without a human user.
    pub async fn of(
        conn: &mut PgConnection,
        settings: &SiteSettings,
        guardian: &Guardian,
    ) -> Result<Option<Manager>, AppError> {
        let Some(user) = guardian.user() else {
            return Ok(None);
        };
        Manager::load(conn, settings, user.id, browser(guardian), false).await
    }

    /// `can_manage_bot_roles?`
    pub fn can_manage(&self) -> bool {
        self.can_manage
    }

    fn target_eligible(&self, bot: &Bot, grants: &[Grant]) -> bool {
        self.can_manage && bot.eligible() && manages_all_staff_roles(bot, grants)
    }

    /// `can_grant_bot_role?`
    pub fn can_grant(&self, bot: &Bot, role: Role, grants: &[Grant]) -> bool {
        self.target_eligible(bot, grants) && !bot.has(role)
    }

    /// `can_change_bot_role?`
    pub fn can_change(&self, bot: &Bot, role: Role, grants: &[Grant]) -> bool {
        self.target_eligible(bot, grants)
            && bot.has(role)
            && grants.iter().any(|g| g.role() == role && !g.due())
    }

    /// `can_revoke_bot_role?`
    pub fn can_revoke(&self, bot: &Bot, role: Role, grants: &[Grant]) -> bool {
        self.can_manage
            && bot.eligible()
            && bot.has(role)
            && grants.iter().any(|g| g.role() == role)
    }
}

/// Not `bot_role_api_request?`, `shared_session_request?` or an
/// impersonation.
pub fn browser(guardian: &Guardian) -> bool {
    !guardian.is_delegated() && guardian.user().is_none_or(|u| !u.is_impersonating())
}

/// `Time.iso8601(text)` of a deadline with its zone.
fn parse_deadline(text: &str) -> Option<DateTime<Utc>> {
    if !text.contains('T') {
        return None;
    }
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// `BotRoleGrant.deadline`
pub fn deadline(
    timeframe: Option<&str>,
    custom: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, Refusal> {
    Ok(match timeframe {
        Some("day") => Some(now + chrono::Duration::days(1)),
        Some("week") => Some(now + chrono::Duration::days(7)),
        Some("month") => now.checked_add_months(Months::new(1)),
        Some("forever") => None,
        Some("custom") => Some(
            custom
                .and_then(parse_deadline)
                .filter(|t| *t > now)
                .ok_or(Refusal::InvalidDeadline)?,
        ),
        _ => return Err(Refusal::InvalidParameters("timeframe")),
    })
}

/// `BotRoleGrant.format_deadline`: `:utc_deadline`
pub fn format_deadline(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// `utc.iso8601(6)`
pub fn iso8601_6(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

fn text(i18n: &I18n, key: &str) -> String {
    i18n.t(key).unwrap_or(key).to_string()
}

/// `BotRoleGrant.timeframe_label`
pub fn timeframe_label(i18n: &I18n, timeframe: &str, expires_at: Option<&str>) -> String {
    if timeframe == "custom"
        && let Some(t) = expires_at.and_then(parse_deadline)
    {
        return i18n
            .t_with(
                "bot_roles.timeframes.custom_until",
                &[("date", &format_deadline(t))],
            )
            .unwrap_or_default();
    }
    text(i18n, &format!("bot_roles.timeframes.{timeframe}"))
}

/// Where a granted role sends the admin back to
/// (`BotRoleGrant::ReturnDestination`): a plugin's page for the bot. Only
/// discourse-ai registers one, the external agent's.
async fn registered_path(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    bot: &Bot,
    manager_is_admin: bool,
    name: Option<&str>,
    resource_id: Option<&str>,
) -> Result<Option<String>, AppError> {
    let id = resource_id
        .filter(|id| {
            (1..=18).contains(&id.len())
                && !id.starts_with('0')
                && id.bytes().all(|b| b.is_ascii_digit())
        })
        .and_then(|id| id.parse::<i64>().ok());
    let (Some("ai_external_agent"), Some(id)) = (name, id) else {
        return Ok(None);
    };
    if !state
        .site_setting_defs
        .plugin_enabled("discourse-ai", settings)
        || !manager_is_admin
        || !bot.eligible()
    {
        return Ok(None);
    }
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_agents WHERE id = $1 AND external_bot AND user_id = $2)",
    )
    .bind(id)
    .bind(bot.id)
    .fetch_one(conn)
    .await?;
    Ok(exists.then(|| {
        format!(
            "{}/admin/plugins/discourse-ai/ai-agents/{id}/external",
            state.config.globals.relative_url_root()
        )
    }))
}

/// `admin_user_show_path`
fn bot_path(state: &AppState, bot: &Bot) -> String {
    format!(
        "{}/admin/users/{}/{}",
        state.config.globals.relative_url_root(),
        bot.id,
        bot.username,
    )
}

/// `BotRoleGrant::Intent.return_path`
pub async fn return_path(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    intent: &Intent,
    bot: &Bot,
    manager_is_admin: bool,
) -> Result<String, AppError> {
    let id = intent.return_id.map(|n| n.to_string());
    Ok(registered_path(
        conn,
        state,
        settings,
        bot,
        manager_is_admin,
        intent.return_to.as_deref(),
        id.as_deref(),
    )
    .await?
    .unwrap_or_else(|| bot_path(state, bot)))
}

/// What the request asks for: `params.permit(:timeframe, :expires_at,
/// :return_to, :return_id)`.
#[derive(Debug, Clone, Default)]
pub struct Attributes {
    pub timeframe: Option<String>,
    pub expires_at: Option<String>,
    pub return_to: Option<String>,
    pub return_id: Option<String>,
}

/// `BotRoleGrant::Intent`: a role change checked against the bot as it
/// is now, applied once confirmed.
#[derive(Debug, Clone)]
pub struct Intent {
    pub bot_id: i32,
    pub role: Role,
    pub timeframe: String,
    /// A custom timeframe's end, `iso8601(6)`.
    pub expires_at: Option<String>,
    pub expected_grant_id: Option<i64>,
    pub return_to: Option<String>,
    pub return_id: Option<i64>,
    pub redirect_url: String,
}

impl Intent {
    pub fn to_json(&self) -> Map<String, Value> {
        let Value::Object(m) = json!({
            "bot_id": self.bot_id,
            "role": self.role.name(),
            "timeframe": self.timeframe,
            "expires_at": self.expires_at,
            "expected_grant_id": self.expected_grant_id,
            "return_to": self.return_to,
            "return_id": self.return_id,
            "redirect_url": self.redirect_url,
        }) else {
            return Map::new();
        };
        m
    }

    pub fn from_json(m: &Map<String, Value>) -> Result<Intent, AppError> {
        let string = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_string);
        let bad = || Unsupported("an unreadable bot role intent");
        Ok(Intent {
            bot_id: m
                .get("bot_id")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(bad)?,
            role: string("role")
                .as_deref()
                .and_then(Role::parse)
                .ok_or_else(bad)?,
            timeframe: string("timeframe").ok_or_else(bad)?,
            expires_at: string("expires_at"),
            expected_grant_id: m.get("expected_grant_id").and_then(Value::as_i64),
            return_to: string("return_to"),
            return_id: m.get("return_id").and_then(Value::as_i64),
            redirect_url: string("redirect_url").unwrap_or_default(),
        })
    }

    /// `Intent.prepare_locked`, taking the bot's lock itself (as
    /// `prepare` does): in a transaction.
    pub async fn prepare(
        conn: &mut PgConnection,
        state: &AppState,
        settings: &SiteSettings,
        bot_id: i32,
        role: Role,
        actor: (i32, bool),
        attributes: &Attributes,
    ) -> Result<Result<Intent, Refusal>, AppError> {
        let Some(bot) = Bot::lock(&mut *conn, bot_id).await? else {
            return Ok(Err(Refusal::NotFound));
        };
        let Some(manager) = Manager::load(&mut *conn, settings, actor.0, actor.1, true).await?
        else {
            return Ok(Err(Refusal::InvalidAccess));
        };
        let grants = grants_of(&mut *conn, bot.id).await?;
        let expected_grant_id = if manager.can_change(&bot, role, &grants) {
            grants.iter().find(|g| g.role() == role).map(|g| g.id)
        } else if manager.can_grant(&bot, role, &grants) {
            None
        } else {
            return Ok(Err(Refusal::InvalidAccess));
        };
        let end = match deadline(
            attributes.timeframe.as_deref(),
            attributes.expires_at.as_deref(),
            crate::clock::now(),
        ) {
            Ok(end) => end,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let timeframe = attributes.timeframe.clone().unwrap_or_default();
        let path = registered_path(
            &mut *conn,
            state,
            settings,
            &bot,
            manager.can_manage,
            attributes.return_to.as_deref(),
            attributes.return_id.as_deref(),
        )
        .await?;
        let registered = path.is_some();
        Ok(Ok(Intent {
            bot_id: bot.id,
            role,
            expires_at: end.filter(|_| timeframe == "custom").map(iso8601_6),
            timeframe,
            expected_grant_id,
            return_to: attributes.return_to.clone().filter(|_| registered),
            return_id: attributes
                .return_id
                .as_deref()
                .filter(|_| registered)
                .and_then(|id| id.parse().ok()),
            redirect_url: path.unwrap_or_else(|| bot_path(state, &bot)),
        }))
    }
}

/// How an admin grant was confirmed, with its token.
#[derive(Debug, Clone, Copy)]
pub struct Confirmed<'a> {
    pub method: confirmation::Method,
    pub token: &'a str,
}

/// `User::GrantBotRole`, in the caller's transaction, which a refusal
/// must roll back.
pub async fn grant(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    intent: &Intent,
    actor: (i32, bool),
    confirmed: Option<Confirmed<'_>>,
) -> Result<Result<Bot, Refusal>, AppError> {
    let role = intent.role;
    if role == Role::Admin && confirmed.is_none() {
        return Ok(Err(Refusal::InvalidAccess));
    }
    let Some(bot) = Bot::lock(&mut *conn, intent.bot_id).await? else {
        return Ok(Err(Refusal::NotFound));
    };
    let manager = match Manager::load(&mut *conn, settings, actor.0, actor.1, true).await? {
        Some(m) if m.can_manage => m,
        _ => return Ok(Err(Refusal::InvalidAccess)),
    };
    let grants = grants_of(&mut *conn, bot.id).await?;
    let existing = grants.iter().find(|g| g.role() == role);
    // matches_expected_grant, then can_apply_grant
    let allowed = match intent.expected_grant_id {
        Some(id) => {
            if !existing.is_some_and(|g| g.id == id && bot.has(role) && !g.due()) {
                return Ok(Err(Refusal::Stale));
            }
            manager.can_change(&bot, role, &grants)
        }
        None => {
            if bot.has(role) {
                return Ok(Err(Refusal::Stale));
            }
            manager.can_grant(&bot, role, &grants)
        }
    };
    if !allowed {
        return Ok(Err(Refusal::InvalidAccess));
    }
    if role == Role::Admin
        && let Some(c) = confirmed
        && !confirmation::is_latest(&mut *conn, bot.id, c.token, c.method).await?
    {
        return Ok(Err(Refusal::Expired));
    }
    let now = crate::clock::now().trunc_subsecs(6);
    let end = match deadline(Some(&intent.timeframe), intent.expires_at.as_deref(), now) {
        Ok(end) => end,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let changed = intent.expected_grant_id.is_some();
    let grant: Grant = if let Some(id) = intent.expected_grant_id {
        sqlx::query_as(&format!(
            "UPDATE bot_role_grants SET timeframe = $2, expires_at = $3, updated_at = clock_timestamp() \
             WHERE id = $1 RETURNING {GRANT_COLUMNS}"
        ))
        .bind(id)
        .bind(&intent.timeframe)
        .bind(end.map(|t| t.naive_utc()))
        .fetch_one(&mut *conn)
        .await?
    } else {
        // close_orphan
        if let Some(orphan) = existing {
            close(
                &mut *conn,
                state,
                &bot,
                orphan,
                SYSTEM_USER_ID,
                Reason::Orphaned,
            )
            .await?;
        }
        let created = sqlx::query_as(&format!(
            "INSERT INTO bot_role_grants (user_id, role, granted_by_id, timeframe, expires_at, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, clock_timestamp()) RETURNING {GRANT_COLUMNS}"
        ))
        .bind(bot.id)
        .bind(role.id())
        .bind(manager.id)
        .bind(&intent.timeframe)
        .bind(end.map(|t| t.naive_utc()))
        .bind(now.naive_utc())
        .fetch_one(&mut *conn)
        .await?;
        crate::roles::grant(&mut *conn, &state.i18n, bot.id, role.permission()).await?;
        saved(&mut *conn, state, bot.id).await?;
        created
    };
    // log_grant!
    let mut details = audit_details(&mut *conn, &state.i18n, &grant).await?;
    if changed {
        details.push(text(&state.i18n, "bot_roles.audit.changed"));
    }
    if let Some(c) = confirmed {
        details.push(text(
            &state.i18n,
            &format!("bot_roles.audit.confirmation.{}", c.method.name()),
        ));
    }
    let action = match role {
        Role::Admin => crate::roles::GRANT_ADMIN,
        Role::Moderator => crate::roles::GRANT_MODERATION,
    };
    log(
        &mut *conn,
        action,
        manager.id,
        bot.id,
        &details.join("\n"),
        None,
    )
    .await?;
    if role == Role::Admin {
        confirmation::invalidate(&mut *conn, bot.id).await?;
    }
    Ok(Ok(bot))
}

/// `User::RevokeBotRole`, in the caller's transaction, which a refusal
/// must roll back.
pub async fn revoke(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    bot_id: i32,
    role: Role,
    actor: (i32, bool),
    expected_grant_id: Option<i64>,
) -> Result<Result<(), Refusal>, AppError> {
    let Some(bot) = Bot::lock(&mut *conn, bot_id).await? else {
        return Ok(Err(Refusal::NotFound));
    };
    let manager = match Manager::load(&mut *conn, settings, actor.0, actor.1, true).await? {
        Some(m) if m.can_manage => m,
        _ => return Ok(Err(Refusal::InvalidAccess)),
    };
    let grants = grants_of(&mut *conn, bot.id).await?;
    let grant = grants.iter().find(|g| g.role() == role);
    if expected_grant_id.is_some_and(|id| grant.map(|g| g.id) != Some(id)) {
        return Ok(Err(Refusal::Stale));
    }
    let Some(grant) = grant.filter(|_| manager.can_revoke(&bot, role, &grants)) else {
        return Ok(Err(Refusal::InvalidAccess));
    };
    close(conn, state, &bot, grant, manager.id, Reason::Revoked).await?;
    Ok(Ok(()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    Expired,
    Revoked,
    Orphaned,
}

impl Reason {
    fn name(self) -> &'static str {
        match self {
            Reason::Expired => "expired",
            Reason::Revoked => "revoked",
            Reason::Orphaned => "orphaned",
        }
    }
}

/// What `save!` does after a change of the bot's flags: refresh_avatar and
/// index_search, whose row only a user never saved through a model lacks.
/// The avatar's job is queued again by each save, so a grant, which saves
/// once more after its groups, has it last and a revoke first.
async fn saved(conn: &mut PgConnection, state: &AppState, bot_id: i32) -> Result<(), AppError> {
    let settings =
        SiteSettings::load(&mut *conn, &state.site_setting_defs, &state.config.globals).await?;
    sqlx::query(
        "INSERT INTO user_avatars (user_id, created_at, updated_at) \
         SELECT $1, clock_timestamp(), clock_timestamp() \
         WHERE NOT EXISTS (SELECT 1 FROM user_avatars WHERE user_id = $1)",
    )
    .bind(bot_id)
    .execute(&mut *conn)
    .await?;
    crate::signup::refresh_gravatar(&mut *conn, &settings, bot_id).await?;
    let unindexed: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT username_lower, name FROM users u WHERE id = $1 \
         AND NOT EXISTS (SELECT 1 FROM user_search_data d WHERE d.user_id = u.id)",
    )
    .bind(bot_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((username, name)) = unindexed {
        crate::posting::search_index::index_user(
            &mut *conn,
            &settings,
            bot_id,
            &username,
            name.as_deref(),
        )
        .await?;
    }
    Ok(())
}

/// `close!`: the role gone with its grant, then the audit log, whose
/// failure only a revoke by an admin passes on.
async fn close(
    conn: &mut PgConnection,
    state: &AppState,
    bot: &Bot,
    grant: &Grant,
    actor: i32,
    reason: Reason,
) -> Result<(), AppError> {
    let role = grant.role();
    let revoked_at = crate::clock::now().trunc_subsecs(6);
    if bot.has(role) {
        saved(&mut *conn, state, bot.id).await?;
        crate::roles::revoke(&mut *conn, &state.i18n, bot.id, role.permission()).await?;
    }
    sqlx::query("DELETE FROM bot_role_grants WHERE id = $1")
        .bind(grant.id)
        .execute(&mut *conn)
        .await?;
    if role == Role::Admin {
        confirmation::invalidate(&mut *conn, bot.id).await?;
    }
    let mut savepoint = conn.begin().await?;
    match log_close(
        &mut savepoint,
        &state.i18n,
        grant,
        actor,
        reason,
        revoked_at,
    )
    .await
    {
        Ok(()) => savepoint.commit().await?,
        Err(e) if reason == Reason::Revoked => return Err(e),
        Err(e) => {
            savepoint.rollback().await?;
            tracing::warn!(
                "Failed to audit bot role cleanup (bot_role_grant_id: {}): {e}",
                grant.id
            );
        }
    }
    Ok(())
}

async fn log_close(
    conn: &mut PgConnection,
    i18n: &I18n,
    grant: &Grant,
    actor: i32,
    reason: Reason,
    revoked_at: DateTime<Utc>,
) -> Result<(), AppError> {
    let mut details = audit_details(&mut *conn, i18n, grant).await?;
    details.push(text(
        i18n,
        &format!("bot_roles.audit.reason.{}", reason.name()),
    ));
    let details = details.join("\n");
    let (action, audit) = match grant.role() {
        Role::Admin if reason != Reason::Orphaned => (
            crate::roles::REVOKE_ADMIN,
            Some(key_audit::on_close(&mut *conn, i18n, grant, revoked_at).await?),
        ),
        Role::Admin => (crate::roles::REVOKE_ADMIN, None),
        Role::Moderator => (crate::roles::REVOKE_MODERATION, None),
    };
    log(conn, action, actor, grant.user_id, &details, audit).await
}

/// StaffActionLogger's role logs with their details; an admin's revoke
/// has the keys' audit as its context and new value.
async fn log(
    conn: &mut PgConnection,
    action: i32,
    actor: i32,
    bot_id: i32,
    details: &str,
    audit: Option<(String, String)>,
) -> Result<(), AppError> {
    let (context, new_value) = audit.unzip();
    sqlx::query(
        "INSERT INTO user_histories (action, acting_user_id, target_user_id, details, context, new_value, \
                                     admin_only, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, TRUE, clock_timestamp(), clock_timestamp())",
    )
    .bind(action)
    .bind(actor)
    .bind(bot_id)
    .bind(details)
    .bind(context)
    .bind(new_value)
    .execute(conn)
    .await?;
    Ok(())
}

async fn audit_details(
    conn: &mut PgConnection,
    i18n: &I18n,
    grant: &Grant,
) -> Result<Vec<String>, AppError> {
    let granter: Option<String> = sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
        .bind(grant.granted_by_id)
        .fetch_optional(conn)
        .await?;
    let line = |key: &str, name: &str, value: &str| {
        i18n.t_with(&format!("bot_roles.audit.{key}"), &[(name, value)])
            .unwrap_or_default()
    };
    let mut out = vec![line(
        "timeframe",
        "timeframe",
        &text(i18n, &format!("bot_roles.timeframes.{}", grant.timeframe)),
    )];
    if let Some(t) = grant.expires_at {
        out.push(line(
            "ends",
            "date",
            &t.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        ));
    }
    out.push(line(
        "granted_by",
        "username",
        &granter.map_or_else(|| format!("#{}", grant.granted_by_id), |u| format!("@{u}")),
    ));
    Ok(out)
}

/// `BotRoleGrant.expire_or_clean_up!`
async fn expire_or_clean_up(
    conn: &mut PgConnection,
    state: &AppState,
    grant_id: i64,
    user_id: i32,
) -> Result<(), AppError> {
    let mut tx = conn.begin().await?;
    let bot: Option<Bot> = sqlx::query_as(&format!(
        "SELECT {BOT_COLUMNS} FROM users WHERE id = $1 FOR UPDATE"
    ))
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    match bot {
        Some(bot) => {
            let grants = grants_of(&mut tx, user_id).await?;
            if let Some(grant) = grants.iter().find(|g| g.id == grant_id) {
                let held = bot.has(grant.role());
                if !held || grant.due() {
                    let reason = if held {
                        Reason::Expired
                    } else {
                        Reason::Orphaned
                    };
                    close(&mut tx, state, &bot, grant, SYSTEM_USER_ID, reason).await?;
                }
            }
        }
        None => {
            sqlx::query("DELETE FROM bot_role_grants WHERE id = $1 AND user_id = $2")
                .bind(grant_id)
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// `BotRoleGrant.enforce_for_request!`: a staff bot's roles past their
/// end taken away before the request runs as it. None is InvalidAccess:
/// the bot is gone, or its roles cannot be taken away while read only.
pub async fn enforce_for_request(
    conn: &mut PgConnection,
    state: &AppState,
    user: SessionUser,
) -> Result<Option<SessionUser>, AppError> {
    if !(user.admin || user.moderator) || user.id > 0 || user.id == SYSTEM_USER_ID {
        return Ok(Some(user));
    }
    let due: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM bot_role_grants WHERE user_id = $1 AND expires_at <= $2 ORDER BY id",
    )
    .bind(user.id)
    .bind(crate::clock::now_naive())
    .fetch_all(&mut *conn)
    .await?;
    if !due.is_empty() {
        let mode = crate::readonly::mode(&mut *conn).await?;
        if mode.readonly || mode.postgres {
            return Ok(None);
        }
        for id in due {
            expire_or_clean_up(&mut *conn, state, id, user.id).await?;
        }
    }
    let impersonation_expires_at = user.impersonation_expires_at;
    Ok(SessionUser::load(&mut *conn, user.id)
        .await?
        .map(|fresh| SessionUser {
            impersonation_expires_at,
            ..fresh
        }))
}

/// `Jobs::ExpireBotRoles`: the grants past their end, then those whose
/// bot is gone or no longer has the role.
pub async fn expire(state: &AppState) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    for condition in [
        "g.expires_at <= now()",
        "(u.id IS NULL OR (g.role = 0 AND NOT u.admin) OR (g.role = 1 AND NOT u.moderator))",
    ] {
        let mut after = 0i64;
        loop {
            let batch: Vec<(i64, i32)> = sqlx::query_as(&format!(
                "SELECT g.id, g.user_id FROM bot_role_grants g LEFT JOIN users u ON u.id = g.user_id \
                 WHERE {condition} AND g.id > $1 ORDER BY g.id LIMIT {BATCH}"
            ))
            .bind(after)
            .fetch_all(&mut *conn)
            .await?;
            let Some((last, _)) = batch.last() else {
                break;
            };
            after = *last;
            for (id, user_id) in batch {
                if let Err(e) = expire_or_clean_up(&mut conn, state, id, user_id).await {
                    tracing::warn!(
                        "Failed to expire bot role grant (bot_role_grant_id: {id}): {e}"
                    );
                }
            }
        }
    }
    Ok(())
}

/// `BotRoleStateSerializer`, for a guardian who `can_view_bot_roles?`;
/// `pending` is the email confirmation's summary.
pub async fn state_json(
    conn: &mut PgConnection,
    bot: &Bot,
    manager: Option<&Manager>,
    pending: Option<Value>,
) -> Result<Value, AppError> {
    let grants = grants_of(&mut *conn, bot.id).await?;
    let mut out = Map::new();
    for role in Role::ALL {
        let held = bot.has(role);
        let grant = grants.iter().find(|g| held && g.role() == role);
        let mut s = Map::new();
        s.insert(
            "state".into(),
            json!(match (grant, held) {
                (Some(_), _) => "managed",
                (None, true) => "unmanaged",
                (None, false) => "absent",
            }),
        );
        if let Some(g) = grant {
            let granter: Option<(i32, String)> =
                sqlx::query_as("SELECT id, username FROM users WHERE id = $1")
                    .bind(g.granted_by_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            s.insert("timeframe".into(), json!(g.timeframe));
            s.insert("overdue".into(), json!(g.due()));
            s.insert(
                "expires_at".into(),
                json!(g.expires_at.map(crate::topic_list::time_json)),
            );
            s.insert(
                "granted_at".into(),
                json!(crate::topic_list::time_json(g.created_at)),
            );
            s.insert(
                "granted_by".into(),
                json!(granter.map(|(id, username)| json!({ "id": id, "username": username }))),
            );
        }
        if role == Role::Admin {
            let audit = match grant {
                Some(g) => Some(key_audit::summary(&mut *conn, g, crate::clock::now()).await?),
                None => key_audit::last_for(&mut *conn, bot.id).await?,
            };
            if let Some(audit) = audit {
                s.insert("key_audit".into(), audit);
            }
        }
        s.insert(
            "pending".into(),
            match role {
                Role::Admin => json!(pending),
                Role::Moderator => Value::Null,
            },
        );
        let can = |f: fn(&Manager, &Bot, Role, &[Grant]) -> bool| {
            json!(manager.is_some_and(|m| f(m, bot, role, &grants)))
        };
        s.insert("can_grant".into(), can(Manager::can_grant));
        s.insert("can_change".into(), can(Manager::can_change));
        s.insert("can_revoke".into(), can(Manager::can_revoke));
        out.insert(role.name().into(), Value::Object(s));
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("time")
            .with_timezone(&Utc)
    }

    #[test]
    fn deadlines() {
        let now = at("2026-01-31T10:00:00Z");
        let end = |t, c| deadline(Some(t), c, now);
        assert_eq!(end("month", None), Ok(Some(at("2026-02-28T10:00:00Z"))));
        assert_eq!(end("forever", None), Ok(None));
        assert_eq!(
            end("custom", Some("2026-02-01T12:00:00+02:00")),
            Ok(Some(at("2026-02-01T10:00:00Z")))
        );
        for bad in [
            None,
            Some("2026-02-01T12:00:00"),
            Some("2026-01-31T10:00:00Z"),
            Some("soon"),
        ] {
            assert_eq!(end("custom", bad), Err(Refusal::InvalidDeadline), "{bad:?}");
        }
        assert_eq!(
            end("year", None),
            Err(Refusal::InvalidParameters("timeframe"))
        );
    }
}
