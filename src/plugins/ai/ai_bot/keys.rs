//! What the bot adds to serializers (`add_to_serializer` in
//! lib/ai_bot/entry_point.rb), and the condition that keeps its
//! conversations out of the inbox. Chat messages' keys are chat's
//! (ROADMAP 202b7).

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::conversation_route::{agents_for, external_for_conversation, may_use, topic_field};
use super::{
    POST_AI_AGENT_ID_FIELD, POST_AI_LLM_MODEL_ID_FIELD, POST_AI_LLM_NAME_FIELD,
    TOPIC_AI_AGENT_ID_FIELD, TOPIC_AI_BOT_PM_FIELD, TOPIC_AI_LLM_MODEL_ID_FIELD,
};
use crate::AppError;
use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::plugins::ai::agents::ai_agent::{self, AiAgent, MAX_AGENTS_PER_SITE};
use crate::plugins::ai::enabled;
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::usage::enabled_chat_bot_ids;
use crate::site_settings::{SettingError, SiteSettings};

/// `Group::AUTO_GROUPS[:anonymous_users]`
const ANONYMOUS_USERS: i64 = 4;

/// `not_bot_pm_sql`, over `topics`: for the personal inbox's lists
/// (`private_messages_personal_inbox_query`) and its counts
/// (`private_message_topic_tracking_state_filters`). None while the bot
/// is off.
pub fn not_bot_pm_sql(settings: &SiteSettings) -> Result<Option<String>, SettingError> {
    let on =
        settings.get("discourse_ai_enabled")?.truthy() && settings.get("ai_bot_enabled")?.truthy();
    Ok(on.then(|| {
        format!(
            "(NOT EXISTS (SELECT 1 FROM topic_custom_fields tcf_pm_inbox \
             WHERE tcf_pm_inbox.topic_id = topics.id \
             AND tcf_pm_inbox.name = '{TOPIC_AI_BOT_PM_FIELD}' \
             AND tcf_pm_inbox.value = 't'))"
        )
    }))
}

/// The topic view's: `is_bot_pm`, `ai_agent_id`, `ai_llm_model_id` and
/// `ai_agent_name`.
pub async fn topic_view_keys(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
    topic_id: i32,
    out: &mut Map<String, Value>,
) -> Result<(), AppError> {
    if !enabled(settings)? {
        return Ok(());
    }
    let private_message = out.get("archetype").and_then(Value::as_str) == Some("private_message");
    if private_message
        && topic_field(&mut *conn, topic_id, TOPIC_AI_BOT_PM_FIELD)
            .await?
            .is_some()
    {
        out.insert("is_bot_pm".into(), json!(true));
    }
    if !settings.get("ai_bot_enabled")?.truthy() {
        return Ok(());
    }
    let agent_id = topic_field(&mut *conn, topic_id, TOPIC_AI_AGENT_ID_FIELD).await?;
    if let Some(id) = &agent_id {
        out.insert("ai_agent_id".into(), json!(crate::ruby::to_i(id)));
    }
    if let Some(id) = topic_field(&mut *conn, topic_id, TOPIC_AI_LLM_MODEL_ID_FIELD).await? {
        out.insert("ai_llm_model_id".into(), json!(crate::ruby::to_i(&id)));
    }
    if private_message {
        let mut name = None;
        if let Some(id) = agent_id.map(|id| crate::ruby::to_i(&id)) {
            name = external_for_conversation(&mut *conn, settings, guardian, id)
                .await?
                .map(|a| a.name);
            if name.is_none() {
                name = agents_for(&mut *conn, settings, guardian)
                    .await?
                    .iter()
                    .find(|a| a.id == id)
                    .map(|a| a.localized_name(i18n));
            }
        }
        if name.is_none() {
            name = topic_field(conn, topic_id, "ai_agent").await?;
        }
        out.insert("ai_agent_name".into(), json!(name));
    }
    Ok(())
}

/// The fields of a page's posts by bots.
#[derive(Debug, Default)]
pub struct PostsData {
    fields: HashMap<(i32, &'static str), String>,
    names: HashMap<i64, String>,
}

impl PostsData {
    /// None with the plugin off.
    pub async fn load(
        conn: &mut PgConnection,
        settings: &SiteSettings,
        post_ids: &[i32],
    ) -> Result<Option<PostsData>, AppError> {
        if !enabled(settings)? {
            return Ok(None);
        }
        const NAMES: [&str; 3] = [
            POST_AI_LLM_NAME_FIELD,
            POST_AI_LLM_MODEL_ID_FIELD,
            POST_AI_AGENT_ID_FIELD,
        ];
        let rows: Vec<(i32, String, Option<String>)> = sqlx::query_as(
            "SELECT f.post_id, f.name, f.value FROM post_custom_fields f \
             JOIN posts p ON p.id = f.post_id \
             WHERE f.post_id = ANY($1) AND f.name = ANY($2) AND COALESCE(p.user_id, 0) <= 0 \
             ORDER BY f.id",
        )
        .bind(post_ids)
        .bind(NAMES)
        .fetch_all(&mut *conn)
        .await?;
        let mut data = PostsData::default();
        for (post_id, name, value) in rows {
            if let Some(name) = NAMES.into_iter().find(|n| *n == name)
                && let Some(value) = value.filter(|v| !crate::ruby::is_blank(v))
            {
                data.fields.entry((post_id, name)).or_insert(value);
            }
        }
        let ids: Vec<i64> = data
            .fields
            .iter()
            .filter(|((_, name), _)| *name == POST_AI_AGENT_ID_FIELD)
            .map(|(_, id)| crate::ruby::to_i(id))
            .collect();
        if !ids.is_empty() {
            data.names = sqlx::query_as("SELECT id, name FROM ai_agents WHERE id = ANY($1)")
                .bind(&ids)
                .fetch_all(conn)
                .await?
                .into_iter()
                .collect();
        }
        Ok(Some(data))
    }

    /// `llm_name`, `ai_llm_model_id`, `ai_agent_id` and `ai_agent_name`.
    pub fn post_keys(&self, post_id: i32, out: &mut Map<String, Value>) {
        if let Some(name) = self.fields.get(&(post_id, POST_AI_LLM_NAME_FIELD)) {
            out.insert("llm_name".into(), json!(name));
        }
        if let Some(id) = self.fields.get(&(post_id, POST_AI_LLM_MODEL_ID_FIELD)) {
            out.insert("ai_llm_model_id".into(), json!(crate::ruby::to_i(id)));
        }
        if let Some(id) = self.fields.get(&(post_id, POST_AI_AGENT_ID_FIELD)) {
            let id = crate::ruby::to_i(id);
            out.insert("ai_agent_id".into(), json!(id));
            out.insert("ai_agent_name".into(), json!(self.names.get(&id)));
        }
    }
}

/// `AiAgent.agent_users(user:)`: the enabled agents with a user to speak
/// as (one the bot may speak as, for an external one) that the viewer may
/// use, with that user's name.
async fn agent_users(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<Vec<(AiAgent, i32, String)>, AppError> {
    // In the table's order, as Rails lists them.
    let agents: Vec<AiAgent> = sqlx::query_as(&format!(
        "SELECT {} FROM ai_agents WHERE enabled AND user_id IS NOT NULL ORDER BY id",
        ai_agent::COLUMNS
    ))
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<i32> = agents.iter().filter_map(|a| a.user_id).collect();
    let names: HashMap<i32, String> =
        sqlx::query_as("SELECT id, username_lower FROM users WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    let mut out = Vec::new();
    for agent in agents {
        let Some((user_id, name)) = agent
            .user_id
            .and_then(|id| names.get(&id).map(|name| (id, name.clone())))
        else {
            continue;
        };
        if agent.external_bot && !ai_agent::interactive_speaker(&mut *conn, &agent, true).await? {
            continue;
        }
        if may_use(guardian, settings, &agent)? {
            out.push((agent, user_id, name));
        }
    }
    Ok(out)
}

/// `EntryPoint.available_agents(user)`: the agents the viewer may talk to
/// and the user each speaks as, in the site's order.
pub async fn enabled_agents(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<Vec<(AiAgent, i32, String)>, AppError> {
    let users = agent_users(&mut *conn, settings, guardian).await?;
    if users.is_empty() {
        return Ok(users);
    }
    let usable = agents_for(&mut *conn, settings, guardian).await?;
    let mut listed = Vec::new();
    for record in AiAgent::ordered(conn)
        .await?
        .into_iter()
        .take(MAX_AGENTS_PER_SITE as usize)
    {
        if !record.enabled || !record.external_bot && !usable.iter().any(|a| a.id == record.id) {
            continue;
        }
        if let Some(found) = users.iter().find(|(a, _, _)| a.id == record.id) {
            listed.push(found.clone());
        }
    }
    Ok(listed)
}

/// The current user's: `ai_enabled_agents`, `can_debug_ai_bot_conversations`,
/// `ai_available_llm_models`, `ai_enabled_chat_bots` and
/// `can_share_ai_bot_conversations`.
pub async fn current_user_keys(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
    out: &mut Map<String, Value>,
) -> Result<(), AppError> {
    let users = agent_users(&mut *conn, settings, guardian).await?;
    let default_llm = !crate::ruby::is_blank(&settings.get("ai_default_llm_model")?.to_s());
    let has_default = |a: &AiAgent| !a.external_bot && (a.default_llm_id.is_some() || default_llm);

    // available_agents
    let model_names: HashMap<i64, Option<String>> =
        sqlx::query_as("SELECT id, display_name FROM llm_models")
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    let mut agents = Vec::new();
    for (agent, user_id, username) in enabled_agents(&mut *conn, settings, guardian).await? {
        // An external bot is the record itself; the rest are classes, a
        // system one with its translated name.
        let (name, description) = if agent.external_bot {
            (agent.name.clone(), agent.description.clone())
        } else {
            (
                agent.localized_name(i18n),
                agent.localized_description(i18n),
            )
        };
        let default_name = agent.default_llm_id.and_then(|id| model_names.get(&id));
        agents.push(json!({
            "id": agent.id,
            "user_id": user_id,
            "name": name,
            "description": description,
            "default_llm_id": agent.default_llm_id,
            "default_llm_name": default_name,
            "external_bot": agent.external_bot,
            "has_default_llm": has_default(&agent),
            "force_default_llm": agent.force_default_llm,
            "username": username,
            "allow_personal_messages": agent.allow_personal_messages,
        }));
    }
    out.insert("ai_enabled_agents".into(), Value::Array(agents));

    if settings.get("ai_bot_enabled")?.truthy() {
        if guardian.in_setting_groups(settings, "ai_bot_debugging_allowed_groups")? {
            out.insert("can_debug_ai_bot_conversations".into(), json!(true));
        }
        if guardian.in_setting_groups(settings, "ai_bot_allowed_groups")? {
            out.insert(
                "ai_available_llm_models".into(),
                available_llm_models(conn, settings).await?,
            );
            let bots: Vec<Value> = users
                .iter()
                .map(|(agent, user_id, username)| {
                    json!({
                        "id": user_id,
                        "agent_id": agent.id,
                        "username": username,
                        "external_bot": agent.external_bot,
                        "has_default_llm": has_default(agent),
                        "force_default_llm": agent.force_default_llm,
                        "is_agent": true,
                    })
                })
                .collect();
            out.insert("ai_enabled_chat_bots".into(), Value::Array(bots));
        }
    }
    out.insert(
        "can_share_ai_bot_conversations".into(),
        json!(guardian.in_setting_groups(settings, "ai_bot_public_sharing_allowed_groups")?),
    );
    Ok(())
}

/// `EntryPoint.available_llm_models`
async fn available_llm_models(
    conn: &mut PgConnection,
    settings: &SiteSettings,
) -> Result<Value, AppError> {
    let ids = enabled_chat_bot_ids(settings)?;
    if ids.is_empty() {
        return Ok(json!([]));
    }
    let models = LlmModel::all_by_display_name(conn).await?;
    let list = models
        .iter()
        .filter(|m| ids.contains(&m.id))
        .map(|m| {
            // agent_image_capable?
            let delegated = m.delegated_vision_configured()
                && m.vision_llm_model_id
                    .and_then(|id| models.iter().find(|v| v.id == id))
                    .is_some_and(|v| v.native_vision() && v.vision_llm_model_id.is_none());
            let mut out = Map::new();
            out.insert("id".into(), json!(m.id));
            out.insert("model_name".into(), json!(m.name));
            if let Some(name) = &m.display_name {
                out.insert("display_name".into(), json!(name));
            }
            out.insert(
                "vision_enabled".into(),
                json!(m.native_vision() || delegated),
            );
            if let Some(id) = m.user_id {
                out.insert("legacy_user_id".into(), json!(id));
            }
            Value::Object(out)
        })
        .collect();
    Ok(Value::Array(list))
}

/// The site's `ai_bot_anonymous_preview`
/// (`EntryPoint.anonymous_preview_allowed?`), for anonymous viewers.
pub fn anonymous_preview(
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<bool, SettingError> {
    Ok(guardian.is_anonymous()
        && settings.get("discourse_ai_enabled")?.truthy()
        && settings.get("ai_bot_enabled")?.truthy()
        && settings
            .get("ai_bot_allowed_groups")?
            .to_s()
            .split('|')
            .any(|id| crate::ruby::to_i(id) == ANONYMOUS_USERS))
}

/// The user card's `ai_agent_ids`, of a bot, for admins.
pub async fn card_agent_ids(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    user_id: i32,
) -> Result<Option<Vec<i64>>, AppError> {
    if user_id > 0
        || !guardian.is_admin()
        || !enabled(settings)?
        || !settings.get("ai_bot_enabled")?.truthy()
    {
        return Ok(None);
    }
    let agents = AiAgent::ordered(conn).await?;
    Ok(Some(
        agents
            .iter()
            .take(MAX_AGENTS_PER_SITE as usize)
            .filter(|a| a.user_id == Some(user_id))
            .map(|a| a.id)
            .collect(),
    ))
}

/// The agent an admin's link from a bot's avatar edits, on the card opened
/// in a message (`user-card-avatar-link` in ai-bot-replies.js): the one
/// that wrote the post, else the conversation's, else the bot's only one.
pub async fn card_agent(
    conn: &mut PgConnection,
    agent_ids: &[i64],
    user_id: Option<i64>,
    topic_id: i32,
    post_id: Option<i64>,
) -> Result<Option<i64>, AppError> {
    let message: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM topics WHERE id = $1 AND archetype = 'private_message')",
    )
    .bind(topic_id)
    .fetch_one(&mut *conn)
    .await?;
    if !message {
        return Ok(None);
    }
    let wrote: Option<String> = sqlx::query_scalar(
        "SELECT f.value FROM post_custom_fields f JOIN posts p ON p.id = f.post_id \
         WHERE p.id = $1 AND p.topic_id = $2 AND p.user_id = $3 AND f.name = $4 \
         ORDER BY f.id LIMIT 1",
    )
    .bind(post_id)
    .bind(topic_id)
    .bind(user_id)
    .bind(POST_AI_AGENT_ID_FIELD)
    .fetch_optional(&mut *conn)
    .await?;
    let wrote = wrote.map(|id| crate::ruby::to_i(&id));
    let topics = topic_field(conn, topic_id, TOPIC_AI_AGENT_ID_FIELD)
        .await?
        .map(|id| crate::ruby::to_i(&id));
    Ok(pick_card_agent(agent_ids, wrote, topics))
}

fn pick_card_agent(agent_ids: &[i64], wrote: Option<i64>, topics: Option<i64>) -> Option<i64> {
    match wrote.or(topics) {
        Some(id) if agent_ids.contains(&id) => Some(id),
        _ if wrote.is_none() && agent_ids.len() == 1 => Some(agent_ids[0]),
        _ => None,
    }
}

/// `EntryPoint.personal_message_bot_user_ids(user)`, for
/// `can_send_pm_to_ai_bot?`
pub async fn personal_message_bots(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<Vec<i32>, AppError> {
    if !crate::plugins::ai::enabled(settings)?
        || !settings.get("ai_bot_enabled")?.truthy()
        || !guardian.is_authenticated()
        || !guardian.in_setting_groups(settings, "ai_bot_allowed_groups")?
    {
        return Ok(Vec::new());
    }
    Ok(agent_users(conn, settings, guardian)
        .await?
        .into_iter()
        .filter(|(agent, _, _)| agent.allow_personal_messages)
        .map(|(_, user_id, _)| user_id)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::pick_card_agent;

    #[test]
    fn a_card_links_the_agent_that_spoke() {
        assert_eq!(pick_card_agent(&[1, 2], Some(2), Some(1)), Some(2));
        assert_eq!(pick_card_agent(&[1, 2], None, Some(1)), Some(1));
        assert_eq!(pick_card_agent(&[1, 2], None, None), None);
        // Another agent's conversation, or none's, and a bot with one.
        assert_eq!(pick_card_agent(&[1], None, Some(9)), Some(1));
        assert_eq!(pick_card_agent(&[1], None, None), Some(1));
        assert_eq!(pick_card_agent(&[1], Some(9), Some(1)), None);
    }
}
