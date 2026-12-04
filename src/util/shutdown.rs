//! A process-wide signal that shutdown has begun.
//!
//! [`serve`](crate::serve) triggers it when the shutdown signal arrives, so
//! work that waits on a timer (the retries of a Matrix federation send) can
//! stop waiting and leave its job to the next start. A [`Shutdown`] made by
//! [`Shutdown::default`] fires only when something calls
//! [`trigger`](Shutdown::trigger), so tests and callers that never do are
//! unaffected.

use std::sync::Arc;

use tokio::sync::watch;

/// A cheap-to-clone handle on one shutdown signal; every clone sees the same signal.
#[derive(Clone, Debug)]
pub struct Shutdown {
    /// `true` once shutdown has begun. The handle owns the sender, so the
    /// channel never closes while a clone is alive.
    tx: Arc<watch::Sender<bool>>,
}

impl Default for Shutdown {
    fn default() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self { tx: Arc::new(tx) }
    }
}

impl Shutdown {
    /// Marks shutdown as begun, waking every [`wait`](Self::wait).
    ///
    /// Triggering again changes nothing.
    pub fn trigger(&self) {
        let _was: bool = self.tx.send_replace(true);
    }

    /// Whether shutdown has begun.
    #[must_use]
    pub fn is_triggered(&self) -> bool {
        *self.tx.borrow()
    }

    /// Resolves once shutdown has begun, at once if it already has.
    pub async fn wait(&self) {
        let mut rx = self.tx.subscribe();
        if rx.wait_for(|begun| *begun).await.map(drop).is_err() {
            // The sender lives as long as `self`, so the channel cannot
            // close; were it to, the signal can no longer fire.
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::FutureExt as _;

    use super::*;

    /// A fresh signal has not fired, and waiting on it does not end.
    #[tokio::test]
    async fn a_fresh_signal_never_fires() {
        let shutdown = Shutdown::default();
        assert!(!shutdown.is_triggered(), "not triggered");
        assert!(
            shutdown.wait().now_or_never().is_none(),
            "the wait is still pending"
        );
    }

    /// Triggering one clone wakes a wait on another, and later waits end at once.
    #[tokio::test]
    async fn a_trigger_reaches_every_clone() {
        let shutdown = Shutdown::default();
        let waiter = shutdown.clone();
        let waiting = tokio::spawn(async move { waiter.wait().await });
        shutdown.trigger();
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the wait ends")
            .expect("the task finishes");
        assert!(shutdown.is_triggered(), "triggered");
        shutdown.trigger();
        assert!(
            shutdown.wait().now_or_never().is_some(),
            "a wait after the trigger ends at once"
        );
    }
}
