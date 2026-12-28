//! `DiscourseAi::Completions::CancelManager` (cancel_manager.rb): lets a
//! caller cancel a completion, or give it a deadline. Rails' monitor thread
//! cancels once the deadline passes and the callback closes the
//! connection; here the endpoint races each read against the deadline and
//! stops at it, keeping what had streamed so far (and its audit log, when
//! there was output), as Rails does.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

#[derive(Debug, Clone, Default)]
pub struct CancelManager {
    deadline: Option<Instant>,
    cancelled: Arc<AtomicBool>,
    /// Wakes what waits in `run` when it is cancelled.
    woken: Arc<Notify>,
    /// The caller's, whose cancel cancels this one.
    parent: Option<Arc<CancelManager>>,
}

impl CancelManager {
    /// `CancelManager.new(timeout:)`
    pub fn new(timeout: Option<Duration>) -> CancelManager {
        CancelManager {
            deadline: timeout.map(|t| Instant::now() + t),
            cancelled: Arc::default(),
            woken: Arc::default(),
            parent: None,
        }
    }

    /// One cancelled with the caller's, which it can be without.
    pub fn child(parent: Option<&CancelManager>) -> CancelManager {
        CancelManager {
            deadline: parent.and_then(|p| p.deadline),
            cancelled: Arc::default(),
            woken: Arc::default(),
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
        self.woken.notify_waiters();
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
        let deadline = async {
            match self.deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            out = fut => Some(out),
            () = self.wait_cancelled() => None,
            () = deadline => {
                self.cancel();
                None
            }
        }
    }

    /// Until it, or a caller's above it, is cancelled.
    async fn wait_cancelled(&self) {
        let mut managers = vec![self];
        while let Some(parent) = managers.last().and_then(|m| m.parent.as_deref()) {
            managers.push(parent);
        }
        let mut woken: Vec<_> = managers
            .iter()
            .map(|m| Box::pin(m.woken.notified()))
            .collect();
        // Listening before looking, so a cancel between the two is heard.
        for waiting in &mut woken {
            waiting.as_mut().enable();
        }
        if self.cancelled() {
            return;
        }
        futures_util::future::select_all(woken).await;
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

#[cfg(test)]
mod cancel_tests {
    use super::*;

    #[tokio::test]
    async fn a_cancel_interrupts_what_is_waiting() {
        let caller = CancelManager::new(None);
        let call = CancelManager::child(Some(&caller));
        let waiting = tokio::spawn(async move { call.run(std::future::pending::<()>()).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        caller.cancel();
        let ended = tokio::time::timeout(Duration::from_secs(5), waiting).await;
        assert_eq!(ended.expect("cancelled").expect("joined"), None);
    }
}
