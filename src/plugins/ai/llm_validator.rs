//! `DiscourseAi::Configuration::LlmValidator` (lib/configuration/
//! llm_validator.rb): the probe that tells an admin whether a model
//! answers, a plain prompt sent once whole and once streamed, each within
//! the test's deadline.
//!
//! As a site setting validator (ai_default_llm_model) it is not wired in
//! yet: setting the default model stays refused with the other validator
//! classes not ported.

use std::time::Duration;

use super::completions::{CompletionFailed, Llm, Prompt};
use super::llm_model::LlmModel;
use crate::config::RailsEnv;
use crate::i18n::I18n;
use crate::{AppError, Unsupported};

/// `TEST_PROMPT`
pub const TEST_PROMPT: &str = "How much is 1 + 1?";

/// `TEST_TIMEOUT_SECONDS`: well inside the web worker's timeout.
pub const TEST_TIMEOUT_SECONDS: u64 = 20;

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

/// `run_test(model)`: Ok when both probes answered, else the failure and
/// the probe it came from.
pub async fn run_test(
    env: RailsEnv,
    i18n: &I18n,
    model: &LlmModel,
) -> Result<Result<(), (CompletionFailed, FailedMode)>, AppError> {
    let Some(llm) = Llm::proxy(model, env) else {
        // Llm::UNKNOWN_MODEL, which the controller does not rescue.
        return Err(Unsupported("testing a model no endpoint takes (UNKNOWN_MODEL)").into());
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(TEST_TIMEOUT_SECONDS);
    let prompt = Prompt::from_text(TEST_PROMPT);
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

    let whole = match tokio::time::timeout_at(deadline, llm.generate(&prompt, None)).await {
        Err(_) => return Ok(Err((timeout(), FailedMode::NonStreaming))),
        Ok(result) => result?,
    };
    match whole {
        Err(e) => return Ok(Err((e, FailedMode::NonStreaming))),
        Ok(text) if crate::ruby::is_blank(&text) => {
            return Ok(Err((empty(), FailedMode::NonStreaming)));
        }
        Ok(_) => {}
    }

    let mut streamed = String::new();
    let mut collect = |partial: &str| streamed.push_str(partial);
    let stream = tokio::time::timeout_at(deadline, llm.generate(&prompt, Some(&mut collect))).await;
    match stream {
        Err(_) => return Ok(Err((timeout(), FailedMode::Streaming))),
        Ok(result) => {
            if let Err(e) = result? {
                return Ok(Err((e, FailedMode::Streaming)));
            }
        }
    }
    if crate::ruby::is_blank(&streamed) {
        return Ok(Err((empty(), FailedMode::Streaming)));
    }
    Ok(Ok(()))
}
