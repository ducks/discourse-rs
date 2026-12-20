//! What uses a model or a secret, for the admin's lists:
//! `DiscourseAi::Configuration::LlmEnumerator.global_usage` (each model's
//! `used_by`) and `AiSecret#used_by` with AiSecretSerializer.

use std::collections::HashMap;

use serde_json::{Value, json};
use sqlx::PgConnection;

use super::module_ids;
use crate::i18n::I18n;
use crate::site_settings::SiteSettings;
use crate::{AppError, Unsupported};

/// The AI helper's features as global_usage names them (the client's
/// strings) with the setting naming each one's agent, in its order.
const AI_HELPER_FEATURES: [(&str, &str); 8] = [
    ("proofread", "ai_helper_proofreader_agent"),
    ("title_suggestions", "ai_helper_title_suggestions_agent"),
    ("explain", "ai_helper_explain_agent"),
    ("illustrate_post", "ai_helper_post_illustrator_agent"),
    ("smart_dates", "ai_helper_smart_dates_agent"),
    ("translator", "ai_helper_translator_agent"),
    ("markdown_tables", "ai_helper_markdown_tables_agent"),
    ("custom_prompt", "ai_helper_custom_prompt_agent"),
];

/// `LlmModel.enabled_chat_bot_ids`: ai_bot_enabled_llms' non-zero ids.
pub fn enabled_chat_bot_ids(settings: &SiteSettings) -> Result<Vec<i64>, AppError> {
    let value = settings.get("ai_bot_enabled_llms")?.to_s();
    Ok(value
        .split('|')
        .map(crate::ruby::to_i)
        .filter(|id| *id != 0)
        .collect())
}

/// An agent's `default_llm_id`, None when the agent is missing (the
/// outer Option) or has none.
async fn agent_default_llm(
    conn: &mut PgConnection,
    agent_id: &str,
) -> Result<Option<Option<i64>>, sqlx::Error> {
    if crate::ruby::is_blank(agent_id) {
        return Ok(None);
    }
    sqlx::query_scalar("SELECT default_llm_id FROM ai_agents WHERE id = $1")
        .bind(crate::ruby::to_i(agent_id))
        .fetch_optional(conn)
        .await
}

/// `LlmEnumerator.global_usage`: per model id, what uses it. Agents and
/// delegating models are read by id (Rails plucks them unordered; cases
/// compare `used_by` unordered).
pub async fn global_usage(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
) -> Result<HashMap<i64, Vec<Value>>, AppError> {
    let mut usage: HashMap<i64, Vec<Value>> = HashMap::new();
    let on = |name: &str| settings.get(name).map(|v| v.truthy());
    let default_llm = settings.get("ai_default_llm_model")?.to_i();

    if on("ai_bot_enabled")? {
        for id in enabled_chat_bot_ids(settings)? {
            usage
                .entry(id)
                .or_default()
                .push(json!({ "type": "ai_bot", "id": module_ids::BOT }));
        }
    }

    let agents: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT default_llm_id, name, id FROM ai_agents WHERE default_llm_id IS NOT NULL ORDER BY id",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (llm_id, name, id) in agents {
        usage
            .entry(llm_id)
            .or_default()
            .push(json!({ "type": "ai_agent", "name": name, "id": id }));
    }

    if on("ai_helper_enabled")? {
        for (feature, setting) in AI_HELPER_FEATURES {
            let agent_id = settings.get(setting)?.to_s();
            let Some(Some(model_id)) = agent_default_llm(conn, &agent_id).await? else {
                continue;
            };
            let name = super::t(
                i18n,
                &format!("js.discourse_ai.features.ai_helper.{feature}"),
                &[],
            );
            usage.entry(model_id).or_default().push(json!({
                "type": "ai_helper",
                "name": name,
                "id": module_ids::AI_HELPER,
            }));
        }
    }

    if on("ai_post_image_captions_enabled")? {
        let agent_id = settings.get("ai_image_caption_agent")?.to_s();
        if let Some(default) = agent_default_llm(conn, &agent_id).await? {
            usage
                .entry(default.unwrap_or(default_llm))
                .or_default()
                .push(json!({ "type": "ai_image_caption", "id": module_ids::IMAGE_CAPTION }));
        }
    }

    if on("ai_summarization_enabled")? {
        let entry = json!({ "type": "ai_summarization", "id": module_ids::SUMMARIZATION });
        let mut agents = vec![settings.get("ai_summarization_agent")?.to_s()];
        let chat = settings.get("ai_chat_summarization_agent")?.to_s();
        if !agents.contains(&chat) {
            agents.push(chat);
        }
        for agent_id in agents {
            if let Some(default) = agent_default_llm(conn, &agent_id).await? {
                let list = usage.entry(default.unwrap_or(default_llm)).or_default();
                if !list.contains(&entry) {
                    list.push(entry.clone());
                }
            }
        }
    }

    if on("ai_embeddings_semantic_search_enabled")? {
        let agent_id = settings
            .get("ai_embeddings_semantic_search_hyde_agent")?
            .to_s();
        // Rails calls default_llm_id on the agent unchecked.
        let Some(default) = agent_default_llm(conn, &agent_id).await? else {
            return Err(Unsupported(
                "semantic search's usage without its HyDE agent (Rails raises NoMethodError)",
            )
            .into());
        };
        usage
            .entry(default.unwrap_or(default_llm))
            .or_default()
            .push(json!({
                "type": "ai_embeddings_semantic_search",
                "id": module_ids::EMBEDDINGS,
            }));
    }

    if on("ai_spam_detection_enabled")? {
        let spam: Option<Option<i64>> = sqlx::query_scalar(
            "SELECT llm_model_id FROM ai_moderation_settings WHERE setting_type = 'spam' LIMIT 1",
        )
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(Some(model_id)) = spam {
            usage
                .entry(model_id)
                .or_default()
                .push(json!({ "type": "ai_spam", "id": module_ids::SPAM }));
        }
    }

    if on("discourse_automation_enabled")? {
        let automations: Vec<(Option<String>, Option<String>, i64)> = sqlx::query_as(
            "SELECT f.metadata ->> 'value', a.name, a.id FROM discourse_automation_automations a \
             JOIN discourse_automation_fields f ON f.automation_id = a.id \
             WHERE a.script IN ('llm_report', 'llm_triage') AND f.name = 'model' ORDER BY f.id",
        )
        .fetch_all(&mut *conn)
        .await?;
        for (model_text, name, id) in automations {
            let Some(model_text) = model_text.filter(|t| !crate::ruby::is_blank(t)) else {
                continue;
            };
            usage
                .entry(crate::ruby::to_i(&model_text))
                .or_default()
                .push(json!({ "type": "automation", "name": name, "id": id }));
        }
    }

    let delegates: Vec<(i64, Option<String>, i64)> = sqlx::query_as(
        "SELECT vision_llm_model_id, display_name, id FROM llm_models \
         WHERE vision_llm_model_id IS NOT NULL ORDER BY id",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (llm_id, name, id) in delegates {
        usage
            .entry(llm_id)
            .or_default()
            .push(json!({ "type": "vision_delegate", "name": name, "id": id }));
    }
    Ok(usage)
}

/// `AiSecret#used_by`: the models, decision models, embeddings, tools and
/// MCP servers holding the secret, directly or as a secret provider param.
pub async fn secret_used_by(
    conn: &mut PgConnection,
    secret_id: i64,
) -> Result<Vec<Value>, sqlx::Error> {
    let mut out = Vec::new();
    let named = |kind: &str, rows: Vec<(String, i64)>| -> Vec<Value> {
        rows.into_iter()
            .map(|(name, id)| json!({ "type": kind, "name": name, "id": id }))
            .collect()
    };
    let llms: Vec<(String, i64)> = sqlx::query_as(
        "SELECT COALESCE(display_name, ''), id FROM llm_models WHERE ai_secret_id = $1 ORDER BY id",
    )
    .bind(secret_id)
    .fetch_all(&mut *conn)
    .await?;
    out.extend(named("llm", llms));
    let decision: Vec<(String, i64)> = sqlx::query_as(
        "SELECT display_name, id FROM decision_models WHERE ai_secret_id = $1 ORDER BY id",
    )
    .bind(secret_id)
    .fetch_all(&mut *conn)
    .await?;
    out.extend(named("decision_model", decision));
    // `embedding_definitions | provider_param_embedding_definitions`:
    // EmbeddingDefinition's one secret param is Bedrock's access key.
    let embeddings: Vec<(String, i64)> = sqlx::query_as(
        "SELECT display_name, id FROM embedding_definitions WHERE ai_secret_id = $1 \
         OR (provider = 'aws_bedrock' AND provider_params ->> 'access_key_id' = $2) ORDER BY id",
    )
    .bind(secret_id)
    .bind(secret_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    out.extend(named("embedding", embeddings));
    // provider_param_llms: the params whose definition is the bare :secret.
    let param_llms: Vec<(String, i64)> = sqlx::query_as(
        "SELECT COALESCE(display_name, ''), id FROM llm_models \
         WHERE provider IN ('aws_bedrock', 'aws_bedrock_converse') \
         AND provider_params ->> 'access_key_id' = $1 AND id > 0 ORDER BY id",
    )
    .bind(secret_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    out.extend(named("llm_provider_param", param_llms));
    let tools: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT t.name, b.alias, t.id FROM ai_tool_secret_bindings b \
         JOIN ai_tools t ON t.id = b.ai_tool_id WHERE b.ai_secret_id = $1 ORDER BY b.id",
    )
    .bind(secret_id)
    .fetch_all(&mut *conn)
    .await?;
    out.extend(tools.into_iter().map(|(name, alias, id)| {
        json!({ "type": "tool", "name": format!("{name} ({alias})"), "id": id })
    }));
    let servers: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, id FROM ai_mcp_servers WHERE ai_secret_id = $1 ORDER BY id")
            .bind(secret_id)
            .fetch_all(&mut *conn)
            .await?;
    out.extend(named("mcp_server", servers));
    let oauth: Vec<(String, i64)> = sqlx::query_as(
        "SELECT name, id FROM ai_mcp_servers WHERE oauth_client_secret_ai_secret_id = $1 ORDER BY id",
    )
    .bind(secret_id)
    .fetch_all(&mut *conn)
    .await?;
    out.extend(named("mcp_server_oauth_client_secret", oauth));
    Ok(out)
}

/// AiSecretSerializer for every secret, by name, masked.
pub async fn secrets_json(conn: &mut PgConnection) -> Result<Vec<Value>, sqlx::Error> {
    let rows: Vec<(i64, String, chrono::NaiveDateTime, chrono::NaiveDateTime)> =
        sqlx::query_as("SELECT id, name, created_at, updated_at FROM ai_secrets ORDER BY name, id")
            .fetch_all(&mut *conn)
            .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, name, created_at, updated_at) in rows {
        out.push(json!({
            "id": id,
            "name": name,
            "secret": "********",
            "created_at": crate::topics::list::time_json(created_at),
            "updated_at": crate::topics::list::time_json(updated_at),
            "used_by": secret_used_by(conn, id).await?,
        }));
    }
    Ok(out)
}
