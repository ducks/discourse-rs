//! `DiscourseAi::LlmDeletion` (app/services/discourse_ai/llm_deletion.rb):
//! what deleting a model would take (`preview`) and the deletion itself,
//! blocked while something still uses the model, optionally clearing the
//! site's default model, or moving the model's agents to it
//! (`reassign_agents`, each saved through AiAgent's validations).
//!
//! Refused: clearing the default while any AI feature is on, whose
//! agents (`Configuration::Module`'s features) are not ported yet.

use serde_json::{Value, json};
use sqlx::PgConnection;

use super::llm_model::{self, LlmModel};
use crate::i18n::I18n;
use crate::site_settings::{Definitions, SiteSettings};
use crate::{AppError, Unsupported};

/// `LlmDeletion::DEFAULT_SETTING`
pub const DEFAULT_SETTING: &str = "ai_default_llm_model";

/// `LlmDeletion::Blocked`: why the model stays, a 409.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked(pub String);

pub struct Cx<'a> {
    pub settings: &'a SiteSettings,
    pub defs: &'a Definitions,
    pub i18n: &'a I18n,
    pub config: &'a crate::config::Config,
}

/// The settings that turn on one of `Configuration::Module.all`: with any of them on, an
/// agent inheriting the site default may be in use.
const FEATURE_SETTINGS: [&str; 16] = [
    "ai_summarization_enabled",
    "ai_discover_enabled",
    "ai_ask_ai_enabled",
    "ai_discord_search_enabled",
    "inferred_concepts_enabled",
    "ai_helper_enabled",
    "ai_post_image_captions_enabled",
    "ai_translation_enabled",
    "ai_bot_enabled",
    "ai_reviewable_action_suggestions_enabled",
    "ai_spam_detection_enabled",
    "ai_embeddings_enabled",
    "ai_admin_dashboard_enabled",
    "ai_sentiment_enabled",
    "ai_sentiment_emotion_enabled",
    "discourse_automation_enabled",
];

/// The features other plugins register (`DiscourseAi.register_feature`),
/// by plugin: a disabled plugin's are filtered out of the registry.
const EXTERNAL_FEATURES: [(&str, &str); 2] = [
    (
        "discourse-data-explorer",
        "data_explorer_ai_queries_enabled",
    ),
    (
        "discourse-workflows",
        "discourse_workflows_ai_authoring_enabled",
    ),
];

fn site_default(cx: &Cx<'_>, model: &LlmModel) -> Result<bool, AppError> {
    Ok(cx.settings.get(DEFAULT_SETTING)?.to_i() == model.id)
}

/// The names of the agents whose default model this is.
async fn agent_names(conn: &mut PgConnection, model_id: i64) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT name FROM ai_agents WHERE default_llm_id = $1 ORDER BY id")
        .bind(model_id)
        .fetch_all(conn)
        .await
}

/// `other_users`: the models delegating their vision to it, the agents
/// reading uploads or writing titles with it, the tools reading uploads
/// with it, spam detection and the LLM report automations.
async fn other_users(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    model_id: i64,
) -> Result<Vec<String>, AppError> {
    let mut names = llm_model::vision_dependent_names(conn, model_id).await?;
    let agents: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM ai_agents WHERE rag_llm_model_id = $1 OR title_llm_model_id = $1 ORDER BY id",
    )
    .bind(model_id)
    .fetch_all(&mut *conn)
    .await?;
    names.extend(agents);
    let tools: Vec<String> =
        sqlx::query_scalar("SELECT name FROM ai_tools WHERE rag_llm_model_id = $1 ORDER BY id")
            .bind(model_id)
            .fetch_all(&mut *conn)
            .await?;
    names.extend(tools);
    let spam: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_moderation_settings WHERE setting_type = 'spam' AND llm_model_id = $1)",
    )
    .bind(model_id)
    .fetch_one(&mut *conn)
    .await?;
    if spam {
        names.push(super::t(cx.i18n, "js.discourse_ai.llms.usage.ai_spam", &[]));
    }
    let automations: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT a.name FROM discourse_automation_automations a \
         JOIN discourse_automation_fields f ON f.automation_id = a.id \
         WHERE a.script = 'llm_report' AND f.name = 'model' AND f.metadata ->> 'value' = $1 \
         ORDER BY f.id",
    )
    .bind(model_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    names.extend(automations.into_iter().map(Option::unwrap_or_default));
    Ok(names)
}

/// `Array#|`
fn union(a: Vec<String>, b: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in a.into_iter().chain(b) {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// `raise_if_in_use!`
fn in_use(i18n: &I18n, names: &[String]) -> Option<Blocked> {
    (!names.is_empty()).then(|| {
        Blocked(super::t_count(
            i18n,
            "discourse_ai.llm.delete_failed",
            names.len() as i64,
            &[("settings", &names.join(", "))],
        ))
    })
}

/// `site_default_in_use?`
async fn site_default_in_use(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    model: &LlmModel,
) -> Result<bool, AppError> {
    if cx.settings.get("ai_bot_enabled")?.truthy()
        && super::usage::enabled_chat_bot_ids(cx.settings)?.contains(&model.id)
    {
        return Ok(true);
    }
    let others: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM llm_models WHERE id <> $1)")
            .bind(model.id)
            .fetch_one(&mut *conn)
            .await?;
    if !others {
        return Ok(false);
    }
    // AiAgent.with_llm_replies inheriting the default (or on this model).
    let inheriting: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_agents WHERE external_bot = FALSE \
         AND (default_llm_id IS NULL OR default_llm_id = $1) AND enabled AND NOT system)",
    )
    .bind(model.id)
    .fetch_one(&mut *conn)
    .await?;
    if inheriting {
        return Ok(true);
    }
    let external = EXTERNAL_FEATURES
        .iter()
        .filter(|(plugin, _)| cx.defs.plugin_enabled(plugin, cx.settings))
        .map(|(_, setting)| *setting);
    for setting in FEATURE_SETTINGS.into_iter().chain(external) {
        if cx.defs.get(setting).is_some() && cx.settings.get(setting)?.truthy() {
            return Err(Unsupported(
                "clearing the default model while AI features are on (their agents)",
            )
            .into());
        }
    }
    Ok(false)
}

/// `ensure_site_default_can_be_cleared!`: not while a global setting
/// shadows it or anything still needs a default.
async fn ensure_site_default_can_be_cleared(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    model: &LlmModel,
) -> Result<Option<Blocked>, AppError> {
    let blocked = || {
        Blocked(super::t(
            cx.i18n,
            "discourse_ai.llm.delete_site_default_in_use",
            &[],
        ))
    };
    let shadowed = cx.config.globals.get(DEFAULT_SETTING).is_some();
    if shadowed || !other_users(conn, cx, model.id).await?.is_empty() {
        return Ok(Some(blocked()));
    }
    if site_default_in_use(conn, cx, model).await? {
        return Ok(Some(blocked()));
    }
    Ok(None)
}

/// `preview`: the agents that would move, and whether the site default
/// clears; Err(Blocked) when the model cannot go.
pub async fn preview(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    model: &LlmModel,
) -> Result<Result<Value, Blocked>, AppError> {
    let clear_site_default = site_default(cx, model)?;
    if clear_site_default
        && let Some(b) = ensure_site_default_can_be_cleared(conn, cx, model).await?
    {
        return Ok(Err(b));
    }
    let mut names = agent_names(conn, model.id).await?;
    // `.sort`: by bytes.
    names.sort();
    let blockers = other_users(conn, cx, model.id).await?;
    if !blockers.is_empty()
        && let Some(b) = in_use(cx.i18n, &union(names.clone(), blockers))
    {
        return Ok(Err(b));
    }
    if clear_site_default && names.is_empty() {
        return Ok(Ok(json!({ "clear_site_default": true })));
    }
    Ok(Ok(
        json!({ "agent_names": names, "clear_site_default": clear_site_default }),
    ))
}

/// `destroy!`: inside the caller's transaction; the reassigned agents'
/// ids when it went.
#[allow(clippy::too_many_arguments)]
pub async fn destroy(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    bus: &pg_bus::Bus,
    model_id: i64,
    reassign_agents: bool,
    clear_site_default: bool,
    actor_id: i32,
) -> Result<Result<(LlmModel, Vec<i64>), Blocked>, AppError> {
    let model: Option<LlmModel> = sqlx::query_as(&format!(
        "SELECT {} FROM llm_models WHERE id = $1 FOR UPDATE",
        llm_model::COLUMNS
    ))
    .bind(model_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(model) = model else {
        return Err(Unsupported("a model deleted while being deleted").into());
    };
    if clear_site_default {
        let stored: Option<Option<String>> =
            sqlx::query_scalar("SELECT value FROM site_settings WHERE name = $1 FOR UPDATE")
                .bind(DEFAULT_SETTING)
                .fetch_optional(&mut *conn)
                .await?;
        let changed = stored
            .flatten()
            .is_some_and(|v| crate::ruby::to_i(&v) != model.id);
        if !site_default(cx, &model)? || changed {
            return Ok(Err(Blocked(super::t(
                cx.i18n,
                "discourse_ai.llm.delete_site_default_changed",
                &[],
            ))));
        }
    } else if site_default(cx, &model)? {
        return Ok(Err(Blocked(super::t(
            cx.i18n,
            "discourse_ai.llm.delete_site_default",
            &[],
        ))));
    }
    let blockers = other_users(conn, cx, model.id).await?;
    if !blockers.is_empty()
        && let Some(b) = in_use(
            cx.i18n,
            &union(agent_names(conn, model.id).await?, blockers),
        )
    {
        return Ok(Err(b));
    }
    let mut reassigned = Vec::new();
    if reassign_agents {
        match reassign(conn, cx, model.id).await? {
            Ok(ids) => reassigned = ids,
            Err(b) => return Ok(Err(b)),
        }
    }
    let agents = agent_names(conn, model.id).await?;
    let users = other_users(conn, cx, model.id).await?;
    if let Some(b) = in_use(cx.i18n, &union(agents, users)) {
        return Ok(Err(b));
    }
    if clear_site_default
        && let Some(b) = ensure_site_default_can_be_cleared(conn, cx, &model).await?
    {
        return Ok(Err(b));
    }
    destroy_model(conn, &model).await?;
    if clear_site_default {
        let def = cx
            .defs
            .get(DEFAULT_SETTING)
            .ok_or(Unsupported("discourse-ai's settings missing"))?;
        let previous = cx.settings.get(DEFAULT_SETTING)?.clone();
        let blank = crate::site_settings::Value::Str(String::new());
        crate::site_setting_update::set_and_log(conn, bus, def, &previous, &blank, actor_id)
            .await?;
    }
    Ok(Ok((model, reassigned)))
}

/// `Array#to_sentence` in English.
fn to_sentence(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

/// `reassign_agents!`: each agent on the model, by id and locked, saved
/// without a default model (inheriting the site's) through AiAgent's
/// validations; the first that fails blocks the deletion.
async fn reassign(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    model_id: i64,
) -> Result<Result<Vec<i64>, Blocked>, AppError> {
    use super::agents::ai_agent::{self, AiAgent, Nils, Raw};
    let agents: Vec<AiAgent> = sqlx::query_as(&format!(
        "SELECT {} FROM ai_agents WHERE default_llm_id = $1 ORDER BY id FOR UPDATE",
        ai_agent::COLUMNS
    ))
    .bind(model_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut ids = Vec::new();
    for before in agents {
        let mut agent = AiAgent {
            default_llm_id: None,
            ..before.clone()
        };
        let (raw, nils) = (Raw::new(), Nils::default());
        let vcx = ai_agent::ValidationContext {
            i18n: cx.i18n,
            defs: cx.defs,
            settings: cx.settings,
            before: Some(&before),
            raw: &raw,
            nils: &nils,
        };
        let errors = ai_agent::validate(conn, &vcx, &agent).await?;
        if !errors.is_empty() {
            return Ok(Err(Blocked(super::t(
                cx.i18n,
                "discourse_ai.llm.delete_agent_update_failed",
                &[("agent", &before.name), ("errors", &to_sentence(&errors))],
            ))));
        }
        ai_agent::save(conn, cx.settings, &mut agent, Some(&before)).await?;
        ids.push(agent.id);
    }
    Ok(Ok(ids))
}

/// `@model.destroy!`: its quotas, credit allocation and feature credit
/// costs first (dependent: :destroy), the legacy bot user kept as a
/// historical AI user, then the row.
async fn destroy_model(conn: &mut PgConnection, model: &LlmModel) -> Result<(), AppError> {
    for table in [
        "llm_quotas",
        "llm_credit_allocations",
        "llm_feature_credit_costs",
    ] {
        sqlx::query(&format!("DELETE FROM {table} WHERE llm_model_id = $1"))
            .bind(model.id)
            .execute(&mut *conn)
            .await?;
    }
    if let Some(user_id) = model.user_id {
        preserve_legacy_user_identity(conn, user_id).await?;
    }
    sqlx::query("DELETE FROM llm_models WHERE id = $1")
        .bind(model.id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// `preserve_legacy_user_identity`: the user that once spoke for the model
/// marked historical (when it still exists).
pub async fn preserve_legacy_user_identity(
    conn: &mut PgConnection,
    user_id: i32,
) -> Result<(), sqlx::Error> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(());
    }
    let field: Option<(i64, Option<String>)> = sqlx::query_as(
        "SELECT id::bigint, value FROM user_custom_fields WHERE user_id = $1 AND name = $2 ORDER BY id LIMIT 1",
    )
    .bind(user_id)
    .bind(super::HISTORICAL_AI_USER_CUSTOM_FIELD)
    .fetch_optional(&mut *conn)
    .await?;
    let now = crate::clock::now_naive();
    match field {
        Some((_, Some(value))) if value == "true" => {}
        Some((id, _)) => {
            sqlx::query(
                "UPDATE user_custom_fields SET value = 'true', updated_at = $2 WHERE id = $1",
            )
            .bind(id)
            .bind(now)
            .execute(&mut *conn)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO user_custom_fields (user_id, name, value, created_at, updated_at) \
                 VALUES ($1, $2, 'true', $3, $3)",
            )
            .bind(user_id)
            .bind(super::HISTORICAL_AI_USER_CUSTOM_FIELD)
            .bind(now)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}
