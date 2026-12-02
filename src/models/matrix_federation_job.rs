//! The send jobs of outbound federation, moved ahead of their schedule.
//!
//! A `matrix.federation_send` job waits in `jobs` until its destination's
//! back-off ends. [`wake`] makes a waiting job due now, for a destination
//! that has just shown it is up; [`release_executing`] takes the jobs a
//! stopped process left `executing` back for the queue.

use sqlx::PgPool;

use crate::error::AppResult;

/// [`wake`]: a waiting job of one key is due now.
const WAKE_SQL: &str = "UPDATE jobs SET run_at = now(), updated_at = now()
 WHERE unique_key = $1 AND state IN ('available', 'retryable') AND run_at > now()";

/// [`release_executing`]: `executing` jobs of one kind go back to the queue, due now.
const RELEASE_SQL: &str = "UPDATE jobs
 SET state = 'retryable', run_at = now(), locked_at = NULL, updated_at = now()
 WHERE kind = $1 AND state = 'executing' AND attempts < max_attempts";

/// Makes the waiting job keyed `unique_key` due now, reporting how many rows changed.
///
/// A job that is due already, or running, is left as it is.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn wake(pool: &PgPool, unique_key: &str) -> AppResult<u64> {
    let woken = sqlx::query(WAKE_SQL)
        .bind(unique_key)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(woken)
}

/// Returns the `executing` jobs of `kind` to the queue, due now, reporting how many.
///
/// For startup, when no job of this process is running: a job still marked
/// `executing` belongs to a process that stopped, and would otherwise hold
/// its unique key until the stuck-job sweep settles it. A job at its attempt
/// budget is left to that sweep.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn release_executing(pool: &PgPool, kind: &str) -> AppResult<u64> {
    let released = sqlx::query(RELEASE_SQL)
        .bind(kind)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(released)
}
