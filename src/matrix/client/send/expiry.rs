//! The sweep that forgets old transaction IDs.
//!
//! A job on `matrix_background` deletes the `matrix_event_txns` rows older
//! than [`RETENTION`], so the table does not grow with every message sent.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use tracing::info;

use crate::{
    error::AppResult,
    jobs::{
        AttemptInfo, HandlerFuture, JobErrorExt as _, QUEUE_MATRIX_BACKGROUND,
        scheduler::PeriodicJob,
    },
    models::matrix_event_txn::{self, RETENTION},
    state::AppState,
};

/// The job kind of the transaction sweep, run on `matrix_background`.
pub const KIND_SWEEP: &str = "matrix.txn_sweep";

/// The sweep's [`PeriodicJob`] entry: [`KIND_SWEEP`] on `matrix_background` every hour.
///
/// [`periodic_jobs`](crate::jobs::scheduler::periodic_jobs) lists it.
#[must_use]
pub const fn sweep_job() -> PeriodicJob {
    PeriodicJob {
        kind: KIND_SWEEP,
        queue: QUEUE_MATRIX_BACKGROUND,
        every: Duration::from_hours(1),
    }
}

/// Deletes the transactions recorded more than [`RETENTION`] before `now`; returns how many.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn sweep(state: &AppState, now: DateTime<Utc>) -> AppResult<u64> {
    let retention = TimeDelta::from_std(RETENTION).unwrap_or_default();
    let cutoff = now.checked_sub_signed(retention).unwrap_or(now);
    matrix_event_txn::sweep(&state.db, cutoff).await
}

/// The job handler of [`KIND_SWEEP`]: runs [`sweep`] at the current time.
///
/// A failed pass is retried; the next hour's pass runs regardless.
pub fn handle_sweep(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        let deleted = sweep(&state, Utc::now())
            .await
            .job_retry("matrix transaction sweep failed")?;
        info!(deleted, "matrix transaction sweep");
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        jobs::{JobError, scheduler::periodic_jobs},
        models::matrix_event_txn::{NewTxn, get, insert},
        protocols::{adapter::ProtocolAdapter as _, matrix::Matrix},
        test_support::{app_state, broken_state},
    };

    /// The first attempt of a job with a budget of three.
    const FIRST_ATTEMPT: AttemptInfo = AttemptInfo {
        attempts: 1,
        max_attempts: 3,
    };

    /// Records the transaction `txn_id` of `@a:t` on `DEV` at `at`, for the event `${txn_id}`.
    async fn record(state: &AppState, txn_id: &str, at: DateTime<Utc>) {
        let event_id = format!("${txn_id}");
        let written = insert(
            &state.db,
            &NewTxn {
                user_id: "@a:t",
                device_id: "DEV",
                txn_id,
                event_id: &event_id,
                inserted_at: at,
                scope: "",
            },
        )
        .await
        .expect("the transaction records");
        assert!(written, "the row was written");
    }

    #[tokio::test]
    async fn the_sweep_deletes_rows_older_than_a_day() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let now = Utc::now();
        record(&state, "stale", now - TimeDelta::hours(25)).await;
        record(&state, "fresh", now - TimeDelta::hours(23)).await;

        let deleted = sweep(&state, now).await.expect("the sweep runs");

        assert_eq!(deleted, 1, "only the stale row goes");
        assert_eq!(
            get(&state.db, "@a:t", "DEV", "", "stale")
                .await
                .expect("get"),
            None,
            "the stale transaction is forgotten"
        );
        assert!(
            get(&state.db, "@a:t", "DEV", "", "fresh")
                .await
                .expect("get")
                .is_some(),
            "the fresh one stays"
        );
    }

    #[tokio::test]
    async fn the_job_handler_sweeps_and_succeeds() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        record(&state, "stale", Utc::now() - TimeDelta::hours(48)).await;

        let outcome = handle_sweep(state.clone(), FIRST_ATTEMPT, json!({})).await;

        assert_eq!(outcome, Ok(()), "the job succeeds");
        assert_eq!(
            get(&state.db, "@a:t", "DEV", "", "stale")
                .await
                .expect("get"),
            None,
            "the stale row is gone"
        );
    }

    #[tokio::test]
    async fn the_job_retries_when_the_database_fails() {
        let state = broken_state().await;

        let outcome = handle_sweep(state, FIRST_ATTEMPT, json!({})).await;

        assert!(
            matches!(&outcome, Err(JobError::Retry(text)) if text.contains("matrix transaction sweep failed")),
            "a database failure is retryable, not {outcome:?}"
        );
    }

    #[test]
    fn the_sweep_is_scheduled_hourly_and_registered_by_the_adapter() {
        let scheduled = periodic_jobs()
            .into_iter()
            .find(|job| job.kind == KIND_SWEEP)
            .expect("the sweep is on the periodic schedule");
        assert_eq!(scheduled, sweep_job(), "from the entry here");
        assert_eq!(scheduled.queue, "matrix_background", "on its queue");
        assert_eq!(scheduled.every, Duration::from_hours(1), "every hour");
        assert!(
            Matrix
                .job_handlers()
                .iter()
                .any(|&(kind, _)| kind == KIND_SWEEP),
            "the adapter registers the handler"
        );
    }
}
