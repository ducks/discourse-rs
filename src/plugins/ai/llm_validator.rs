//! `DiscourseAi::Configuration::LlmValidator` (lib/configuration/
//! llm_validator.rb): the probe that tells an admin whether a model
//! answers, a plain prompt sent once whole and once streamed, each within
//! the test's deadline; and, as ai_default_llm_model's setting validator,
//! that probe again (whose failure Rails does not hold against the value)
//! or, for a blank value, the features that need a default model.

use std::time::Duration;

use super::completions::cancel_manager::CancelManager;
use super::completions::{CompletionFailed, Cx, GenerateOptions, Llm, Partial, Prompt};
use super::llm_model::LlmModel;
use crate::i18n::I18n;
use crate::{AppError, Unsupported};

/// `TEST_PROMPT`
pub const TEST_PROMPT: &str = "How much is 1 + 1?";

/// `TEST_TIMEOUT_SECONDS`: well inside the web worker's timeout.
pub const TEST_TIMEOUT_SECONDS: u64 = 20;

/// `Discourse.system_user`'s id, whom the probe runs as.
const SYSTEM_USER_ID: i64 = -1;

/// The probe that failed (`last_failed_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedMode {
    NonStreaming,
    Streaming,
}

impl FailedMode {
    pub fn as_str(self) -> &'static str {
        match self {
            FailedMode::NonStreaming => "non_streaming",
            FailedMode::Streaming => "streaming",
        }
    }
}

/// `probe(llm, cancel_manager, &blk)`: the test prompt as the system
/// user, for the "llm_validator" feature, top_p 0.9 (sent only while
/// ai_llm_temperature_top_p_enabled).
fn probe_options(cancel: &CancelManager) -> GenerateOptions<'_> {
    GenerateOptions {
        cancel_manager: Some(cancel),
        user_id: Some(SYSTEM_USER_ID),
        feature_name: Some("llm_validator"),
        top_p: Some(0.9),
        ..GenerateOptions::default()
    }
}

/// `run_test(model)`: Ok when both probes answered, else the failure and
/// the probe it came from.
pub async fn run_test(
    cx: &Cx<'_>,
    model: &LlmModel,
) -> Result<Result<(), (CompletionFailed, FailedMode)>, AppError> {
    let i18n: &I18n = cx.i18n;
    let Some(llm) = Llm::proxy(model, cx.config.rails_env) else {
        // Llm::UNKNOWN_MODEL, which the controller does not rescue.
        return Err(Unsupported("testing a model no endpoint takes (UNKNOWN_MODEL)").into());
    };
    let cancel = CancelManager::new(Some(Duration::from_secs(TEST_TIMEOUT_SECONDS)));
    let prompt = Prompt::from_text(TEST_PROMPT);
    let options = probe_options(&cancel);
    let timeout = || {
        CompletionFailed(super::t_count(
            i18n,
            "discourse_ai.llm.configuration.test_timeout",
            TEST_TIMEOUT_SECONDS as i64,
            &[],
        ))
    };
    let empty = || {
        CompletionFailed(super::t(
            i18n,
            "discourse_ai.llm.configuration.empty_response",
            &[],
        ))
    };

    // `within_deadline`: a call the deadline cancelled, or that failed
    // once it had passed, is the timeout.
    let whole = within_deadline(&cancel, llm.generate(cx, &prompt, &options, None).await)?;
    let whole = match whole {
        Deadline::Passed => return Ok(Err((timeout(), FailedMode::NonStreaming))),
        Deadline::Met(r) => r,
    };
    match whole {
        Err(e) => return Ok(Err((e, FailedMode::NonStreaming))),
        Ok(output) if output.is_blank() => {
            return Ok(Err((empty(), FailedMode::NonStreaming)));
        }
        Ok(_) => {}
    }

    let mut streamed = String::new();
    let mut collect = |partial: &Partial| {
        if let Partial::Text(s) = partial {
            streamed.push_str(s);
        }
    };
    let stream = within_deadline(
        &cancel,
        llm.generate(cx, &prompt, &options, Some(&mut collect))
            .await,
    )?;
    match stream {
        Deadline::Passed => return Ok(Err((timeout(), FailedMode::Streaming))),
        Deadline::Met(Err(e)) => return Ok(Err((e, FailedMode::Streaming))),
        Deadline::Met(Ok(_)) => {}
    }
    if crate::ruby::is_blank(&streamed) {
        return Ok(Err((empty(), FailedMode::Streaming)));
    }
    Ok(Ok(()))
}

/// How a probe ended against the test's deadline.
enum Deadline<T> {
    Met(T),
    Passed,
}

/// `within_deadline(cancel_manager)`: a cancelled call is the timeout, and
/// so is any failure once the deadline has passed (a transport timeout
/// can beat the cancel), except what the port refuses.
fn within_deadline<T>(
    cancel: &CancelManager,
    result: Result<Result<T, CompletionFailed>, AppError>,
) -> Result<Deadline<Result<T, CompletionFailed>>, AppError> {
    match result {
        Err(e) if e.is_unsupported() => Err(e),
        Err(_) | Ok(Err(_)) if cancel.expired() => Ok(Deadline::Passed),
        Err(e) => Err(e),
        Ok(_) if cancel.cancelled() => Ok(Deadline::Passed),
        Ok(r) => Ok(Deadline::Met(r)),
    }
}

/// `enabled_settings`: the features that need a default model.
const ENABLED_SETTINGS: [&str; 4] = [
    "ai_embeddings_semantic_search_enabled",
    "ai_helper_enabled",
    "ai_summarization_enabled",
    "ai_translation_enabled",
];

/// `valid_value?(val)` then `error_message` for ai_default_llm_model: a
/// blank value while features that need it are on is refused; any other
/// is tested (the probes leave their audit logs) and accepted whatever the
/// test said, as Rails outside its test environment rescues every error.
/// A probe this port refuses (a provider not ported) stays refused.
pub async fn validate_setting(
    cx: &Cx<'_>,
    name: &str,
    val: &str,
) -> Result<Option<String>, AppError> {
    if val.is_empty() && name == "ai_default_llm_model" {
        let mut on = Vec::new();
        for setting in ENABLED_SETTINGS {
            if matches!(
                cx.settings.get(setting)?,
                crate::site_settings::Value::Bool(true)
            ) {
                on.push(setting);
            }
        }
        if on.is_empty() {
            return Ok(None);
        }
        return Ok(Some(super::t(
            cx.i18n,
            "discourse_ai.llm.configuration.disable_modules_first",
            &[("settings", &on.join(", "))],
        )));
    }
    // `Llm.proxy(val)`: the id after any "provider:" prefix.
    let id = crate::ruby::to_i(val.rsplit(':').next().unwrap_or(val));
    let mut conn = cx.pool.acquire().await?;
    let model = LlmModel::find(&mut conn, id).await?;
    drop(conn);
    // UNKNOWN_MODEL, rescued.
    let Some(model) = model.filter(|m| Llm::proxy(m, cx.config.rails_env).is_some()) else {
        return Ok(None);
    };
    match run_test(cx, &model).await {
        Err(e) if e.is_unsupported() => Err(e),
        _ => Ok(None),
    }
}
