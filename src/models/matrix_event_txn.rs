//! The `matrix_event_txns` table: the client transaction each sent event came from.
//!
//! `/send` holds a transaction with [`lock_txn`], looks it up with
//! [`find_sent`] (a retry finds its event) and records the one it creates with
//! [`insert`] before the event is stored, [`delete`]-ing it again if the event
//! is refused; [`record`] is [`insert`] without a time. `/sync` and the history
//! endpoints ask [`txn_id_for`] which of the events they are about to return
//! were sent by the requesting device, so that only that device sees
//! `unsigned.transaction_id`. [`sweep`] deletes the rows that outlived
//! [`RETENTION`]. Transaction IDs are scoped to the sending user, device and
//! endpoint path (the `scope`: [`send_scope`], [`redact_scope`]).

mod lock;

use std::{collections::HashMap, time::Duration};

use chrono::{DateTime, Utc};
use sqlx::PgExecutor;

pub use self::lock::{TxnKey, find_sent, lock_pool, lock_txn};
use crate::error::AppResult;

/// The scope of a `/send` transaction: the room and the event type in the path.
#[must_use]
pub fn send_scope(room_id: &str, event_type: &str) -> String {
    format!("send/{room_id}/{event_type}")
}

/// The scope of a `/redact` transaction: the room and the target event in the path.
#[must_use]
pub fn redact_scope(room_id: &str, target_id: &str) -> String {
    format!("redact/{room_id}/{target_id}")
}

/// How long a transaction is remembered: 24 hours.
pub const RETENTION: Duration = Duration::from_hours(24);

/// [`record`]: stores a transaction; the first one stored for a key stays.
const RECORD_SQL: &str = "INSERT INTO matrix_event_txns (user_id, device_id, txn_id, event_id)
     VALUES ($1, $2, $3, $4)
ON CONFLICT DO NOTHING";

/// [`insert`]: one transaction at a given time; the first write of a key stays.
const INSERT_SQL: &str = "INSERT INTO matrix_event_txns
       (user_id, device_id, txn_id, event_id, inserted_at, scope)
     VALUES ($1, $2, $3, $4, $5, $6)
ON CONFLICT DO NOTHING";

/// [`get`]: the event a transaction created.
const GET_SQL: &str = "SELECT event_id FROM matrix_event_txns
    WHERE user_id = $1 AND device_id = $2 AND scope = $3 AND txn_id = $4";

/// [`txn_id_for`]: the transactions of one device among some events.
const TXN_ID_FOR_SQL: &str = "SELECT event_id, txn_id FROM matrix_event_txns
  WHERE user_id = $1 AND device_id = $2 AND event_id = ANY($3)";

/// [`delete`]: forgets one transaction.
const DELETE_SQL: &str = "DELETE FROM matrix_event_txns
    WHERE user_id = $1 AND device_id = $2 AND scope = $3 AND txn_id = $4";

/// [`sweep`]: deletes the rows written before `$1`.
const SWEEP_SQL: &str = "DELETE FROM matrix_event_txns WHERE inserted_at < $1";

/// Which device sent an event, and in which transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventTxn<'a> {
    /// The full Matrix user ID of the sender.
    pub user: &'a str,
    /// The sending device's ID.
    pub device: &'a str,
    /// The client's transaction ID.
    pub txn: &'a str,
    /// The ID of the event the transaction created.
    pub event: &'a str,
}

/// A transaction to record, with the time it is recorded at.
#[derive(Clone, Copy, Debug)]
pub struct NewTxn<'a> {
    /// The full Matrix user ID of the sender.
    pub user_id: &'a str,
    /// The sending device.
    pub device_id: &'a str,
    /// The client's transaction ID.
    pub txn_id: &'a str,
    /// The event the transaction created.
    pub event_id: &'a str,
    /// When the transaction was recorded.
    pub inserted_at: DateTime<Utc>,
    /// The endpoint the transaction was sent to, see [`send_scope`].
    pub scope: &'a str,
}

/// Records that `txn` created its event.
///
/// A transaction (or an event) that is already recorded is left as it is.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn record<'e, E: PgExecutor<'e>>(executor: E, txn: &EventTxn<'_>) -> AppResult<()> {
    sqlx::query(RECORD_SQL)
        .bind(txn.user)
        .bind(txn.device)
        .bind(txn.txn)
        .bind(txn.event)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Records `txn`.
///
/// Returns whether the row was written: `false` when the user's device had
/// recorded the same transaction ID (or the event had a transaction) before,
/// which is left as it was.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert<'e, E: PgExecutor<'e>>(executor: E, txn: &NewTxn<'_>) -> AppResult<bool> {
    let written = sqlx::query(INSERT_SQL)
        .bind(txn.user_id)
        .bind(txn.device_id)
        .bind(txn.txn_id)
        .bind(txn.event_id)
        .bind(txn.inserted_at)
        .bind(txn.scope)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(written > 0)
}

/// The ID of the event the device's transaction `txn_id` at `scope` created, or `None`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    device_id: &str,
    scope: &str,
    txn_id: &str,
) -> AppResult<Option<String>> {
    let found = sqlx::query_scalar::<_, String>(GET_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(scope)
        .bind(txn_id)
        .fetch_optional(executor)
        .await?;
    Ok(found)
}

/// Forgets the device's transaction `txn_id` at `scope`, if it is recorded.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    device_id: &str,
    scope: &str,
    txn_id: &str,
) -> AppResult<()> {
    sqlx::query(DELETE_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(scope)
        .bind(txn_id)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// The transaction ids of those `event_ids` that `device_id` of `user_id` sent.
///
/// The answer maps an event id to its transaction id; an event another device
/// sent, or one with no recorded transaction, is absent.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn txn_id_for<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    device_id: &str,
    event_ids: &[String],
) -> AppResult<HashMap<String, String>> {
    if event_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (String, String)>(TXN_ID_FOR_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(event_ids)
        .fetch_all(executor)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Deletes the transactions recorded before `cutoff`; returns how many.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn sweep<'e, E: PgExecutor<'e>>(executor: E, cutoff: DateTime<Utc>) -> AppResult<u64> {
    let deleted = sqlx::query(SWEEP_SQL)
        .bind(cutoff)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;

    use super::*;

    /// A transaction of `device`.
    const fn txn<'a>(device_id: &'a str, txn_id: &'a str, event_id: &'a str) -> EventTxn<'a> {
        EventTxn {
            user: "@alice:example.test",
            device: device_id,
            txn: txn_id,
            event: event_id,
        }
    }

    /// A [`NewTxn`] of `@alice:example.test` on `DEV`, recorded at `at`.
    const fn new_txn<'a>(txn_id: &'a str, event_id: &'a str, at: DateTime<Utc>) -> NewTxn<'a> {
        NewTxn {
            user_id: "@alice:example.test",
            device_id: "DEV",
            txn_id,
            event_id,
            inserted_at: at,
            scope: "",
        }
    }

    /// Owned ids from literals.
    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[tokio::test]
    async fn only_the_sending_device_finds_its_transaction() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        record(db.pool(), &txn("ONE", "t1", "$a"))
            .await
            .expect("record");
        record(db.pool(), &txn("TWO", "t2", "$b"))
            .await
            .expect("record");
        let wanted = ids(&["$a", "$b", "$c"]);

        let first = txn_id_for(db.pool(), "@alice:example.test", "ONE", &wanted)
            .await
            .expect("read");
        assert_eq!(
            first,
            HashMap::from([("$a".to_owned(), "t1".to_owned())]),
            "device ONE sees its own transaction only"
        );
        let other = txn_id_for(db.pool(), "@bob:example.test", "ONE", &wanted)
            .await
            .expect("read");
        assert!(other.is_empty(), "another user sees none");
    }

    #[tokio::test]
    async fn a_recorded_transaction_is_not_overwritten() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        record(db.pool(), &txn("ONE", "t1", "$a"))
            .await
            .expect("record");
        record(db.pool(), &txn("ONE", "t1", "$z"))
            .await
            .expect("a repeat is a no-op");

        let found = txn_id_for(db.pool(), "@alice:example.test", "ONE", &ids(&["$a", "$z"]))
            .await
            .expect("read");
        assert_eq!(
            found,
            HashMap::from([("$a".to_owned(), "t1".to_owned())]),
            "the first event keeps the transaction"
        );
    }

    #[tokio::test]
    async fn no_events_means_no_query() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let found = txn_id_for(db.pool(), "@alice:example.test", "ONE", &[])
            .await
            .expect("read");
        assert!(found.is_empty(), "nothing asked, nothing found");
    }

    #[tokio::test]
    async fn insert_then_get_round_trips_and_the_first_write_wins() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let now = Utc::now();
        let first = insert(db.pool(), &new_txn("t1", "$one", now))
            .await
            .expect("insert");
        let repeat = insert(db.pool(), &new_txn("t1", "$two", now))
            .await
            .expect("insert");
        assert!(first, "the first write lands");
        assert!(!repeat, "a repeat is not written");
        assert_eq!(
            get(db.pool(), "@alice:example.test", "DEV", "", "t1")
                .await
                .expect("get"),
            Some("$one".to_owned()),
            "the first event stays"
        );
        assert_eq!(
            get(db.pool(), "@alice:example.test", "OTHER", "", "t1")
                .await
                .expect("get"),
            None,
            "another device has no such transaction"
        );
        assert_eq!(
            get(db.pool(), "@bob:example.test", "DEV", "", "t1")
                .await
                .expect("get"),
            None,
            "another user has no such transaction"
        );
    }

    #[tokio::test]
    async fn the_same_transaction_id_in_another_scope_is_another_transaction() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let now = Utc::now();
        let room_a = send_scope("!a:example.test", "m.room.message");
        let room_b = send_scope("!b:example.test", "m.room.message");
        let in_a = NewTxn {
            scope: &room_a,
            ..new_txn("t1", "$a", now)
        };
        let in_b = NewTxn {
            scope: &room_b,
            ..new_txn("t1", "$b", now)
        };
        assert!(
            insert(db.pool(), &in_a).await.expect("insert"),
            "room A lands"
        );
        assert!(
            insert(db.pool(), &in_b).await.expect("insert"),
            "room B lands"
        );

        let found_a = get(db.pool(), "@alice:example.test", "DEV", &room_a, "t1")
            .await
            .expect("get");
        let found_b = get(db.pool(), "@alice:example.test", "DEV", &room_b, "t1")
            .await
            .expect("get");
        assert_eq!(found_a, Some("$a".to_owned()), "room A keeps its event");
        assert_eq!(found_b, Some("$b".to_owned()), "room B has its own");
    }

    #[tokio::test]
    async fn delete_forgets_only_the_named_transaction() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let now = Utc::now();
        let gone = insert(db.pool(), &new_txn("t1", "$one", now))
            .await
            .expect("insert");
        let kept = insert(db.pool(), &new_txn("t2", "$two", now))
            .await
            .expect("insert");
        assert!(gone && kept, "both rows were written");

        delete(db.pool(), "@alice:example.test", "DEV", "", "t1")
            .await
            .expect("delete");

        let first = get(db.pool(), "@alice:example.test", "DEV", "", "t1").await;
        let second = get(db.pool(), "@alice:example.test", "DEV", "", "t2").await;
        assert_eq!(first.expect("get"), None, "the named one is gone");
        assert_eq!(
            second.expect("get"),
            Some("$two".to_owned()),
            "the other stays"
        );
    }

    #[test]
    fn scopes_name_the_endpoint() {
        assert_eq!(
            send_scope("!r:x", "m.room.message"),
            "send/!r:x/m.room.message"
        );
        assert_eq!(redact_scope("!r:x", "$e"), "redact/!r:x/$e");
    }

    #[tokio::test]
    async fn sweep_deletes_only_rows_older_than_the_cutoff() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let now = Utc::now();
        let old = insert(
            db.pool(),
            &new_txn("old", "$old", now - TimeDelta::hours(25)),
        )
        .await
        .expect("insert");
        let new = insert(db.pool(), &new_txn("new", "$new", now))
            .await
            .expect("insert");
        assert!(old && new, "both rows were written");
        let cutoff = now - TimeDelta::hours(24);

        let deleted = sweep(db.pool(), cutoff).await.expect("sweep");

        assert_eq!(deleted, 1, "one row");
        assert_eq!(
            get(db.pool(), "@alice:example.test", "DEV", "", "old")
                .await
                .expect("get"),
            None,
            "the old row is gone"
        );
        assert_eq!(
            get(db.pool(), "@alice:example.test", "DEV", "", "new")
                .await
                .expect("get"),
            Some("$new".to_owned()),
            "the new row stays"
        );
    }
}
