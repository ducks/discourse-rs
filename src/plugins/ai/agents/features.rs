//! `DiscourseAi::Configuration::Feature.find_features_using(agent_id:)`:
//! the features (in `Feature.all`'s order) whose agents include one, as
//! the agents admin lists them.

use serde_json::{Value, json};
use sqlx::PgConnection;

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

/// The LLM report and triage automations naming an agent (with discourse
/// automation enabled): their names, the report ones first.
async fn automation_features(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    agent_id: i64,
) -> Result<Vec<Value>, AppError> {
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
            if agent.map(|a| crate::ruby::to_i(&a)) == Some(agent_id) {
                out.push(
                    json!({ "id": module_id, "module_name": module_name, "name": automation }),
                );
            }
        }
    }
    Ok(out)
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
            out.extend(automation_features(conn, settings, agent_id).await?);
        }
    }
    for (plugin, module_name, feature, default) in EXTERNAL {
        if !defs.plugin_enabled(plugin, settings) {
            continue;
        }
        // register_feature defines the setting at runtime: its stored
        // value, else its default.
        let setting = format!("{module_name}_{feature}_agent");
        let stored: Option<Option<String>> =
            sqlx::query_scalar("SELECT value FROM site_settings WHERE name = $1")
                .bind(&setting)
                .fetch_optional(&mut *conn)
                .await?;
        let id = stored.map_or(default, |v| crate::ruby::to_i(&v.unwrap_or_default()));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_module_ids_are_in_range() {
        let id = external_module_id("data_explorer");
        assert!((1000..101_000).contains(&id));
    }
}
