//! The `matrix_event_txns` table: the client transaction each sent event came from.
//!
//! `/send` records the device and the transaction id of the event it creates
//! with [`record`]. `/sync` asks [`txn_id_for`] which of the events it is about
//! to return were sent by the requesting device, so that only that device
//! sees `unsigned.transaction_id`.

use std::collections::HashMap;

use sqlx::PgExecutor;

use crate::error::AppResult;

/// [`record`]: stores a transaction; the first one stored for a key stays.
const RECORD_SQL: &str = "INSERT INTO matrix_event_txns (user_id, device_id, txn_id, event_id)
     VALUES ($1, $2, $3, $4)
ON CONFLICT DO NOTHING";

/// [`txn_id_for`]: the transactions of one device among some events.
const TXN_ID_FOR_SQL: &str = "SELECT event_id, txn_id FROM matrix_event_txns
  WHERE user_id = $1 AND device_id = $2 AND event_id = ANY($3)";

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

#[cfg(test)]
mod tests {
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
}
