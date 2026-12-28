//! External bot agents: `AiBot::ExternalBotConnection`'s stored keys and
//! disconnection (lib/ai_bot/external_bot_connection.rb),
//! ExternalAiAgentSerializer's setups, and `AiBot::BotFeature`, what the
//! editor says of the AI bot itself (lib/ai_bot/bot_feature.rb).

use std::collections::{BTreeSet, HashMap};

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::ai_agent::{self, AiAgent};
use super::catalog;
use crate::bot_roles::{self, Bot, confirmation};
use crate::guardian::Guardian;
use crate::plugins::ai::PLUGIN_NAME;
use crate::site_settings::SiteSettings;
use crate::topic_list::time_json;
use crate::{AppError, AppState, Unsupported};

/// The agent's page, as a role's `return_to` names it.
const DESTINATION: &str = "ai_external_agent";
const ANONYMOUS_USERS: i32 = 4;

fn store_key(agent_id: i64) -> String {
    format!("external_agent_api_keys:{agent_id}")
}

fn instructions_copied_key(agent_id: i64) -> String {
    format!("external_agent_instructions_copied:{agent_id}")
}

/// `PluginStore.set`
async fn store_set(
    conn: &mut PgConnection,
    key: &str,
    type_name: &str,
    value: &str,
) -> Result<(), sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE plugin_store_rows SET type_name = $3, value = $4 WHERE plugin_name = $1 AND key = $2",
    )
    .bind(PLUGIN_NAME)
    .bind(key)
    .bind(type_name)
    .bind(value)
    .execute(&mut *conn)
    .await?;
    if updated.rows_affected() == 0 {
        sqlx::query(
            "INSERT INTO plugin_store_rows (plugin_name, key, type_name, value) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(PLUGIN_NAME)
        .bind(key)
        .bind(type_name)
        .bind(value)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// `key_ids`: the keys generated for the agent.
async fn key_ids(conn: &mut PgConnection, agent_id: i64) -> Result<Vec<i32>, AppError> {
    let value: Option<Option<String>> = sqlx::query_scalar(
        "SELECT value FROM plugin_store_rows WHERE plugin_name = $1 AND key = $2",
    )
    .bind(PLUGIN_NAME)
    .bind(store_key(agent_id))
    .fetch_optional(conn)
    .await?;
    parse_ids(value.flatten().as_deref())
}

fn parse_ids(value: Option<&str>) -> Result<Vec<i32>, AppError> {
    match value {
        None => Ok(Vec::new()),
        Some(text) => Ok(serde_json::from_str(text)
            .map_err(|_| Unsupported("an external agent's API keys not stored as a list"))?),
    }
}

/// `record_api_key!`
pub async fn record_api_key(
    conn: &mut PgConnection,
    agent_id: i64,
    key_id: i32,
) -> Result<(), AppError> {
    let mut ids = key_ids(&mut *conn, agent_id).await?;
    ids.push(key_id);
    store_set(conn, &store_key(agent_id), "JSON", &json!(ids).to_string()).await?;
    Ok(())
}

/// `mark_instructions_copied!`, for an external agent.
pub async fn mark_instructions_copied(
    conn: &mut PgConnection,
    agent_id: i64,
) -> Result<(), AppError> {
    store_set(
        conn,
        &instructions_copied_key(agent_id),
        "TrueClass",
        "true",
    )
    .await?;
    Ok(())
}

/// `api_key_attributes`' description.
pub fn api_key_description(i18n: &crate::i18n::I18n, name: &str) -> String {
    let text = crate::plugins::ai::t(
        i18n,
        "discourse_ai.ai_bot.agents.api_key_description",
        &[("name", name)],
    );
    if text.chars().count() <= 255 {
        return text;
    }
    text.chars().take(252).collect::<String>() + "..."
}

/// What `disconnect!` is asked to undo.
pub struct Disconnect {
    pub revoke_api_keys: bool,
    pub revoke_roles: bool,
    pub cancel_pending_admin: bool,
}

/// Why it was not disconnected.
pub enum Refused {
    /// `bot_roles.browser_required`
    BrowserRequired,
    /// `BotRoleGrant::StaleGrant`
    Stale,
    InvalidAccess,
    /// RecordNotDestroyed
    Errors(Vec<String>),
}

/// `disconnect!`: the bot's granted roles and generated keys taken back
/// when asked, its pending admin request from this agent's page dropped,
/// and the agent gone. The bot's account stays. In the caller's
/// transaction, which a refusal must roll back; the default allowed IPs'
/// check is due after it when true.
pub async fn disconnect(
    conn: &mut PgConnection,
    state: &AppState,
    settings: &SiteSettings,
    guardian: &Guardian,
    actor: i32,
    agent: &mut AiAgent,
    options: &Disconnect,
) -> Result<Result<bool, Refused>, AppError> {
    ai_agent::lock_and_reload(&mut *conn, agent).await?;
    let bot: Option<i32> = sqlx::query_scalar("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(agent.user_id)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(bot_id) = bot {
        if options.revoke_roles {
            // bot_role_api_request?
            if guardian.is_delegated() {
                return Ok(Err(Refused::BrowserRequired));
            }
            let account = Bot::find(&mut *conn, bot_id)
                .await?
                .ok_or(Unsupported("a bot gone while locked"))?;
            for grant in bot_roles::grants_of(&mut *conn, bot_id).await? {
                if !account.has(grant.role()) {
                    continue;
                }
                let revoked = bot_roles::revoke(
                    &mut *conn,
                    state,
                    settings,
                    bot_id,
                    grant.role(),
                    (actor, bot_roles::browser(guardian)),
                    Some(grant.id),
                )
                .await?;
                match revoked {
                    Ok(()) => {}
                    Err(bot_roles::Refusal::Stale) => return Ok(Err(Refused::Stale)),
                    Err(_) => return Ok(Err(Refused::InvalidAccess)),
                }
            }
        }
        if options.cancel_pending_admin {
            confirmation::invalidate_at(&mut *conn, bot_id, DESTINATION, agent.id).await?;
        }
    }
    if let Err(errors) = ai_agent::destroy(&mut *conn, &state.i18n, agent).await? {
        return Ok(Err(Refused::Errors(errors)));
    }
    let mut default_ips = false;
    if options.revoke_api_keys {
        let ids = key_ids(&mut *conn, agent.id).await?;
        let keys: Vec<(i32, String, bool)> = sqlx::query_as(
            "SELECT id, truncated_key, allowed_ips_include_default FROM api_keys \
             WHERE revoked_at IS NULL AND (expires_at IS NULL OR expires_at > $3) \
             AND user_id IS NOT DISTINCT FROM $1 AND id = ANY($2) ORDER BY id FOR UPDATE",
        )
        .bind(agent.user_id)
        .bind(&ids)
        .bind(crate::clock::now_naive())
        .fetch_all(&mut *conn)
        .await?;
        for (id, truncated, include_default) in keys {
            sqlx::query(
                "UPDATE api_keys SET revoked_at = now, updated_at = now \
                 FROM clock_timestamp() AS now WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *conn)
            .await?;
            crate::admin::routes::api_keys::log_revoked(state, &mut *conn, actor, &truncated, true)
                .await?;
            default_ips |= include_default;
        }
    }
    sqlx::query("DELETE FROM plugin_store_rows WHERE plugin_name = $1 AND key = ANY($2)")
        .bind(PLUGIN_NAME)
        .bind(vec![store_key(agent.id), instructions_copied_key(agent.id)])
        .execute(&mut *conn)
        .await?;
    Ok(Ok(default_ips))
}

/// `BotFeature#allowed_groups`: who may use the AI bot.
pub async fn allowed_groups(
    conn: &mut PgConnection,
    settings: &SiteSettings,
) -> Result<Vec<Value>, AppError> {
    let ids: Vec<i32> = settings
        .group_ids("ai_bot_allowed_groups")?
        .into_iter()
        .filter_map(|id| i32::try_from(id).ok())
        .collect();
    Ok(groups(conn, &ids)
        .await?
        .into_iter()
        .map(|(id, name, full_name)| json!({ "id": id, "name": name, "full_name": full_name }))
        .collect())
}

async fn groups(
    conn: &mut PgConnection,
    ids: &[i32],
) -> Result<Vec<(i32, String, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, name, full_name FROM groups WHERE id = ANY($1) AND id <> $2 ORDER BY id",
    )
    .bind(ids)
    .bind(ANONYMOUS_USERS)
    .fetch_all(conn)
    .await
}

/// `automatic_user_provisioning_enabled?`
fn feature_enabled(settings: &SiteSettings) -> Result<bool, AppError> {
    Ok(settings.get("discourse_ai_enabled")?.truthy() && settings.get("ai_bot_enabled")?.truthy())
}

/// The built-in agents' `required_tools`.
fn required_tools(class: &str) -> &'static [&'static str] {
    match class {
        "DiscourseAi::Agents::Artist" => &["Image"],
        "DiscourseAi::Agents::Designer" => &["CreateImage", "EditImage"],
        "DiscourseAi::Agents::Discover" => &["Search"],
        "DiscourseAi::Agents::Researcher" => &["Google"],
        "DiscourseAi::Agents::WebArtifactCreator" => {
            &["CreateArtifact", "UpdateArtifact", "ReadArtifact"]
        }
        _ => &[],
    }
}

/// `required_tools_available?`: a system agent only with the tools it
/// cannot do without.
pub fn required_tools_available(agent: &AiAgent, tools: &[&'static catalog::ToolDef]) -> bool {
    !agent.system
        || ai_agent::system_agent(agent.id).is_some_and(|class| {
            required_tools(&class.class)
                .iter()
                .all(|id| tools.iter().any(|t| t.id == *id))
        })
}

/// `BotFeature#as_json`: whether the AI bot is on, and while it is off
/// what turning it on would do.
pub async fn bot_feature(
    conn: &mut PgConnection,
    settings: &SiteSettings,
) -> Result<Value, AppError> {
    let enabled = feature_enabled(settings)?;
    let mut out = Map::new();
    out.insert("enabled".into(), json!(enabled));
    out.insert(
        "sidebar_link".into(),
        json!(settings.get("ai_bot_add_to_community_section")?.truthy()),
    );
    if enabled {
        return Ok(Value::Object(out));
    }
    let agents: Vec<AiAgent> = AiAgent::ordered(&mut *conn)
        .await?
        .into_iter()
        .filter(|a| a.enabled && !a.external_bot)
        .collect();
    let users: Vec<i32> = sqlx::query_scalar("SELECT id FROM users WHERE id = ANY($1)")
        .bind(agents.iter().filter_map(|a| a.user_id).collect::<Vec<_>>())
        .fetch_all(&mut *conn)
        .await?;
    let has_user = |a: &AiAgent| a.user_id.is_some_and(|id| users.contains(&id));
    let image_tools = catalog::custom_image_tools_exist(&mut *conn).await?;
    let tools = catalog::all_available_tools(settings, image_tools)?;
    // enabled_llm_agents_for_personal_messages, with the groups of each
    let mut talkers: Vec<(&AiAgent, BTreeSet<i32>)> = Vec::new();
    for agent in &agents {
        if !agent.allow_personal_messages || !(has_user(agent) || agent.provisions_bot_user()) {
            continue;
        }
        if required_tools_available(agent, &tools) {
            let ids = agent.effective_allowed_group_ids(settings)?;
            talkers.push((agent, ids.into_iter().collect()));
        }
    }
    let mut counts: HashMap<i32, usize> = HashMap::new();
    for id in talkers.iter().flat_map(|(_, ids)| ids) {
        *counts.entry(*id).or_default() += 1;
    }
    let mut agent_groups = groups(&mut *conn, &counts.keys().copied().collect::<Vec<_>>()).await?;
    agent_groups.sort_by_key(|(id, _, _)| (std::cmp::Reverse(counts[id]), *id));
    let shared: Vec<&AiAgent> = talkers
        .iter()
        .filter(|(_, ids)| agent_groups.iter().any(|(id, _, _)| ids.contains(id)))
        .map(|(agent, _)| *agent)
        .collect();

    // model_names
    let default_model = settings.get("ai_default_llm_model")?.to_s().to_string();
    let default_model =
        (!crate::ruby::is_blank(&default_model)).then(|| crate::ruby::to_i(&default_model));
    let mut model_ids: Vec<i64> = shared
        .iter()
        .filter_map(|a| {
            a.default_llm_id
                .or(default_model.filter(|_| !a.force_default_llm))
        })
        .collect();
    if shared.iter().any(|a| !a.force_default_llm) {
        model_ids.extend(crate::plugins::ai::usage::enabled_chat_bot_ids(settings)?);
    }
    let models: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT DISTINCT display_name FROM llm_models WHERE id = ANY($1) ORDER BY display_name",
    )
    .bind(&model_ids)
    .fetch_all(&mut *conn)
    .await?;

    // `ai_bot_enabled || can_enable_setting?`: the setting has no validator.
    out.insert("can_enable".into(), json!(true));
    out.insert(
        "allowed_groups".into(),
        Value::Array(allowed_groups(&mut *conn, settings).await?),
    );
    out.insert("ai_agents".into(), json!(shared.len()));
    out.insert(
        "agent_groups".into(),
        agent_groups
            .iter()
            .map(|(id, name, full_name)| {
                json!({ "id": id, "name": name, "full_name": full_name, "count": counts[id] })
            })
            .collect(),
    );
    out.insert(
        "bot_accounts_to_create".into(),
        json!(
            agents
                .iter()
                .filter(|a| !has_user(a) && a.provisions_bot_user())
                .count()
        ),
    );
    out.insert("models".into(), json!(models));
    out.insert(
        "header_button".into(),
        json!(settings.get("ai_bot_add_to_header")?.truthy()),
    );
    Ok(Value::Object(out))
}

/// ExternalAiAgentSerializer's `setup` (`setup_for`), with the bot's
/// roles on the agent's own page.
pub async fn setup(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    agent: &AiAgent,
    site_groups: &[Value],
    include_bot_roles: bool,
) -> Result<Value, AppError> {
    let tracked: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT key, value FROM plugin_store_rows WHERE plugin_name = $1 AND key = ANY($2)",
    )
    .bind(PLUGIN_NAME)
    .bind(vec![store_key(agent.id), instructions_copied_key(agent.id)])
    .fetch_all(&mut *conn)
    .await?;
    let stored = |key: String| {
        tracked
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.as_deref())
    };
    let generated = parse_ids(stored(store_key(agent.id)))?;
    // An agent without a bot has no keys: none are its own.
    let keys: Vec<(i32, Option<i32>, Option<chrono::NaiveDateTime>)> = sqlx::query_as(
        "SELECT id, scope_mode, last_used_at FROM api_keys WHERE user_id = $1 \
         AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > $2)",
    )
    .bind(agent.user_id)
    .bind(crate::clock::now_naive())
    .fetch_all(&mut *conn)
    .await?;
    let global = keys.iter().filter(|(_, mode, _)| *mode == Some(0)).count();
    let last_posted_at: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
        "SELECT MAX(created_at) FROM posts WHERE user_id = $1 AND created_at >= $2 \
         AND deleted_at IS NULL",
    )
    .bind(agent.user_id)
    .bind(agent.created_at)
    .fetch_one(&mut *conn)
    .await?;
    let trust_level: Option<i32> =
        sqlx::query_scalar("SELECT trust_level FROM users WHERE id = $1")
            .bind(agent.user_id)
            .fetch_optional(&mut *conn)
            .await?;
    let enabled = feature_enabled(settings)?;
    let available = ai_agent::interactive_speaker(&mut *conn, agent, true).await?;
    let site_ids: Vec<i64> = site_groups
        .iter()
        .filter_map(|g| g["id"].as_i64())
        .collect();
    let agent_ids: Vec<i64> = agent
        .effective_allowed_group_ids(settings)?
        .into_iter()
        .map(i64::from)
        .collect();
    let can_talk = enabled
        && available
        && global > 0
        && agent.enabled
        && agent.allow_personal_messages
        && guardian.in_any_groups(settings, &site_ids)?
        && guardian.in_any_groups(settings, &agent_ids)?;
    let mut out = Map::new();
    out.insert("feature_enabled".into(), json!(enabled));
    out.insert("bot_available".into(), json!(available));
    out.insert("can_talk".into(), json!(can_talk));
    out.insert("trust_level".into(), json!(trust_level));
    out.insert(
        "last_posted_at".into(),
        json!(last_posted_at.map(time_json)),
    );
    out.insert("site_groups".into(), json!(site_groups));
    out.insert(
        "api_keys".into(),
        json!({
            "active": keys.len(),
            "global": global,
            "last_used_at": keys.iter().filter_map(|(_, _, t)| *t).max().map(time_json),
        }),
    );
    out.insert(
        "generated_keys".into(),
        json!(
            keys.iter()
                .filter(|(id, _, _)| generated.contains(id))
                .count()
        ),
    );
    out.insert(
        "instructions_copied".into(),
        json!(stored(instructions_copied_key(agent.id)) == Some("true")),
    );
    if include_bot_roles
        && guardian.is_admin()
        && let Some(id) = agent.user_id
        && let Some(bot) = Bot::find(&mut *conn, id).await?.filter(Bot::eligible)
    {
        // can_view_bot_roles?
        let pending = confirmation::pending(&mut *conn, settings, &bot).await?;
        let here = pending
            .as_ref()
            .is_some_and(|c| c.at_destination(DESTINATION, agent.id));
        let two_factor = pending.as_ref().is_some_and(|c| c.two_factor());
        let email = match &pending {
            Some(c) => c.email_summary(&mut *conn).await?,
            None => None,
        };
        let emailed = email.is_some();
        let manager = bot_roles::Manager::of(&mut *conn, settings, guardian).await?;
        out.insert(
            "bot_roles".into(),
            bot_roles::state_json(&mut *conn, &bot, manager.as_ref(), email).await?,
        );
        out.insert("pending_admin_confirmation".into(), json!(here && emailed));
        out.insert(
            "unfinished_admin_verification".into(),
            json!(here && two_factor),
        );
    }
    Ok(Value::Object(out))
}

/// `bot_candidates`: the bots an external agent may be connected to, with
/// the agent that has each.
pub async fn candidates(
    conn: &mut PgConnection,
    urls: &crate::url::Urls<'_>,
) -> Result<Vec<Value>, AppError> {
    let ids: Vec<i32> = sqlx::query_scalar(
        "SELECT id FROM users WHERE id <= 0 AND id <> -1 AND interactive_bot AND active \
         AND NOT admin AND NOT moderator \
         AND id NOT IN (SELECT user_id FROM llm_models WHERE user_id IS NOT NULL) \
         ORDER BY username_lower",
    )
    .fetch_all(&mut *conn)
    .await?;
    let agents: HashMap<i32, String> =
        sqlx::query_as("SELECT user_id, name FROM ai_agents WHERE user_id = ANY($1) ORDER BY id")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    let with_key: Vec<i32> = sqlx::query_scalar(
        "SELECT DISTINCT user_id FROM api_keys WHERE user_id = ANY($1) AND revoked_at IS NULL \
         AND (expires_at IS NULL OR expires_at > $2)",
    )
    .bind(&ids)
    .bind(crate::clock::now_naive())
    .fetch_all(&mut *conn)
    .await?;
    let mut out = crate::plugins::policy::basic_users(&mut *conn, urls, &ids).await?;
    for user in &mut out {
        let id = user["id"].as_i64().and_then(|id| i32::try_from(id).ok());
        if let (Some(id), Some(user)) = (id, user.as_object_mut()) {
            user.insert("has_api_key".into(), json!(with_key.contains(&id)));
            user.insert("agent_name".into(), json!(agents.get(&id)));
        }
    }
    Ok(out)
}
