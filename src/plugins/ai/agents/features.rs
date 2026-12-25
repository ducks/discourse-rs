//! `DiscourseAi::Configuration::Feature.find_features_using(agent_id:)`:
//! the features (in `Feature.all`'s order) whose agents include one, as
//! the agents admin lists them.

use serde_json::{Value, json};
use sqlx::PgConnection;

use super::ai_agent::{self, AiAgent};
use crate::AppError;
use crate::site_settings::{Definitions, SiteSettings};

/// How a feature finds its agents.
enum Agents {
    /// The agent id a setting names.
    Setting(&'static str),
    /// None (agentless or decided elsewhere).
    Nothing,
    /// Ask AI's four agents.
    AskAi,
    /// The chatbot's agents.
    Bot,
    /// Spam detection's agent.
    Spam,
    /// A sentiment classifier's agent, under the agent strategy.
    Sentiment(&'static str),
}

/// `(module_id, module_name, name, agents)`, in `Feature.all`'s order.
const FEATURES: [(i64, &str, &str, Agents); 31] = [
    (
        1,
        "summarization",
        "topic_summaries",
        Agents::Setting("ai_summarization_agent"),
    ),
    (
        1,
        "summarization",
        "chat_summaries",
        Agents::Setting("ai_chat_summarization_agent"),
    ),
    (
        1,
        "summarization",
        "gists",
        Agents::Setting("ai_summary_gists_agent"),
    ),
    (
        2,
        "search",
        "discoveries",
        Agents::Setting("ai_discover_agent"),
    ),
    (2, "search", "ask_ai", Agents::AskAi),
    (
        3,
        "discord",
        "search",
        Agents::Setting("ai_discord_search_agent"),
    ),
    (
        4,
        "concepts",
        "generate_concepts",
        Agents::Setting("inferred_concepts_generate_agent"),
    ),
    (
        4,
        "concepts",
        "match_concepts",
        Agents::Setting("inferred_concepts_match_agent"),
    ),
    (
        4,
        "concepts",
        "deduplicate_concepts",
        Agents::Setting("inferred_concepts_deduplicate_agent"),
    ),
    (
        5,
        "ai_helper",
        "proofread",
        Agents::Setting("ai_helper_proofreader_agent"),
    ),
    (
        5,
        "ai_helper",
        "title_suggestions",
        Agents::Setting("ai_helper_title_suggestions_agent"),
    ),
    (
        5,
        "ai_helper",
        "explain",
        Agents::Setting("ai_helper_explain_agent"),
    ),
    (
        5,
        "ai_helper",
        "smart_dates",
        Agents::Setting("ai_helper_smart_dates_agent"),
    ),
    (
        5,
        "ai_helper",
        "markdown_tables",
        Agents::Setting("ai_helper_markdown_tables_agent"),
    ),
    (
        5,
        "ai_helper",
        "translator",
        Agents::Setting("ai_helper_translator_agent"),
    ),
    (
        5,
        "ai_helper",
        "custom_prompt",
        Agents::Setting("ai_helper_custom_prompt_agent"),
    ),
    (
        5,
        "ai_helper",
        "post_illustrator",
        Agents::Setting("ai_helper_post_illustrator_agent"),
    ),
    (
        5,
        "ai_helper",
        "chat_thread_titles",
        Agents::Setting("ai_helper_chat_thread_title_agent"),
    ),
    (
        13,
        "image_caption",
        "post_image_captions",
        Agents::Setting("ai_image_caption_agent"),
    ),
    (
        6,
        "translation",
        "locale_detector",
        Agents::Setting("ai_translation_locale_detector_agent"),
    ),
    (
        6,
        "translation",
        "post_raw_translator",
        Agents::Setting("ai_translation_post_raw_translator_agent"),
    ),
    (
        6,
        "translation",
        "topic_title_translator",
        Agents::Setting("ai_translation_topic_title_translator_agent"),
    ),
    (
        6,
        "translation",
        "short_text_translator",
        Agents::Setting("ai_translation_short_text_translator_agent"),
    ),
    (7, "bot", "bot", Agents::Bot),
    (15, "review_queue", "reviewable_action", Agents::Nothing),
    (8, "spam", "inspect_posts", Agents::Spam),
    (
        9,
        "embeddings",
        "hyde",
        Agents::Setting("ai_embeddings_semantic_search_hyde_agent"),
    ),
    (
        12,
        "admin_dashboard",
        "highlights",
        Agents::Setting("ai_admin_dashboard_highlights_agent"),
    ),
    (14, "sentiment", "sentiment", Agents::Sentiment("sentiment")),
    (14, "sentiment", "emotion", Agents::Sentiment("emotion")),
    // The embeddings features without agents (related_topics,
    // semantic_search, quick_search) never match and are left out.
    (0, "", "", Agents::Nothing),
];

/// The features other plugins register (the filtered register: only while
/// their plugin is enabled): plugin, module name, feature, and the agent
/// its setting defaults to (`Agent.external_agent_id` of its class).
const EXTERNAL: [(&str, &str, &str, i64); 2] = [
    (
        "discourse-data-explorer",
        "data_explorer",
        "query_generation",
        -1_492_485,
    ),
    (
        "discourse-workflows",
        "discourse_workflows",
        "workflow_authoring",
        -1_941_059,
    ),
];

/// `Module.external_module_id`: the module name's SHA-1 as a number,
/// modulo 100000, plus 1000.
fn external_module_id(module_name: &str) -> i64 {
    use sha1::{Digest, Sha1};
    let digest = Sha1::digest(module_name.as_bytes());
    let rem = digest
        .iter()
        .fold(0u64, |acc, b| (acc * 256 + u64::from(*b)) % 100_000);
    rem as i64 + 1000
}

/// `SiteSetting.get(setting).to_i`, nonzero.
fn setting_agent(
    settings: &SiteSettings,
    defs: &Definitions,
    setting: &str,
) -> Result<Option<i64>, AppError> {
    if defs.get(setting).is_none() {
        return Ok(None);
    }
    let id = crate::ruby::to_i(&settings.get(setting)?.to_s());
    Ok((id != 0).then_some(id))
}

async fn agent_ids(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    defs: &Definitions,
    agents: &Agents,
) -> Result<Vec<i64>, AppError> {
    Ok(match agents {
        Agents::Setting(s) => setting_agent(settings, defs, s)?.into_iter().collect(),
        Agents::Nothing => Vec::new(),
        Agents::AskAi => {
            let mut ids = Vec::new();
            for s in [
                "ai_ask_ai_agent",
                "ai_ask_ai_query_rewriter_agent",
                "ai_ask_ai_report_agent",
                "ai_ask_ai_follow_up_agent",
            ] {
                if let Some(id) = setting_agent(settings, defs, s)?
                    && !ids.contains(&id)
                {
                    ids.push(id);
                }
            }
            ids
        }
        Agents::Bot => {
            let caption = crate::ruby::to_i(&settings.get("ai_image_caption_agent")?.to_s());
            sqlx::query_scalar(
                "SELECT id FROM ai_agents WHERE enabled AND user_id IS NOT NULL AND id <> $1 \
                 AND (allow_chat_channel_mentions OR allow_chat_direct_messages \
                 OR allow_topic_mentions OR allow_personal_messages)",
            )
            .bind(caption)
            .fetch_all(&mut *conn)
            .await?
        }
        Agents::Spam => sqlx::query_scalar(
            "SELECT ai_agent_id FROM ai_moderation_settings WHERE setting_type = 'spam' \
             ORDER BY id LIMIT 1",
        )
        .fetch_optional(&mut *conn)
        .await?
        .into_iter()
        .collect(),
        Agents::Sentiment(kind) => {
            let strategy = settings
                .get(&format!("ai_sentiment_{kind}_classification_strategy"))?
                .to_s();
            if strategy != "agent" {
                return Ok(Vec::new());
            }
            let id = settings.get(&format!("ai_sentiment_{kind}_agent"))?.to_s();
            sqlx::query_scalar("SELECT id FROM ai_agents WHERE id = $1")
                .bind(crate::ruby::to_i(&id))
                .fetch_optional(&mut *conn)
                .await?
                .into_iter()
                .collect()
        }
    })
}

/// The LLM report and triage automations (with discourse automation
/// enabled), the report ones first: module id, module name, the
/// automation's name and its agent.
async fn automation_features(
    conn: &mut PgConnection,
    settings: &SiteSettings,
) -> Result<Vec<(i64, &'static str, String, Option<i64>)>, AppError> {
    if !settings.get("discourse_automation_enabled")?.truthy() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (module_id, module_name, scripts, fields) in [
        (
            10,
            "automation_reports",
            "'llm_report'",
            "'model', 'agent_id'",
        ),
        (
            11,
            "automation_triage",
            "'llm_triage', 'llm_agent_triage'",
            "'model', 'triage_agent', 'agent'",
        ),
    ] {
        let rows: Vec<(Option<String>, String, String)> = sqlx::query_as(&format!(
            "SELECT (fields.metadata->>'value'), automations.name, fields.name \
             FROM discourse_automation_fields fields \
             INNER JOIN discourse_automation_automations automations ON automations.id = fields.automation_id \
             WHERE fields.name IN ({fields}) AND automations.script IN ({scripts}) AND automations.enabled \
             LIMIT 20"
        ))
        .fetch_all(&mut *conn)
        .await?;
        let rows: Vec<_> = if module_id == 10 {
            rows.into_iter().take(10).collect()
        } else {
            rows
        };
        let mut by_automation: Vec<(String, Option<String>)> = Vec::new();
        for (value, automation, field) in rows {
            if !by_automation.iter().any(|(n, _)| *n == automation) {
                by_automation.push((automation.clone(), None));
            }
            if field != "model" {
                let entry = by_automation.iter_mut().find(|(n, _)| *n == automation);
                if let Some(entry) = entry {
                    entry.1 = value;
                }
            }
        }
        for (automation, agent) in by_automation.into_iter().take(10) {
            let agent = agent.map(|a| crate::ruby::to_i(&a));
            out.push((module_id, module_name, automation, agent));
        }
    }
    Ok(out)
}

/// An external feature's agent: register_feature defines the setting at
/// runtime, so its stored value, else its default.
async fn external_agent(
    conn: &mut PgConnection,
    module_name: &str,
    feature: &str,
    default: i64,
) -> Result<i64, AppError> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT value FROM site_settings WHERE name = $1")
            .bind(format!("{module_name}_{feature}_agent"))
            .fetch_optional(conn)
            .await?;
    Ok(stored.map_or(default, |v| crate::ruby::to_i(&v.unwrap_or_default())))
}

/// `agent.features.map { { id:, module_name:, name: } }`
pub async fn features_using(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    defs: &Definitions,
    agent_id: i64,
) -> Result<Vec<Value>, AppError> {
    let mut out = Vec::new();
    for (module_id, module_name, name, agents) in &FEATURES {
        if name.is_empty() {
            continue;
        }
        if agent_ids(conn, settings, defs, agents)
            .await?
            .contains(&agent_id)
        {
            out.push(json!({ "id": module_id, "module_name": module_name, "name": name }));
        }
        if *name == "emotion" {
            // The automations come after sentiment in Feature.all.
            for (id, module_name, name, agent) in automation_features(conn, settings).await? {
                if agent == Some(agent_id) {
                    out.push(json!({ "id": id, "module_name": module_name, "name": name }));
                }
            }
        }
    }
    for (plugin, module_name, feature, default) in EXTERNAL {
        if !defs.plugin_enabled(plugin, settings) {
            continue;
        }
        let id = external_agent(conn, module_name, feature, default).await?;
        if id != 0 && id == agent_id {
            out.push(json!({
                "id": external_module_id(module_name),
                "module_name": module_name,
                "name": feature,
            }));
        }
    }
    Ok(out)
}

/// Whether a base module (`Configuration::Module.all`) is on: its setting
/// and its extra check.
async fn module_enabled(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    module_name: &str,
) -> Result<bool, AppError> {
    let on = |name: &str| -> Result<bool, AppError> { Ok(settings.get(name)?.truthy()) };
    let blank = |name: &str| -> Result<bool, AppError> { Ok(settings.get(name)?.is_blank()) };
    Ok(match module_name {
        "summarization" => on("ai_summarization_enabled")?,
        "search" => on("ai_discover_enabled")? || on("ai_ask_ai_enabled")?,
        // `Discord.missing_setup.empty?`
        "discord" => {
            if !on("ai_discord_search_enabled")?
                || blank("ai_discord_app_id")?
                || blank("ai_discord_app_public_key")?
                || blank("ai_discord_allowed_guilds")?
            {
                return Ok(false);
            }
            if settings.get("ai_discord_search_mode")?.to_s() != "agent" {
                return Ok(true);
            }
            let agent = crate::ruby::to_i(&settings.get("ai_discord_search_agent")?.to_s());
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM ai_agents WHERE id = $1 AND user_id IS NOT NULL)",
            )
            .bind(agent)
            .fetch_one(conn)
            .await?
        }
        "concepts" => {
            on("inferred_concepts_enabled")?
                && super::rag::embeddings_enabled(conn, settings).await?
        }
        "ai_helper" => on("ai_helper_enabled")?,
        "image_caption" => on("ai_post_image_captions_enabled")?,
        "translation" => {
            on("ai_translation_enabled")?
                && !blank("content_localization_supported_locales")?
                && translation_has_model(conn, settings).await?
        }
        "bot" => on("ai_bot_enabled")?,
        "spam" => on("ai_spam_detection_enabled")?,
        "embeddings" => super::rag::embeddings_enabled(conn, settings).await?,
        "admin_dashboard" => on("ai_admin_dashboard_enabled")?,
        "sentiment" => on("ai_sentiment_enabled")? || on("ai_sentiment_emotion_enabled")?,
        // The review queue's feature has no agents.
        _ => false,
    })
}

/// `Translation.has_llm_model?`: a site default, or a default of its own
/// for each of the translation agents.
async fn translation_has_model(
    conn: &mut PgConnection,
    settings: &SiteSettings,
) -> Result<bool, AppError> {
    if !settings.get("ai_default_llm_model")?.is_blank() {
        return Ok(true);
    }
    let mut ids = Vec::new();
    for kind in [
        "locale_detector",
        "post_raw_translator",
        "topic_title_translator",
        "short_text_translator",
    ] {
        let id = settings.get(&format!("ai_translation_{kind}_agent"))?;
        ids.push(crate::ruby::to_i(&id.to_s()));
    }
    let without: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_agents WHERE id = ANY($1) AND NOT external_bot \
         AND default_llm_id IS NULL)",
    )
    .bind(ids)
    .fetch_one(conn)
    .await?;
    Ok(!without)
}

/// Whether an agent has a tool that makes images
/// (`has_image_generation_tool?`): the post illustrator has every one
/// enabled, another agent those it is configured with.
async fn has_image_tool(conn: &mut PgConnection, agent: &AiAgent) -> Result<bool, AppError> {
    let illustrator = ai_agent::system_agent(agent.id)
        .is_some_and(|a| a.class == "DiscourseAi::Agents::PostIllustrator");
    let ids: Vec<i64> = agent
        .tools
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().or_else(|| t.get(0).and_then(Value::as_str)))
        .filter_map(|name| name.strip_prefix("custom-"))
        .map(crate::ruby::to_i)
        .collect();
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_tools WHERE enabled AND is_image_generation_tool \
         AND ($1 OR id = ANY($2)))",
    )
    .bind(illustrator)
    .bind(ids)
    .fetch_one(conn)
    .await?)
}

/// `Feature#enabled?` of a feature whose module is on.
async fn feature_enabled(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    module_name: &str,
    name: &str,
    ids: &[i64],
) -> Result<bool, AppError> {
    let setting = match name {
        "gists" => Some("ai_summary_gists_enabled"),
        "discoveries" => Some("ai_discover_enabled"),
        "ask_ai" => Some("ai_ask_ai_enabled"),
        "chat_thread_titles" => Some("ai_helper_automatic_chat_thread_title"),
        "hyde" => Some("ai_embeddings_semantic_search_use_hyde"),
        "highlights" => Some("ai_admin_dashboard_enabled"),
        "sentiment" => Some("ai_sentiment_enabled"),
        "emotion" => Some("ai_sentiment_emotion_enabled"),
        _ => None,
    };
    if let Some(setting) = setting
        && !settings.get(setting)?.truthy()
    {
        return Ok(false);
    }
    // access_by_agent_groups: the helper's, but for the thread titles.
    if module_name == "ai_helper" && name != "chat_thread_titles" {
        let mut allowed = false;
        for id in ids {
            let Some(agent) = AiAgent::find(conn, *id).await? else {
                continue;
            };
            allowed |= !agent.allowed_group_ids.is_empty();
            // setup_note: "no_image_generation_tool"
            if name == "post_illustrator" && !has_image_tool(conn, &agent).await? {
                return Ok(false);
            }
        }
        return Ok(allowed);
    }
    if name == "highlights" {
        return Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM ai_agents WHERE id = ANY($1) AND enabled)",
        )
        .bind(ids)
        .fetch_one(conn)
        .await?);
    }
    Ok(true)
}

/// The agents of the features that are on, their modules too
/// (`Configuration::Module.all.select(&:enabled?).flat_map(&:features)
/// .select(&:enabled?).flat_map(&:agent_ids)`).
pub async fn active_agent_ids(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    defs: &Definitions,
) -> Result<Vec<i64>, AppError> {
    let mut out = Vec::new();
    for (_, module_name, name, agents) in &FEATURES {
        if name.is_empty() || !module_enabled(conn, settings, module_name).await? {
            continue;
        }
        let ids = agent_ids(conn, settings, defs, agents).await?;
        if feature_enabled(conn, settings, module_name, name, &ids).await? {
            out.extend(ids);
        }
    }
    for (_, _, _, agent) in automation_features(conn, settings).await? {
        out.extend(agent);
    }
    for (plugin, module_name, feature, default) in EXTERNAL {
        let setting = match module_name {
            "data_explorer" => "data_explorer_ai_queries_enabled",
            _ => "discourse_workflows_ai_authoring_enabled",
        };
        if defs.plugin_enabled(plugin, settings)
            && defs.get(setting).is_some()
            && settings.get(setting)?.truthy()
        {
            out.push(external_agent(conn, module_name, feature, default).await?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_module_ids_are_in_range() {
        let id = external_module_id("data_explorer");
        assert!((1000..101_000).contains(&id));
    }
}
