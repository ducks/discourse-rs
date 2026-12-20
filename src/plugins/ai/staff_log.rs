//! `DiscourseAi::Utils::AiStaffActionLogger` (lib/utils/ai_staff_action_
//! logger.rb) for language models: what an admin created, changed or
//! deleted, as `custom_staff` user histories (`create_ai_llm_model`,
//! `update_ai_llm_model`, `delete_ai_llm_model`) with the model's display
//! name as the subject, keys sensitive fields hide and large ones only
//! say changed.

use serde_json::Value;
use sqlx::PgConnection;

use super::llm_model::LlmModel;
use crate::AppError;
use crate::i18n::I18n;

/// `MAX_TEXT_LENGTH`
const MAX_TEXT_LENGTH: usize = 100;

/// `ai_llm_logger_fields`, in order; api_key is sensitive.
const FIELDS: [&str; 12] = [
    "display_name",
    "name",
    "provider",
    "tokenizer",
    "url",
    "max_prompt_tokens",
    "max_output_tokens",
    "vision_enabled",
    "vision_llm_model_id",
    "api_key",
    "input_cost",
    "output_cost",
];

/// A field's value as `"#{value}"` writes it (nil is empty).
fn field_to_s(model: &LlmModel, field: &str) -> Option<String> {
    let s = |v: &Option<String>| v.clone();
    match field {
        "display_name" => s(&model.display_name),
        "name" => Some(model.name.clone()),
        "provider" => Some(model.provider.clone()),
        "tokenizer" => Some(model.tokenizer.clone()),
        "url" => s(&model.url),
        "max_prompt_tokens" => model.max_prompt_tokens.map(|v| v.to_string()),
        "max_output_tokens" => model.max_output_tokens.map(|v| v.to_string()),
        "vision_enabled" => Some(model.vision_enabled.to_string()),
        "vision_llm_model_id" => model.vision_llm_model_id.map(|v| v.to_string()),
        "api_key" => s(&model.api_key),
        "input_cost" => model.input_cost.map(super::float_to_s),
        "output_cost" => model.output_cost.map(super::float_to_s),
        _ => None,
    }
}

/// Whether a field's value differs (`initial_value != current_value`),
/// compared as the typed values Ruby compares.
fn field_changed(before: &LlmModel, after: &LlmModel, field: &str) -> bool {
    match field {
        "input_cost" => before.input_cost != after.input_cost,
        "output_cost" => before.output_cost != after.output_cost,
        _ => field_to_s(before, field) != field_to_s(after, field),
    }
}

/// `log_creation("llm_model", model, ai_llm_logger_fields, details)`:
/// the details first (`model_id`, the quotas), then each field's value,
/// the key as "[FILTERED]" when set.
pub async fn log_creation(
    conn: &mut PgConnection,
    acting_user_id: i32,
    model: &LlmModel,
    api_key: Option<&str>,
    quotas: Option<String>,
) -> Result<(), AppError> {
    let mut details: Vec<(&str, String)> = vec![("model_id", model.id.to_string())];
    if let Some(quotas) = quotas {
        details.push(("quotas", quotas));
    }
    for field in FIELDS {
        let value = if field == "api_key" {
            api_key
                .filter(|k| !crate::ruby::is_blank(k))
                .map(|_| "[FILTERED]".to_string())
        } else {
            field_to_s(model, field)
        };
        details.push((field, value.unwrap_or_default()));
    }
    crate::staff_action_logs::log_custom_subject(
        conn,
        acting_user_id,
        "create_ai_llm_model",
        &details,
        model.display_name.as_deref(),
    )
    .await?;
    Ok(())
}

/// `log_update`: nothing unless a field changed; then the details and each
/// change ("old → new", sensitive and long ones only as updated, set or
/// removed), provider_params as updated.
pub async fn log_update(
    conn: &mut PgConnection,
    i18n: &I18n,
    acting_user_id: i32,
    before: &LlmModel,
    after: &LlmModel,
    quotas_changed: Option<String>,
) -> Result<(), AppError> {
    let t = |key: &str| {
        super::t(
            i18n,
            &format!("discourse_ai.ai_staff_action_logger.{key}"),
            &[],
        )
    };
    let mut changes: Vec<(&str, String)> = Vec::new();
    for field in FIELDS {
        if !field_changed(before, after, field) {
            continue;
        }
        let old = field_to_s(before, field);
        let new = field_to_s(after, field);
        let present = |v: &Option<String>| v.as_deref().is_some_and(|s| !crate::ruby::is_blank(s));
        let change = if field == "api_key" {
            if present(&old) && present(&new) {
                t("updated")
            } else if present(&new) {
                t("set")
            } else {
                t("removed")
            }
        } else if old
            .as_deref()
            .is_some_and(|s| s.chars().count() > MAX_TEXT_LENGTH)
            || new
                .as_deref()
                .is_some_and(|s| s.chars().count() > MAX_TEXT_LENGTH)
        {
            t("updated")
        } else {
            format!("{} → {}", old.unwrap_or_default(), new.unwrap_or_default())
        };
        changes.push((field, change));
    }
    let inspect = |v: &Option<Value>| {
        v.as_ref()
            .map_or_else(String::new, crate::ruby::inspect_json)
    };
    if inspect(&before.provider_params) != inspect(&after.provider_params) {
        changes.push(("provider_params", t("updated")));
    }
    if changes.is_empty() {
        return Ok(());
    }
    let mut details: Vec<(&str, String)> = vec![("model_id", after.id.to_string())];
    if let Some(quotas) = quotas_changed {
        details.push(("quotas_changed", "true".into()));
        details.push(("quotas", quotas));
    }
    details.extend(changes);
    crate::staff_action_logs::log_custom_subject(
        conn,
        acting_user_id,
        "update_ai_llm_model",
        &details,
        after.display_name.as_deref(),
    )
    .await?;
    Ok(())
}

/// `log_llm_model_deletion`: the model's id, names and provider, and the
/// agents moved off it.
pub async fn log_deletion(
    conn: &mut PgConnection,
    acting_user_id: i32,
    model: &LlmModel,
    reassigned_agent_ids: &[i64],
) -> Result<(), AppError> {
    let mut details: Vec<(&str, String)> = vec![
        ("model_id", model.id.to_string()),
        (
            "display_name",
            model.display_name.clone().unwrap_or_default(),
        ),
        ("name", model.name.clone()),
        ("provider", model.provider.clone()),
    ];
    if !reassigned_agent_ids.is_empty() {
        let ids: Vec<String> = reassigned_agent_ids.iter().map(i64::to_string).collect();
        // `Array#to_s`
        details.push(("agent_ids", format!("[{}]", ids.join(", "))));
    }
    crate::staff_action_logs::log_custom_subject(
        conn,
        acting_user_id,
        "delete_ai_llm_model",
        &details,
        model.display_name.as_deref(),
    )
    .await?;
    Ok(())
}
