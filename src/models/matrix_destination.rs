//! Health of the servers outbound federation talks to.
//!
//! `matrix_destinations` holds one row per destination that is failing: when
//! the failures began, when the latest one happened and how long the
//! destination is left alone after it. [`record_failure`] writes a row,
//! [`get`] reads it and [`clear`] removes it when the destination answers
//! again. All times are milliseconds since the Unix epoch.

use sqlx::PgPool;

use crate::error::AppResult;

/// [`get`]: the row of one destination.
const GET_SQL: &str = "SELECT failure_ts, retry_last_ts, retry_interval_ms
 FROM matrix_destinations WHERE destination = $1";

/// [`record_failure`]: a first failure inserts, a later one moves the retry
/// fields and keeps `failure_ts`.
const FAILURE_SQL: &str = "INSERT INTO matrix_destinations
     (destination, failure_ts, retry_last_ts, retry_interval_ms)
 VALUES ($1, $2, $2, $3)
 ON CONFLICT (destination) DO UPDATE SET
     retry_last_ts = EXCLUDED.retry_last_ts,
     retry_interval_ms = EXCLUDED.retry_interval_ms";

/// [`clear`]: forgets one destination that is not catching up.
const CLEAR_SQL: &str =
    "DELETE FROM matrix_destinations WHERE destination = $1 AND mode = 'normal'";

/// [`clear`]: a destination that is catching up keeps its row and stops backing off.
const CLEAR_CATCH_UP_SQL: &str = "UPDATE matrix_destinations
 SET retry_last_ts = 0, retry_interval_ms = 0
 WHERE destination = $1 AND mode = 'catch_up'";

/// [`catching_up_among`]: which of the destinations are in catch-up mode.
const CATCHING_UP_SQL: &str = "SELECT destination FROM matrix_destinations
 WHERE destination = ANY($1) AND mode = 'catch_up'";

/// [`enter_catch_up`]: switches the mode, creating a healthy row if there is none.
const ENTER_CATCH_UP_SQL: &str = "INSERT INTO matrix_destinations
     (destination, failure_ts, retry_last_ts, retry_interval_ms, mode)
 VALUES ($1, $2, 0, 0, 'catch_up')
 ON CONFLICT (destination) DO UPDATE SET mode = 'catch_up'";

/// [`finish_catch_up`]: a row that is no longer failing is not needed any more.
const FINISH_DELETE_SQL: &str = "DELETE FROM matrix_destinations
 WHERE destination = $1 AND mode = 'catch_up' AND retry_last_ts + retry_interval_ms <= $2";

/// [`finish_catch_up`]: a row that is still failing goes back to normal mode.
const FINISH_UPDATE_SQL: &str =
    "UPDATE matrix_destinations SET mode = 'normal' WHERE destination = $1 AND mode = 'catch_up'";

/// The mode a destination normally runs in: its queue is sent as it is.
pub const MODE_NORMAL: &str = "normal";
/// The mode of a destination that was down too long: its queue was dropped.
pub const MODE_CATCH_UP: &str = "catch_up";

/// How a failing destination is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct DestinationHealth {
    /// When the current run of failures began.
    pub failure_ts: i64,
    /// When the latest failure was recorded.
    pub retry_last_ts: i64,
    /// How long after `retry_last_ts` the destination is left alone.
    pub retry_interval_ms: i64,
}

impl DestinationHealth {
    /// Whether the destination is still being left alone at `now_ms`.
    #[must_use]
    pub const fn is_backing_off(&self, now_ms: i64) -> bool {
        self.retry_last_ts.saturating_add(self.retry_interval_ms) > now_ms
    }
}

/// A failure to record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    /// When the request failed.
    pub at_ms: i64,
    /// How long the destination is left alone from then on.
    pub retry_interval_ms: i64,
}

/// The health row of `destination`, if it is failing.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get(pool: &PgPool, destination: &str) -> AppResult<Option<DestinationHealth>> {
    let health = sqlx::query_as::<_, DestinationHealth>(GET_SQL)
        .bind(destination)
        .fetch_optional(pool)
        .await?;
    Ok(health)
}

/// Records `failure` for `destination`, keeping when its failures began.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn record_failure(pool: &PgPool, destination: &str, failure: Failure) -> AppResult<()> {
    sqlx::query(FAILURE_SQL)
        .bind(destination)
        .bind(failure.at_ms)
        .bind(failure.retry_interval_ms)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// Forgets the failures of `destination`.
///
/// A destination in catch-up mode keeps its row, so that the mode survives;
/// it just stops backing off.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn clear(pool: &PgPool, destination: &str) -> AppResult<()> {
    sqlx::query(CLEAR_SQL)
        .bind(destination)
        .execute(pool)
        .await
        .map(drop)?;
    sqlx::query(CLEAR_CATCH_UP_SQL)
        .bind(destination)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// Which of `destinations` are in catch-up mode.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn catching_up_among(pool: &PgPool, destinations: &[String]) -> AppResult<Vec<String>> {
    let found = sqlx::query_scalar::<_, String>(CATCHING_UP_SQL)
        .bind(destinations)
        .fetch_all(pool)
        .await?;
    Ok(found)
}

/// Whether `destination` is in catch-up mode.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn is_catching_up(pool: &PgPool, destination: &str) -> AppResult<bool> {
    let found = catching_up_among(pool, &[destination.to_owned()]).await?;
    Ok(!found.is_empty())
}

/// Puts `destination` into catch-up mode at `now_ms`, keeping its back-off if it has one.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn enter_catch_up(pool: &PgPool, destination: &str, now_ms: i64) -> AppResult<()> {
    sqlx::query(ENTER_CATCH_UP_SQL)
        .bind(destination)
        .bind(now_ms)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// Returns `destination` to normal mode at `now_ms`.
///
/// The row goes away unless the destination is still backing off.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn finish_catch_up(pool: &PgPool, destination: &str, now_ms: i64) -> AppResult<()> {
    sqlx::query(FINISH_DELETE_SQL)
        .bind(destination)
        .bind(now_ms)
        .execute(pool)
        .await
        .map(drop)?;
    sqlx::query(FINISH_UPDATE_SQL)
        .bind(destination)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failure at `at_ms` with `interval` of quiet.
    const fn failure(at_ms: i64, retry_interval_ms: i64) -> Failure {
        Failure {
            at_ms,
            retry_interval_ms,
        }
    }

    /// The window is open until the last failure plus the interval.
    #[test]
    fn backing_off_until_the_interval_has_passed() {
        let health = DestinationHealth {
            failure_ts: 100,
            retry_last_ts: 1_000,
            retry_interval_ms: 500,
        };
        assert!(health.is_backing_off(1_499), "inside the window");
        assert!(!health.is_backing_off(1_500), "the window has closed");
        assert!(!health.is_backing_off(9_999), "long after");
    }

    /// A destination nobody failed on has no row.
    #[tokio::test]
    async fn unknown_destination_has_no_health() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let got = get(db.pool(), "nobody.example").await.expect("lookup");
        assert_eq!(got, None, "no failures, no row");
    }

    /// A second failure moves the retry fields and keeps the first `failure_ts`.
    #[tokio::test]
    async fn later_failures_keep_the_first_failure_time() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        record_failure(pool, "a.example", failure(1_000, 600_000))
            .await
            .expect("first failure");
        record_failure(pool, "a.example", failure(2_000_000, 1_200_000))
            .await
            .expect("second failure");
        let got = get(pool, "a.example").await.expect("lookup");
        assert_eq!(
            got,
            Some(DestinationHealth {
                failure_ts: 1_000,
                retry_last_ts: 2_000_000,
                retry_interval_ms: 1_200_000,
            }),
            "the run began at the first failure"
        );
    }

    /// A success keeps the row of a catching-up destination, healthy; finishing removes it.
    #[tokio::test]
    async fn catch_up_mode_survives_a_success_until_it_is_finished() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        record_failure(pool, "a.example", failure(1_000, 600_000))
            .await
            .expect("a fails");
        enter_catch_up(pool, "a.example", 2_000)
            .await
            .expect("switched");
        assert!(
            is_catching_up(pool, "a.example").await.expect("mode"),
            "in catch-up mode"
        );
        let found = catching_up_among(pool, &["a.example".to_owned(), "b.example".to_owned()])
            .await
            .expect("modes");
        assert_eq!(found, ["a.example"], "only a is catching up");

        clear(pool, "a.example").await.expect("a answers");

        let health = get(pool, "a.example").await.expect("lookup");
        assert_eq!(
            health,
            Some(DestinationHealth {
                failure_ts: 1_000,
                retry_last_ts: 0,
                retry_interval_ms: 0,
            }),
            "the row stays, no longer backing off"
        );

        finish_catch_up(pool, "a.example", 3_000)
            .await
            .expect("finished");
        assert_eq!(get(pool, "a.example").await.expect("lookup"), None, "gone");
        assert!(
            !is_catching_up(pool, "a.example").await.expect("mode"),
            "normal mode"
        );
    }

    /// A destination still backing off keeps its row, in normal mode, when catch-up finishes.
    #[tokio::test]
    async fn finishing_catch_up_keeps_a_row_that_is_still_failing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        record_failure(pool, "a.example", failure(1_000, 600_000))
            .await
            .expect("a fails");
        enter_catch_up(pool, "a.example", 2_000)
            .await
            .expect("switched");

        finish_catch_up(pool, "a.example", 3_000)
            .await
            .expect("finished");

        assert!(
            get(pool, "a.example").await.expect("lookup").is_some(),
            "still failing, still tracked"
        );
        assert!(
            !is_catching_up(pool, "a.example").await.expect("mode"),
            "but in normal mode"
        );
    }

    /// Clearing removes one destination and leaves the others.
    #[tokio::test]
    async fn clear_forgets_only_that_destination() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        record_failure(pool, "a.example", failure(1, 1))
            .await
            .expect("a fails");
        record_failure(pool, "b.example", failure(1, 1))
            .await
            .expect("b fails");
        clear(pool, "a.example").await.expect("a recovers");
        assert_eq!(
            get(pool, "a.example").await.expect("a"),
            None,
            "a forgotten"
        );
        assert!(
            get(pool, "b.example").await.expect("b").is_some(),
            "b still failing"
        );
        clear(pool, "a.example")
            .await
            .expect("clearing a healthy destination is fine");
    }
}
