//! The outbound presence throttle (`matrix_presence_outbound`).
//!
//! Keep-alive presence goes to other servers at most once per user per
//! destination in a window. [`claim`] decides whether such an update may be
//! queued now or must wait; [`take_due`] hands back the ones whose wait is
//! over. A state change skips the wait but is noted with [`record_send`], so
//! the window runs from it.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgExecutor};

use crate::error::AppResult;

/// [`claim`]: records a send now, or marks the change pending inside the window.
///
/// `$3` is now and `$4` the start of the window: a last send after `$4` is
/// inside it. Returns `pending`.
const CLAIM_SQL: &str =
    "INSERT INTO matrix_presence_outbound (user_id, destination, last_sent_at, pending)
     VALUES ($1, $2, $3, false)
ON CONFLICT (user_id, destination) DO UPDATE SET
       pending = matrix_presence_outbound.last_sent_at > $4,
       last_sent_at = CASE WHEN matrix_presence_outbound.last_sent_at > $4
                           THEN matrix_presence_outbound.last_sent_at ELSE $3 END
  RETURNING pending";

/// [`record_send`]: notes a send now, clearing anything pending.
const RECORD_SEND_SQL: &str =
    "INSERT INTO matrix_presence_outbound (user_id, destination, last_sent_at, pending)
     VALUES ($1, $2, $3, false)
ON CONFLICT (user_id, destination) DO UPDATE SET
       pending = false,
       last_sent_at = $3";

/// [`take_due`]: the pending rows whose window ended by `$2`, sent as of `$1`.
const TAKE_DUE_SQL: &str = "UPDATE matrix_presence_outbound
     SET pending = false, last_sent_at = $1
   WHERE pending AND last_sent_at <= $2
RETURNING user_id, destination";

/// [`prune`]: the rows idle since before `$1`.
const PRUNE_SQL: &str =
    "DELETE FROM matrix_presence_outbound WHERE NOT pending AND last_sent_at < $1";

/// A user and destination whose pending presence is due.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct Due {
    /// The local user.
    pub user_id: String,
    /// The server to send to.
    pub destination: String,
}

/// Whether `user_id`'s presence may be queued for `destination` at `now`.
///
/// `window_start` is `now` minus the throttle window. `true` records the send;
/// `false` means one went out inside the window, so the change waits for
/// [`take_due`].
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn claim<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    destination: &str,
    now: DateTime<Utc>,
    window_start: DateTime<Utc>,
) -> AppResult<bool> {
    let pending = sqlx::query_scalar::<_, bool>(CLAIM_SQL)
        .bind(user_id)
        .bind(destination)
        .bind(now)
        .bind(window_start)
        .fetch_one(executor)
        .await?;
    Ok(!pending)
}

/// Notes that `user_id`'s presence is being queued for `destination` at `now`, whatever the window.
///
/// The send restarts the window and clears a change that was waiting, since
/// what is queued now is the newest state.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn record_send<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    destination: &str,
    now: DateTime<Utc>,
) -> AppResult<()> {
    sqlx::query(RECORD_SEND_SQL)
        .bind(user_id)
        .bind(destination)
        .bind(now)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Takes the pending rows whose last send was at or before `window_start`, stamping them `now`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn take_due<'e, E: PgExecutor<'e>>(
    executor: E,
    now: DateTime<Utc>,
    window_start: DateTime<Utc>,
) -> AppResult<Vec<Due>> {
    let due = sqlx::query_as::<_, Due>(TAKE_DUE_SQL)
        .bind(now)
        .bind(window_start)
        .fetch_all(executor)
        .await?;
    Ok(due)
}

/// Removes the rows with nothing pending whose last send was before `before`; says how many.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn prune<'e, E: PgExecutor<'e>>(executor: E, before: DateTime<Utc>) -> AppResult<u64> {
    let removed = sqlx::query(PRUNE_SQL)
        .bind(before)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;

    use super::*;

    /// The window the tests use.
    const WINDOW: TimeDelta = TimeDelta::seconds(30);

    /// A fixed instant `secs` after the epoch of the tests.
    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + secs, 0).expect("a valid timestamp")
    }

    /// Claims `a` for `b.test` at `secs`.
    async fn claim_at(pool: &sqlx::PgPool, secs: i64) -> bool {
        claim(pool, "@a:x.test", "b.test", at(secs), at(secs) - WINDOW)
            .await
            .expect("claimed")
    }

    /// The first claim sends; one inside the window waits; one after it sends.
    #[tokio::test]
    async fn a_claim_inside_the_window_waits() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();

        assert!(claim_at(pool, 0).await, "the first sends");
        assert!(!claim_at(pool, 10).await, "inside the window waits");
        assert!(!claim_at(pool, 29).await, "still inside");
        assert!(claim_at(pool, 30).await, "the window is over");
    }

    /// Pending rows come back once their window is over, and only once.
    #[tokio::test]
    async fn a_pending_row_is_due_after_the_window() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        assert!(claim_at(pool, 0).await, "sent");
        assert!(!claim_at(pool, 5).await, "pending");

        let early = take_due(pool, at(20), at(20) - WINDOW)
            .await
            .expect("early");
        assert!(early.is_empty(), "not yet due");

        let due = take_due(pool, at(30), at(30) - WINDOW).await.expect("due");
        assert_eq!(
            due,
            [Due {
                user_id: "@a:x.test".to_owned(),
                destination: "b.test".to_owned(),
            }],
            "due at 30 s"
        );
        let again = take_due(pool, at(60), at(60) - WINDOW)
            .await
            .expect("again");
        assert!(again.is_empty(), "taken once");
        assert!(!claim_at(pool, 40).await, "the take restarted the window");
    }

    /// A recorded send restarts the window and clears a pending change.
    #[tokio::test]
    async fn a_recorded_send_restarts_the_window_and_clears_pending() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        assert!(claim_at(pool, 0).await, "sent");
        assert!(!claim_at(pool, 5).await, "pending");

        record_send(pool, "@a:x.test", "b.test", at(10))
            .await
            .expect("recorded");

        let due = take_due(pool, at(100), at(100) - WINDOW)
            .await
            .expect("due");
        assert!(due.is_empty(), "nothing is pending after the send");
        assert!(!claim_at(pool, 20).await, "the window runs from the send");
        assert!(claim_at(pool, 40).await, "and ends 30 s after it");
    }

    /// Only idle, old rows are pruned.
    #[tokio::test]
    async fn prune_removes_old_idle_rows_only() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        assert!(claim_at(pool, 0).await, "sent");
        assert!(
            claim(pool, "@c:x.test", "b.test", at(1), at(1) - WINDOW)
                .await
                .expect("c sent")
        );
        assert!(!claim_at(pool, 5).await, "a is pending");

        let removed = prune(pool, at(100)).await.expect("pruned");

        assert_eq!(removed, 1, "only c, which is idle");
    }
}
