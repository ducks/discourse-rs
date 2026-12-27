//! `DiscourseAi::Completions::CancelManager` (cancel_manager.rb): lets a
//! caller cancel a completion, or give it a deadline. Rails' monitor thread
//! cancels once the deadline passes and the callback closes the
//! connection; here the endpoint races each read against the deadline and
//! stops at it, keeping what had streamed so far (and its audit log, when
//! there was output), as Rails does.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::time::Instant;

#[derive(Debug, Clone, Default)]
pub struct CancelManager {
    deadline: Option<Instant>,
    cancelled: Arc<AtomicBool>,
    /// The caller's, whose cancel cancels this one.
    parent: Option<Arc<CancelManager>>,
}

impl CancelManager {
    /// `CancelManager.new(timeout:)`
    pub fn new(timeout: Option<Duration>) -> CancelManager {
        CancelManager {
            deadline: timeout.map(|t| Instant::now() + t),
            cancelled: Arc::default(),
            parent: None,
        }
    }

    /// One cancelled with the caller's, which it can be without.
    pub fn child(parent: Option<&CancelManager>) -> CancelManager {
        CancelManager {
            deadline: parent.and_then(|p| p.deadline),
            cancelled: Arc::default(),
            parent: parent.cloned().map(Arc::new),
        }
    }

    /// `remaining_seconds`: whether the call has a deadline at all.
    pub fn has_deadline(&self) -> bool {
        self.deadline.is_some()
    }

    /// `cancel!`
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// `expired?`
    pub fn expired(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// `cancelled?`: cancelled, or past the deadline (which Rails'
    /// monitor turns into a cancel within half a second).
    pub fn cancelled(&self) -> bool {
        if self.expired() {
            self.cancel();
        }
        self.cancelled.load(Ordering::SeqCst) || self.parent.as_ref().is_some_and(|p| p.cancelled())
    }

    /// The future's output, or none when the deadline passed (or the call
    /// was cancelled) first.
    pub async fn run<F: std::future::Future>(&self, fut: F) -> Option<F::Output> {
        if self.cancelled() {
            return None;
        }
        match self.deadline {
            None => Some(fut.await),
            Some(at) => match tokio::time::timeout_at(at, fut).await {
                Ok(out) => Some(out),
                Err(_) => {
                    self.cancel();
                    None
                }
            },
        }
    }

    /// `sleep_before_retry(delay, cancel_manager)`: the wait, cut short by
    /// the deadline.
    pub async fn sleep(&self, delay: Duration) {
        let _ = self.run(tokio::time::sleep(delay)).await;
    }
}

/// `run` without a manager: the future as it is.
pub async fn within<F: std::future::Future>(
    manager: Option<&CancelManager>,
    fut: F,
) -> Option<F::Output> {
    match manager {
        Some(m) => m.run(fut).await,
        None => Some(fut.await),
    }
}
