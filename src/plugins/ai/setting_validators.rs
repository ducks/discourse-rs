//! discourse-ai's site setting validators and enum classes
//! (lib/configuration): what TypeSupervisor asks before a setting of the
//! plugin changes.
//!
//! Ported: LlmValidator (llm_validator.rs), LlmDependencyValidator,
//! SummariesForCrawlersValidator, DiscoverEnabledValidator,
//! SpamDetectionValidator, AskAiFollowUpAgentValidator,
//! DiscordSearchAgentValidator, ImageCaptionAgentValidator,
//! ImageCaptionEnabledValidator, and the enum classes' `valid_value?`.
//! The validators that need embeddings (EmbeddingsModuleValidator, EmbeddingDefsValidator,
//! EmbeddingsDependencyValidator) stay refused with their settings
//! (ROADMAP item 202a3).

use sqlx::PgConnection;

use super::agents::ai_agent::AiAgent;
use super::completions::Cx;
use super::llm_model::LlmModel;
use crate::AppError;
use crate::site_settings::SiteSettings;

/// The validator classes ported.
pub const VALIDATORS: &[&str] = &[
    "DiscourseAi::Configuration::LlmValidator",
    "DiscourseAi::Configuration::LlmDependencyValidator",
    "DiscourseAi::Configuration::SummariesForCrawlersValidator",
    "DiscourseAi::Configuration::DiscoverEnabledValidator",
    "DiscourseAi::Configuration::SpamDetectionValidator",
    "DiscourseAi::Configuration::AskAiFollowUpAgentValidator",
    "DiscourseAi::Configuration::DiscordSearchAgentValidator",
    "DiscourseAi::Configuration::ImageCaptionAgentValidator",
    "DiscourseAi::Configuration::ImageCaptionEnabledValidator",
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
        // The follow-up conversation is a PM with the agent.
        "DiscourseAi::Configuration::AskAiFollowUpAgentValidator" => {
            let key = match AiAgent::find(conn, crate::ruby::to_i(val)).await? {
                None => Some("agent_missing"),
                Some(a) if !a.enabled => Some("agent_disabled"),
                Some(a) if !a.allow_personal_messages => Some("personal_messages_disabled"),
                Some(a) if a.allowed_group_ids.is_empty() => Some("allowed_groups_missing"),
                Some(_) => None,
            };
            key.and_then(|k| error(&format!("discourse_ai.ask_ai.configuration.{k}"), &[]))
        }
        // Discord search in agent mode answers as the agent's bot user.
        "DiscourseAi::Configuration::DiscordSearchAgentValidator" => {
            let value = |setting: &str| -> Result<String, AppError> {
                Ok(if setting == name {
                    val.to_string()
                } else {
                    cx.settings.get(setting)?.to_s().to_string()
                })
            };
            let enabled = if name == "ai_discord_search_enabled" {
                matches!(val, "t" | "true")
            } else {
                cx.settings.get("ai_discord_search_enabled")?.truthy()
            };
            if !enabled || value("ai_discord_search_mode")? != "agent" {
                return Ok(None);
            }
            let id = crate::ruby::to_i(&value("ai_discord_search_agent")?);
            if AiAgent::find(conn, id)
                .await?
                .is_some_and(|a| a.user_id.is_some())
            {
                None
            } else {
                error(
                    "discourse_ai.discord.configuration.agent_user_required",
                    &[],
                )
            }
        }
        // Captions need an agent that sees images, with a model that does;
        // the default agent may be chosen before it has one.
        "DiscourseAi::Configuration::ImageCaptionAgentValidator" if val == "-26" => None,
        "DiscourseAi::Configuration::ImageCaptionEnabledValidator" if off => None,
        "DiscourseAi::Configuration::ImageCaptionAgentValidator"
        | "DiscourseAi::Configuration::ImageCaptionEnabledValidator" => {
            let id = if class.ends_with("ImageCaptionAgentValidator") {
                val.to_string()
            } else {
                cx.settings
                    .get("ai_image_caption_agent")?
                    .to_s()
                    .to_string()
            };
            caption_agent_problem(conn, cx.settings, crate::ruby::to_i(&id))
                .await?
                .and_then(|k| {
                    error(
                        &format!("discourse_ai.image_caption.configuration.{k}"),
                        &[],
                    )
                })
        }
        _ => return Err(crate::Unsupported("a discourse-ai setting validator not ported").into()),
    })
}

/// Why an agent cannot caption images, as the setting validators and the
/// problem check name it: it is missing, sees no images, or its model
/// (its own default, the site's, else the last one) is missing or sees none.
pub async fn caption_agent_problem(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    agent_id: i64,
) -> Result<Option<&'static str>, AppError> {
    let Some(agent) = AiAgent::find(conn, agent_id).await? else {
        return Ok(Some("agent_missing"));
    };
    if agent.external_bot {
        return Err(crate::Unsupported("captions by an external bot agent (Rails raises)").into());
    }
    if !agent.vision_enabled {
        return Ok(Some("agent_vision_disabled"));
    }
    let site_default = settings.get("ai_default_llm_model")?;
    let model = match agent.default_llm_id {
        Some(id) => LlmModel::find(conn, id).await?,
        None if !site_default.is_blank() => LlmModel::find(conn, site_default.to_i()).await?,
        None => {
            let last: Option<i64> = sqlx::query_scalar("SELECT max(id) FROM llm_models")
                .fetch_one(&mut *conn)
                .await?;
            match last {
                Some(id) => LlmModel::find(conn, id).await?,
                None => None,
            }
        }
    };
    Ok(match model {
        None => Some("llm_missing"),
        Some(m) if !m.vision_enabled => Some("llm_vision_disabled"),
        Some(_) => None,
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
