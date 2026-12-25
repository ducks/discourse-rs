//! discourse-ai's admin dashboard problem checks (app/services/
//! problem_check/, registered in plugin.rb's order): AiLlmStatus (a model
//! in use failing most of its calls over six hours, raised at once after
//! five failures in a row by Endpoints::Base), AiSpamScanErrors (inline),
//! AiLlmVisionDelegation, AiImageCaptionAgent and AiAskAiExternalSource.
//!
//! The Ask AI external source check finds no problem until Ask AI, which
//! counts how its searches end, is ported.

use serde_json::json;
use sqlx::PgConnection;

use super::llm_model::LlmModel;
use crate::AppError;
use crate::problem_checks::{Check, Env, Problem};

/// `ProblemCheck::AiLlmStatus::LOOKBACK_WINDOW`, in hours.
const LOOKBACK_HOURS: i64 = 6;
/// `MIN_TOTAL_CALLS`
const MIN_TOTAL_CALLS: i64 = 5;
/// `MIN_FAILED_CALLS`
const MIN_FAILED_CALLS: i64 = 3;
/// `FAILURE_RATE_THRESHOLD`
const FAILURE_RATE_THRESHOLD: f64 = 0.5;

/// `AiApiAuditLog::FAILURE_CONDITION`
const FAILURE_CONDITION: &str = "(response_status IS NOT NULL AND response_status NOT BETWEEN 200 AND 299) OR \
     (response_status IS NULL AND COALESCE(response_tokens, 0) <= 0)";

pub const AI_LLM_STATUS: &str = "ai_llm_status";

/// The checks plugin.rb registers, in its order.
pub const PROBLEM_CHECKS: [Check; 5] = [
    Check::new(AI_LLM_STATUS, "high").every(6 * 3600).targeted(),
    Check::new("ai_spam_scan_errors", "high").inline(),
    Check::new("ai_llm_vision_delegation", "high")
        .every(6 * 3600)
        .targeted(),
    Check::new("ai_image_caption_agent", "high"),
    Check::new("ai_ask_ai_external_source", "high")
        .every(3600)
        .targeted(),
];

fn ids(ids: Vec<i64>) -> Vec<String> {
    ids.into_iter().map(|id| id.to_string()).collect()
}

/// A check's `targets`; None for an identifier not the plugin's, or one
/// without targets of its own.
pub async fn targets(
    conn: &mut PgConnection,
    env: &Env<'_>,
    identifier: &str,
) -> Result<Option<Vec<String>>, AppError> {
    Ok(Some(match identifier {
        // `LlmModel.in_use.pluck(:id)`
        AI_LLM_STATUS => {
            let usage = super::usage::global_usage(conn, env.settings, env.i18n).await?;
            let mut in_use: Vec<i64> = usage.keys().copied().collect();
            in_use.sort_unstable();
            let found: Vec<i64> =
                sqlx::query_scalar("SELECT id FROM llm_models WHERE id = ANY($1) ORDER BY id")
                    .bind(&in_use)
                    .fetch_all(conn)
                    .await?;
            ids(found)
        }
        "ai_llm_vision_delegation" => ids(sqlx::query_scalar(
            "SELECT id FROM llm_models WHERE vision_llm_model_id IS NOT NULL ORDER BY id",
        )
        .fetch_all(conn)
        .await?),
        // `ai_ask_ai_external_sources.to_s.split("|").map(&:to_i)`
        "ai_ask_ai_external_source" => {
            let raw = env.settings.get("ai_ask_ai_external_sources")?.to_s();
            crate::ruby::split(&raw, "|")
                .into_iter()
                .map(|s| crate::ruby::to_i(s).to_string())
                .collect()
        }
        _ => return Ok(None),
    }))
}

fn on(env: &Env<'_>, name: &str) -> Result<bool, AppError> {
    Ok(env.settings.get(name)?.truthy())
}

/// `ProblemCheck::AiLlmStatus.problem_details`
fn llm_status_details(model: &LlmModel, failed: i64, total: i64, hours: i64) -> Problem {
    let mut details = Problem::new();
    details.insert("target".into(), json!(model.id));
    details.insert("model_name".into(), json!(model.display_name));
    details.insert("failed_calls".into(), json!(failed));
    details.insert("total_calls".into(), json!(total));
    details.insert("count".into(), json!(hours));
    details
}

/// A check's `call`; None for an identifier not the plugin's.
pub async fn call(
    conn: &mut PgConnection,
    env: &Env<'_>,
    identifier: &str,
    target: &str,
) -> Result<Option<Option<Problem>>, AppError> {
    Ok(Some(match identifier {
        AI_LLM_STATUS => llm_status(conn, env, target).await?,
        "ai_llm_vision_delegation" => vision_delegation(conn, env, target).await?,
        "ai_image_caption_agent" => image_caption_agent(conn, env).await?,
        // How a source's searches ended over the last hours, which Ask AI
        // counts as it searches. Ask AI is not ported, so there are never
        // the five searches a problem takes.
        "ai_ask_ai_external_source" => None,
        _ => return Ok(None),
    }))
}

/// `ProblemCheck::AiImageCaptionAgent#call`: captions on with an agent
/// that cannot make them, and why.
async fn image_caption_agent(
    conn: &mut PgConnection,
    env: &Env<'_>,
) -> Result<Option<Problem>, AppError> {
    if !on(env, "discourse_ai_enabled")? || !on(env, "ai_post_image_captions_enabled")? {
        return Ok(None);
    }
    let id = crate::ruby::to_i(&env.settings.get("ai_image_caption_agent")?.to_s());
    let Some(reason) =
        super::setting_validators::caption_agent_problem(conn, env.settings, id).await?
    else {
        return Ok(None);
    };
    let page = if reason == "agent_missing" {
        "settings?filter=ai_image_caption_agent".to_string()
    } else {
        format!("ai-agents/{id}/edit")
    };
    let mut details = Problem::new();
    // override_data's translated reason, then details' (merged over it).
    details.insert("reason".into(), json!(reason));
    details.insert(
        "url".into(),
        json!(format!(
            "{}/admin/plugins/discourse-ai/{page}",
            env.base_path()
        )),
    );
    details.insert("agent_id".into(), json!(id));
    Ok(Some(details))
}

/// `ProblemCheck::AiLlmStatus#call`: an in-use, unseeded model with at
/// least five calls in six hours, three of them failed and half or more.
async fn llm_status(
    conn: &mut PgConnection,
    env: &Env<'_>,
    target: &str,
) -> Result<Option<Problem>, AppError> {
    if !on(env, "discourse_ai_enabled")? {
        return Ok(None);
    }
    let in_use = targets(conn, env, AI_LLM_STATUS).await?.unwrap_or_default();
    if !in_use.iter().any(|t| t == target) {
        return Ok(None);
    }
    let Some(model) = LlmModel::find(conn, crate::ruby::to_i(target)).await? else {
        return Ok(None);
    };
    if model.seeded() {
        return Ok(None);
    }
    let (total, failed): (i64, i64) = sqlx::query_as(&format!(
        "SELECT COUNT(*), COUNT(*) FILTER (WHERE {FAILURE_CONDITION}) FROM ai_api_audit_logs \
         WHERE llm_id = $1 AND created_at >= $2"
    ))
    .bind(model.id)
    .bind(crate::clock::now_naive() - chrono::Duration::hours(LOOKBACK_HOURS))
    .fetch_one(&mut *conn)
    .await?;
    if total < MIN_TOTAL_CALLS || failed < MIN_FAILED_CALLS {
        return Ok(None);
    }
    if (failed as f64 / total as f64) < FAILURE_RATE_THRESHOLD {
        return Ok(None);
    }
    // `problem(model, override_data: details, details: details)`
    Ok(Some(llm_status_details(
        &model,
        failed,
        total,
        LOOKBACK_HOURS,
    )))
}

/// `ProblemCheck::AiLlmVisionDelegation#call`: a model whose vision model
/// cannot take its images, and why.
async fn vision_delegation(
    conn: &mut PgConnection,
    env: &Env<'_>,
    target: &str,
) -> Result<Option<Problem>, AppError> {
    if !on(env, "discourse_ai_enabled")? {
        return Ok(None);
    }
    let Some(model) = LlmModel::find(conn, crate::ruby::to_i(target)).await? else {
        return Ok(None);
    };
    let Some(vision_id) = model.vision_llm_model_id else {
        return Ok(None);
    };
    let vision = LlmModel::find(conn, vision_id).await?;
    // `delegated_vision?`
    let delegated = model.delegated_vision_configured()
        && vision
            .as_ref()
            .is_some_and(|v| v.native_vision() && v.vision_llm_model_id.is_none());
    if delegated {
        return Ok(None);
    }
    let reason = if model.vision_enabled {
        "native_and_delegated"
    } else if vision_id == model.id {
        "self_reference"
    } else {
        match &vision {
            None => "missing",
            Some(v) if v.vision_llm_model_id.is_some() => "delegated",
            Some(_) => "not_native",
        }
    };
    let mut details = Problem::new();
    details.insert("model_name".into(), json!(model.display_name));
    // override_data's translated reason, then details' (merged over it).
    details.insert("reason".into(), json!(reason));
    details.insert(
        "url".into(),
        json!(format!(
            "{}/admin/plugins/discourse-ai/ai-llms/{}/edit",
            env.base_path(),
            model.id
        )),
    );
    details.insert("model_id".into(), json!(model.id));
    details.insert("vision_llm_model_id".into(), json!(vision_id));
    Ok(Some(details))
}

/// `ProblemCheck::AiLlmStatus.fast_track_problem!(model, failed_calls,
/// lookback_hours)`: the model's tracker records the problem at once
/// (details without base_path, no next run).
pub async fn fast_track(
    conn: &mut PgConnection,
    model: &LlmModel,
    failed: i64,
    hours: i64,
) -> Result<(), AppError> {
    if model.id == 0 {
        return Ok(());
    }
    let details = llm_status_details(model, failed, failed, hours);
    crate::problem_checks::record_problem_now(
        conn,
        &PROBLEM_CHECKS[0],
        &model.id.to_string(),
        details,
    )
    .await
}
