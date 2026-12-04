//! One request at a time per client transaction, across processes.
//!
//! A request takes [`lock_txn`] and keeps the returned database transaction
//! until it has answered, so a concurrent retry waits and then finds the event
//! with [`find_sent`]. The transaction writes nothing; ending it, or dropping
//! it with the request, releases the lock.
//!
//! The lock connections come from a pool of their own ([`lock_pool`]): the
//! holder builds and persists its event on the main pool, which waiters on the
//! same pool would otherwise exhaust, leaving the holder without a connection.

use std::sync::Arc;

use sqlx::{PgPool, Postgres, Transaction, postgres::PgPoolOptions};

use super::get;
use crate::error::AppResult;

/// [`lock_txn`]: waits for the advisory lock of a key, held to the transaction's end.
const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";

/// [`find_sent`]: forgets a key whose event was never stored as sent.
const DISCARD_UNSENT_SQL: &str = "DELETE FROM matrix_event_txns AS t
    WHERE t.user_id = $1 AND t.device_id = $2 AND t.scope = $3 AND t.txn_id = $4
      AND NOT EXISTS (
          SELECT 1 FROM matrix_events AS e
           WHERE e.event_id = t.event_id AND NOT e.outlier
             AND e.rejected_reason IS NULL AND NOT e.soft_failed)";

/// What names one client transaction.
#[derive(Clone, Copy, Debug)]
pub struct TxnKey<'a> {
    /// The full Matrix user ID of the sender.
    pub user_id: &'a str,
    /// The sending device.
    pub device_id: &'a str,
    /// The endpoint the transaction was sent to, see [`send_scope`](super::send_scope).
    pub scope: &'a str,
    /// The client's transaction ID.
    pub txn_id: &'a str,
}

impl TxnKey<'_> {
    /// The string the advisory lock hashes; the parts are kept apart by a unit separator.
    fn lock_name(&self) -> String {
        format!(
            "matrix-txn:{}\u{1f}{}\u{1f}{}\u{1f}{}",
            self.user_id, self.device_id, self.scope, self.txn_id
        )
    }
}

/// A lazy pool for the connections [`lock_txn`] holds, to the database of `db`.
///
/// It is as large as `db` and connects only when a transaction is locked.
#[must_use]
pub fn lock_pool(db: &PgPool) -> PgPool {
    PgPoolOptions::new()
        .max_connections(db.options().get_max_connections())
        .connect_lazy_with(Arc::unwrap_or_clone(db.connect_options()))
}

/// Waits until no other request holds `key`, and holds it.
///
/// `pool` is the [`lock_pool`]. The lock lasts as long as the returned
/// transaction: keep it until the request has answered.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn lock_txn(
    pool: &PgPool,
    key: &TxnKey<'_>,
) -> AppResult<Transaction<'static, Postgres>> {
    let mut held = pool.begin().await?;
    sqlx::query(LOCK_SQL)
        .bind(key.lock_name())
        .execute(&mut *held)
        .await
        .map(drop)?;
    Ok(held)
}

/// The event the transaction `key` already sent, or `None`. Call it under [`lock_txn`].
///
/// A transaction is recorded before its event is stored, so a request that was
/// cut off in between leaves a row naming no event. Such a row is deleted here
/// and the transaction counts as new; nobody else is writing it, as the caller
/// holds the lock.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn find_sent(db: &PgPool, key: &TxnKey<'_>) -> AppResult<Option<String>> {
    sqlx::query(DISCARD_UNSENT_SQL)
        .bind(key.user_id)
        .bind(key.device_id)
        .bind(key.scope)
        .bind(key.txn_id)
        .execute(db)
        .await
        .map(drop)?;
    get(db, key.user_id, key.device_id, key.scope, key.txn_id).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    /// The failsafe of a lock that should be free.
    const FAILSAFE: Duration = Duration::from_secs(10);

    /// A key of `@alice:example.test` on `device_id`.
    const fn key(device_id: &str) -> TxnKey<'_> {
        TxnKey {
            user_id: "@alice:example.test",
            device_id,
            scope: "send/!r:example.test/m.room.message",
            txn_id: "t1",
        }
    }

    /// Whether the lock of `key` is free, tried from the main pool and given back at once.
    async fn is_free(db: &PgPool, key: &TxnKey<'_>) -> bool {
        sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(key.lock_name())
            .fetch_one(db)
            .await
            .expect("the lock is tried")
    }

    #[tokio::test]
    async fn a_held_key_is_locked_until_the_guard_goes() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let locks = lock_pool(db.pool());

        let held = lock_txn(&locks, &key("ONE")).await.expect("the lock");

        assert!(!is_free(db.pool(), &key("ONE")).await, "the key is held");
        assert!(is_free(db.pool(), &key("TWO")).await, "another device");
        let other = timeout(FAILSAFE, lock_txn(&locks, &key("TWO")))
            .await
            .expect("another key does not wait")
            .expect("the lock");
        drop(other);
        drop(held);
        let again = timeout(FAILSAFE, lock_txn(&locks, &key("ONE")))
            .await
            .expect("a dropped guard releases the key")
            .expect("the lock");
        again.rollback().await.expect("the rollback");
    }

    #[tokio::test]
    async fn the_lock_pool_is_as_large_as_the_main_pool() {
        let db = crate::test_db::test_db().await.expect("test database slot");

        let locks = lock_pool(db.pool());

        assert_eq!(
            locks.options().get_max_connections(),
            db.pool().options().get_max_connections(),
            "the same size"
        );
    }

    #[tokio::test]
    async fn a_row_naming_no_stored_event_is_forgotten() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let wanted = key("ONE");
        let written = super::super::insert(
            db.pool(),
            &super::super::NewTxn {
                user_id: wanted.user_id,
                device_id: wanted.device_id,
                txn_id: wanted.txn_id,
                event_id: "$never-stored",
                inserted_at: chrono::Utc::now(),
                scope: wanted.scope,
            },
        )
        .await
        .expect("insert");
        assert!(written, "the row was written");

        let found = find_sent(db.pool(), &wanted).await.expect("find");

        assert_eq!(found, None, "nothing was sent");
        let left = get(
            db.pool(),
            wanted.user_id,
            wanted.device_id,
            wanted.scope,
            wanted.txn_id,
        )
        .await
        .expect("get");
        assert_eq!(left, None, "the row is gone");
    }
}
