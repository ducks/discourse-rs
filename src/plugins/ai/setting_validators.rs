//! discourse-ai's site setting validators and enum classes
//! (lib/configuration): what TypeSupervisor asks before a setting of the
//! plugin changes.
//!
//! Ported: LlmValidator (llm_validator.rs), LlmDependencyValidator,
//! SummariesForCrawlersValidator, DiscoverEnabledValidator,
//! SpamDetectionValidator, and the enum classes' `valid_value?`. The
//! validators that need agents, embeddings or image captions
//! (AskAiFollowUpAgentValidator, DiscordSearchAgentValidator,
//! ImageCaptionAgentValidator, ImageCaptionEnabledValidator,
//! EmbeddingsModuleValidator, EmbeddingDefsValidator,
//! EmbeddingsDependencyValidator) stay refused with their settings
//! (ROADMAP item 202a3).

use sqlx::PgConnection;

use super::completions::Cx;
use crate::AppError;

/// The validator classes ported.
pub const VALIDATORS: &[&str] = &[
    "DiscourseAi::Configuration::LlmValidator",
    "DiscourseAi::Configuration::LlmDependencyValidator",
    "DiscourseAi::Configuration::SummariesForCrawlersValidator",
    "DiscourseAi::Configuration::DiscoverEnabledValidator",
    "DiscourseAi::Configuration::SpamDetectionValidator",
];

/// `validator.valid_value?(val)`, then its `error_message` when not:
/// `val` as TypeSupervisor passes it (a bool's "t" or "f").
pub async fn validate(
    cx: &Cx<'_>,
    conn: &mut PgConnection,
    class: &str,
    name: &str,
    val: &str,
) -> Result<Option<String>, AppError> {
    let off = matches!(val, "f" | "false");
    let error = |key: &str, args: &[(&str, &str)]| Some(super::t(cx.i18n, key, args));
    Ok(match class {
        "DiscourseAi::Configuration::LlmValidator" => {
            return super::llm_validator::validate_setting(cx, name, val).await;
        }
        // The feature needs a default model first.
        "DiscourseAi::Configuration::LlmDependencyValidator" => {
            if val == "f" || !cx.settings.get("ai_default_llm_model")?.is_blank() {
                None
            } else {
                error(
                    "discourse_ai.llm.configuration.set_llm_first",
                    &[("setting", "ai_default_llm_model")],
                )
            }
        }
        // Crawlers' summaries need the backfill that keeps them current.
        "DiscourseAi::Configuration::SummariesForCrawlersValidator" => {
            if off
                || cx
                    .settings
                    .get("ai_summary_backfill_maximum_topics_per_hour")?
                    .to_i()
                    > 0
            {
                None
            } else {
                error(
                    "discourse_ai.summarization.configuration.backfill_required",
                    &[],
                )
            }
        }
        // Discover cannot come back once it was turned off.
        "DiscourseAi::Configuration::DiscoverEnabledValidator" => {
            if val == "f" || cx.settings.get("ai_discover_enabled")?.truthy() {
                None
            } else {
                error("discourse_ai.discover.configuration.cannot_enable", &[])
            }
        }
        // Spam scanning needs its configuration (`AiModerationSetting.spam`).
        "DiscourseAi::Configuration::SpamDetectionValidator" => {
            let configured: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM ai_moderation_settings WHERE setting_type = 'spam')",
            )
            .fetch_one(conn)
            .await?;
            if off || configured {
                None
            } else {
                error("discourse_ai.spam_detection.configuration_missing", &[])
            }
        }
        _ => return Err(crate::Unsupported("a discourse-ai setting validator not ported").into()),
    })
}

/// An enum class's `valid_value?(val)`, for discourse-ai's classes whose
/// values come from the database: AgentEnumerator refuses an external
/// bot's agent; the models', tools' and embeddings' enumerators take any
/// value. None for a class not of the plugin.
pub async fn enum_valid(
    conn: &mut PgConnection,
    class: &str,
    val: &str,
) -> Result<Option<bool>, AppError> {
    Ok(match class {
        "DiscourseAi::Configuration::AgentEnumerator" => {
            // `AiAgent.exists?(id: val, external_bot: true)`, the value cast
            // to an integer as ActiveRecord casts it (nil when it is none).
            let id = integer_param(val);
            let external: bool =
                match id {
                    Some(id) => sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM ai_agents WHERE id = $1 AND external_bot)",
                    )
                    .bind(id)
                    .fetch_one(conn)
                    .await?,
                    None => false,
                };
            Some(!external)
        }
        "DiscourseAi::Configuration::LlmEnumerator"
        | "DiscourseAi::Configuration::AiToolEnumerator"
        | "DiscourseAi::Configuration::DecisionModelEnumerator"
        | "DiscourseAi::Configuration::EmbeddingDefsEnumerator"
        | "DiscourseAi::Configuration::LlmVisionEnumerator" => Some(true),
        _ => None,
    })
}

/// ActiveModel's integer cast of a string: its leading integer, none for
/// a string that does not start with one.
fn integer_param(val: &str) -> Option<i64> {
    let s = val.trim();
    let digits: String = s
        .char_indices()
        .take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && (*c == '-' || *c == '+')))
        .map(|(_, c)| c)
        .collect();
    digits.parse().ok()
}
