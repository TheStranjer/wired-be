//! A wait budget that does not cancel the work it waits on.
//!
//! [`run_detached`] gives a caller a bounded wait on a fallible future while
//! the future itself runs to completion in its own task. A lookup that
//! outlives the caller's budget is not dropped mid-flight: the caller gets
//! [`None`] and the lookup carries on, so what it learns (a mirrored remote
//! account, say) is stored for the next request.

use std::{
    fmt::Display,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use tracing::{info, warn};

/// The hard cap on a lookup [`run_detached`] left running in the background:
/// past it the task is dropped, so no detached task lives forever.
pub const DETACHED_LOOKUP_CAP: Duration = Duration::from_secs(60);

/// Runs `future` in its own task and waits up to `budget` for it.
///
/// Answers `Some(outcome)` when the future finishes in time. When `budget`
/// elapses first it answers [`None`] and leaves the task running (dropping a
/// [`tokio::task::JoinHandle`] does not abort it), under the hard cap
/// [`DETACHED_LOOKUP_CAP`] counted from the start. A task that panics also
/// answers [`None`].
///
/// An elapsed budget is logged at `INFO` (`what`, the budget, and that the
/// lookup continues in the background); a detached lookup logs again at
/// `INFO` when it finishes, with its outcome and elapsed time. A panic is
/// logged at `WARN`.
pub async fn run_detached<T, E, F>(what: &str, budget: Duration, future: F) -> Option<Result<T, E>>
where
    T: Send + 'static,
    E: Display + Send + 'static,
    F: Future<Output = Result<T, E>> + Send + 'static,
{
    let detached = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let label = what.to_owned();
    let task_detached = Arc::clone(&detached);
    let mut handle = tokio::spawn(async move {
        let outcome = tokio::time::timeout(DETACHED_LOOKUP_CAP, future).await.ok();
        if task_detached.load(Ordering::SeqCst) {
            log_detached_finish(&label, outcome.as_ref(), started);
        }
        outcome
    });
    match tokio::time::timeout(budget, &mut handle).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err)) => {
            warn!(%err, %what, "a budgeted lookup task failed");
            None
        }
        Err(_elapsed) => {
            detached.store(true, Ordering::SeqCst);
            info!(
                %what,
                budget_ms = budget.as_millis(),
                "a lookup outlived its budget and continues in the background"
            );
            None
        }
    }
}

/// Logs how a lookup that outlived its budget ended.
///
/// `outcome` is [`None`] when the cap ran out, otherwise the finished
/// lookup's result.
fn log_detached_finish<T, E: Display>(
    what: &str,
    outcome: Option<&Result<T, E>>,
    started: Instant,
) {
    let elapsed_ms = started.elapsed().as_millis();
    match outcome {
        None => info!(%what, elapsed_ms, "a detached lookup hit its hard cap and was dropped"),
        Some(Ok(_)) => info!(%what, elapsed_ms, "a detached lookup finished ok"),
        Some(Err(err)) => {
            info!(%what, elapsed_ms, %err, "a detached lookup finished with an error");
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;

    /// A lookup that finishes inside the budget answers its own outcome.
    #[tokio::test]
    async fn a_lookup_in_time_answers_its_outcome() {
        let ok = run_detached("ok", Duration::from_secs(30), async { Ok::<_, String>(7) }).await;
        assert_eq!(ok, Some(Ok(7)), "the value rides back");
        let err = run_detached("err", Duration::from_secs(30), async {
            Err::<u8, _>("nope".to_owned())
        })
        .await;
        assert_eq!(
            err,
            Some(Err("nope".to_owned())),
            "the error rides back too"
        );
    }

    /// A lookup that outlives the budget answers [`None`] and still runs to
    /// the end: the signal it sends once released arrives.
    #[tokio::test]
    async fn a_lookup_past_the_budget_keeps_running() {
        let (release, released) = oneshot::channel::<()>();
        let (done_tx, done_rx) = oneshot::channel::<u8>();
        let answered = run_detached("slow", Duration::ZERO, async move {
            released.await.map_err(|err| err.to_string())?;
            done_tx
                .send(9)
                .map_err(|sent| format!("receiver gone: {sent}"))
        })
        .await;
        assert!(answered.is_none(), "the budget elapsed first");
        release.send(()).expect("the detached lookup still waits");
        let done = tokio::time::timeout(Duration::from_secs(30), done_rx)
            .await
            .expect("the detached lookup finishes")
            .expect("it reports");
        assert_eq!(done, 9, "the lookup ran to its end after the caller left");
    }

    /// The lookup of the panic test: it never answers.
    fn blow_up() -> u8 {
        panic!("the lookup blew up")
    }

    /// A panicking lookup answers [`None`] rather than unwinding the caller.
    #[tokio::test]
    async fn a_panicking_lookup_answers_nothing() {
        let answered = run_detached("boom", Duration::from_secs(30), async {
            Ok::<u8, String>(blow_up())
        })
        .await;
        assert!(answered.is_none(), "a panic is no answer");
    }

    /// A detached lookup that never ends is dropped at the hard cap.
    #[tokio::test(start_paused = true)]
    async fn a_detached_lookup_is_dropped_at_the_cap() {
        let (guard, dropped) = oneshot::channel::<()>();
        let answered = run_detached("forever", Duration::from_secs(1), async move {
            let result = std::future::pending::<Result<u8, String>>().await;
            drop(guard);
            result
        })
        .await;
        assert!(answered.is_none(), "the budget elapsed");
        let closed = tokio::time::timeout(DETACHED_LOOKUP_CAP * 2, dropped)
            .await
            .expect("the cap drops the lookup in time");
        assert!(
            closed.is_err(),
            "the lookup's state was dropped, not completed"
        );
    }
}
