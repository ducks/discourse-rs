//! `DiscourseAi::Completions::ExecutionContext` (execution_context.rb):
//! what a caller learns of its completions besides their answers. The work
//! budget and token tracker of a bot's turn come with its reply loop
//! (ROADMAP 202b5b).

use std::sync::{Mutex, PoisonError};

use super::upload_encoder::{UploadSkip, record_skip};

#[derive(Debug, Default)]
pub struct ExecutionContext {
    skips: Mutex<Vec<UploadSkip>>,
}

impl ExecutionContext {
    /// `upload_skips`: the uploads left out of the prompts so far.
    pub fn upload_skips(&self) -> Vec<UploadSkip> {
        self.skips
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn record_skips(&self, skips: Vec<UploadSkip>) {
        let mut all = self.skips.lock().unwrap_or_else(PoisonError::into_inner);
        for s in skips {
            record_skip(&mut all, s.upload_id, &s.filename, &s.message);
        }
    }
}
