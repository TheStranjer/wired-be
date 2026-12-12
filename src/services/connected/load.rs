//! The load check that makes Connected work yield.
//!
//! Every Connected job calls [`should_yield`] before each step of a batch
//! (each host, each post, each delete batch) and ends successfully when it
//! answers `true`: the next periodic run continues where the data says, so no
//! retry budget is spent.

use tracing::{debug, warn};

use crate::{error::AppResult, jobs::QUEUE_CONNECTED, state::AppState};

/// Due jobs on the other queues at which Connected work yields.
pub const BUSY_JOB_BACKLOG: i64 = 100;
/// Idle pool connections a maxed-out pool must keep for Connected work to run.
pub const MIN_IDLE_DB_CONNECTIONS: usize = 2;

/// Counts the due jobs outside the queue `$2`, stopping at `$1`.
const DUE_JOBS_SQL: &str = "SELECT count(*) FROM (
    SELECT 1 FROM jobs
     WHERE state IN ('available', 'retryable')
       AND run_at <= now()
       AND queue <> $2
     LIMIT $1
) due";

/// A snapshot of how loaded this process is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadSignal {
    /// Connections the pool holds now (`PgPool::size`).
    pub pool_size: u32,
    /// The pool's ceiling (`PgPool::options().get_max_connections()`).
    pub pool_max: u32,
    /// Idle connections right now (`PgPool::num_idle`).
    pub pool_idle: usize,
    /// Due jobs on every queue but `connected`, counted up to `BUSY_JOB_BACKLOG`.
    pub due_jobs: i64,
}

/// Whether `signal` says Connected work should stand aside.
#[must_use]
pub const fn is_busy_signal(signal: &LoadSignal) -> bool {
    (signal.pool_size >= signal.pool_max && signal.pool_idle < MIN_IDLE_DB_CONNECTIONS)
        || signal.due_jobs >= BUSY_JOB_BACKLOG
}

/// Reads the [`LoadSignal`] off `state`'s pool and the job table.
///
/// The pool is sampled before the count runs, so the check's own connection
/// does not count against it.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn read_signal(state: &AppState) -> AppResult<LoadSignal> {
    let pool_size = state.db.size();
    let pool_max = state.db.options().get_max_connections();
    let pool_idle = state.db.num_idle();
    let due_jobs = sqlx::query_scalar::<_, i64>(DUE_JOBS_SQL)
        .bind(BUSY_JOB_BACKLOG)
        .bind(QUEUE_CONNECTED)
        .fetch_one(&state.db)
        .await?;
    Ok(LoadSignal {
        pool_size,
        pool_max,
        pool_idle,
        due_jobs,
    })
}

/// Whether Connected work should yield now.
///
/// It should when the signal is busy, or when it could not be read (an
/// unreadable signal counts as busy). Logs why, naming `step`.
pub async fn should_yield(state: &AppState, step: &str) -> bool {
    match read_signal(state).await {
        Ok(signal) => {
            let busy = is_busy_signal(&signal);
            if busy {
                debug!(
                    step,
                    due_jobs = signal.due_jobs,
                    pool_idle = signal.pool_idle,
                    "connected work yields under load"
                );
            }
            busy
        }
        Err(err) => {
            warn!(%err, step, "connected load signal unreadable; yielding");
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeDelta, Utc};
    use serde_json::json;
    use sqlx::PgPool;

    use super::*;
    use crate::{
        jobs::QUEUE_DEFAULT,
        models::job::{NewJob, enqueue_batch},
        test_support::{app_state, broken_state},
    };

    /// Queues `count` jobs on `queue`, due at `run_at` (`None`: now).
    async fn queue_jobs(pool: &PgPool, queue: &str, count: usize, run_at: Option<DateTime<Utc>>) {
        let jobs: Vec<NewJob<'_>> = std::iter::repeat_with(|| NewJob {
            queue,
            kind: "test",
            args: json!({}),
            run_at,
            max_attempts: None,
            unique_key: None,
        })
        .take(count)
        .collect();
        let queued = enqueue_batch(pool, &jobs).await.expect("the jobs insert");
        assert_eq!(
            queued,
            u64::try_from(count).expect("a small count"),
            "every job inserts"
        );
    }

    #[test]
    fn a_maxed_pool_without_idle_connections_is_busy() {
        let starved = LoadSignal {
            pool_size: 10,
            pool_max: 10,
            pool_idle: 1,
            due_jobs: 0,
        };
        assert!(is_busy_signal(&starved), "a maxed pool with one idle");
        assert!(
            !is_busy_signal(&LoadSignal {
                pool_idle: 2,
                ..starved
            }),
            "a maxed pool with two idle"
        );
        assert!(
            !is_busy_signal(&LoadSignal {
                pool_size: 9,
                pool_idle: 0,
                ..starved
            }),
            "a pool that can still grow"
        );
    }

    #[tokio::test]
    async fn a_backlog_of_due_jobs_is_busy() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = app_state(&pool);

        queue_jobs(&pool, QUEUE_DEFAULT, 99, None).await;
        assert!(!should_yield(&state, "test").await, "99 due jobs are fine");

        queue_jobs(&pool, QUEUE_DEFAULT, 1, None).await;
        assert!(should_yield(&state, "test").await, "100 due jobs are busy");
    }

    #[tokio::test]
    async fn connected_jobs_do_not_count_toward_the_backlog() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();

        queue_jobs(&pool, QUEUE_CONNECTED, 100, None).await;

        assert!(
            !should_yield(&app_state(&pool), "test").await,
            "connected jobs never make connected work yield"
        );
    }

    #[tokio::test]
    async fn future_jobs_do_not_count() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();

        let later = Utc::now() + TimeDelta::hours(1);
        queue_jobs(&pool, QUEUE_DEFAULT, 100, Some(later)).await;

        assert!(
            !should_yield(&app_state(&pool), "test").await,
            "jobs that are not due are no backlog"
        );
    }

    #[tokio::test]
    async fn an_unreadable_signal_counts_as_busy() {
        let state = broken_state().await;

        assert!(
            should_yield(&state, "test").await,
            "a database that cannot answer yields"
        );
    }
}
