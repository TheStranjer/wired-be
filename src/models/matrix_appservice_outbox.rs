//! The outbound application service queue: what awaits a push.
//!
//! `matrix_appservice_outbox` holds one row per item and service: room events,
//! ephemeral data, to-device messages and device-list changes.
//! [`next_transaction`] freezes the oldest unsent rows into a transaction with
//! the service's next ID (`matrix_appservice_streams`), or returns the one
//! still unanswered, so a retry carries the same rows under the same ID.
//! [`complete`] deletes an accepted transaction's rows, and the inbox messages
//! its to-device rows copied, and [`record_failure`] counts the failures that
//! set the back-off.

use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use crate::error::AppResult;

/// The `kind` of a row holding a room event.
pub const KIND_EVENT: &str = "event";
/// The `kind` of a row holding ephemeral data.
pub const KIND_EPHEMERAL: &str = "ephemeral";
/// The `kind` of a row holding a to-device message.
pub const KIND_TO_DEVICE: &str = "to_device";
/// The `kind` of a row holding a device-list change.
pub const KIND_DEVICE_LIST: &str = "device_list";
/// The most failures in a row counted: the back-off stops growing there.
pub const MAX_FAILURES: i32 = 9;

/// [`insert`]: one row per service.
const INSERT_SQL: &str = "INSERT INTO matrix_appservice_outbox (appservice_id, kind, payload)
 SELECT appservice_id, $2, $3 FROM unnest($1::text[]) AS appservice_id";

/// [`delete_superseded`]: the unsent ephemeral rows a newer state replaces.
const DELETE_SUPERSEDED_SQL: &str = "DELETE FROM matrix_appservice_outbox
 WHERE appservice_id = ANY($1) AND kind = 'ephemeral' AND txn_id IS NULL
   AND payload->>'type' = $2 AND payload->>$3 = $4";

/// [`next_transaction`]: makes sure the service has a stream row.
const ENSURE_STREAM_SQL: &str = "INSERT INTO matrix_appservice_streams (appservice_id)
 VALUES ($1) ON CONFLICT (appservice_id) DO NOTHING";

/// [`next_transaction`]: locks the stream row and reads its last ID.
const LOCK_STREAM_SQL: &str = "SELECT last_txn_id FROM matrix_appservice_streams
 WHERE appservice_id = $1 FOR UPDATE";

/// [`next_transaction`]: the rows of the unanswered transaction.
const PENDING_SQL: &str = "SELECT id, kind, payload, txn_id FROM matrix_appservice_outbox
 WHERE appservice_id = $1 AND txn_id IS NOT NULL ORDER BY id";

/// [`next_transaction`]: puts the oldest rows of each kind into a transaction.
const ASSIGN_SQL: &str = "UPDATE matrix_appservice_outbox SET txn_id = $2 WHERE id IN (
     (SELECT id FROM matrix_appservice_outbox
       WHERE appservice_id = $1 AND kind = 'event' ORDER BY id LIMIT $3)
     UNION ALL
     (SELECT id FROM matrix_appservice_outbox
       WHERE appservice_id = $1 AND kind = 'ephemeral' ORDER BY id LIMIT $4)
     UNION ALL
     (SELECT id FROM matrix_appservice_outbox
       WHERE appservice_id = $1 AND kind = 'to_device' ORDER BY id LIMIT $5)
     UNION ALL
     (SELECT id FROM matrix_appservice_outbox
       WHERE appservice_id = $1 AND kind = 'device_list' ORDER BY id LIMIT $6)
 )";

/// [`next_transaction`]: records the ID handed out.
const ADVANCE_SQL: &str =
    "UPDATE matrix_appservice_streams SET last_txn_id = $2 WHERE appservice_id = $1";

/// [`complete`]: the inbox messages an accepted transaction delivered.
const DELETE_DELIVERED_SQL: &str = "DELETE FROM matrix_device_inbox WHERE stream_id IN (
     SELECT inbox_stream_id FROM matrix_appservice_outbox
      WHERE appservice_id = $1 AND txn_id = $2 AND inbox_stream_id IS NOT NULL)";

/// [`complete`]: the rows of an accepted transaction.
const DELETE_TXN_SQL: &str =
    "DELETE FROM matrix_appservice_outbox WHERE appservice_id = $1 AND txn_id = $2";

/// [`complete`]: the back-off starts over.
const RESET_FAILURES_SQL: &str =
    "UPDATE matrix_appservice_streams SET failures = 0 WHERE appservice_id = $1";

/// [`record_failure`]: counts one more failure.
const COUNT_FAILURE_SQL: &str = "UPDATE matrix_appservice_streams
    SET failures = LEAST(failures + 1, $2)
  WHERE appservice_id = $1 RETURNING failures";

/// [`waiting_services`]: every service with a row.
const WAITING_SQL: &str =
    "SELECT DISTINCT appservice_id FROM matrix_appservice_outbox ORDER BY appservice_id";

/// [`count`]: how many rows wait for a service.
const COUNT_SQL: &str = "SELECT count(*) FROM matrix_appservice_outbox WHERE appservice_id = $1";

/// [`record_invite_push`]: marks an invite as pushed.
const RECORD_INVITE_SQL: &str = "INSERT INTO matrix_appservice_invite_pushes
 (appservice_id, event_id)
 SELECT appservice_id, $2 FROM unnest($1::text[]) AS appservice_id
 ON CONFLICT DO NOTHING";

/// [`take_invite_pushes`]: forgets the marks of one event, listing their services.
const TAKE_INVITE_SQL: &str =
    "DELETE FROM matrix_appservice_invite_pushes WHERE event_id = $1 RETURNING appservice_id";

/// One queued item.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct AppServiceRow {
    /// The row's id; rows leave a service's queue in this order.
    pub id: i64,
    /// [`KIND_EVENT`], [`KIND_EPHEMERAL`], [`KIND_TO_DEVICE`] or [`KIND_DEVICE_LIST`].
    pub kind: String,
    /// An event ID (a JSON string), a client-format event, an ephemeral or
    /// to-device item, or a `{user_id, left}` device-list change.
    pub payload: Value,
    /// The transaction the row is in.
    pub txn_id: Option<i64>,
}

/// The most rows of each kind one transaction takes.
#[derive(Clone, Copy, Debug)]
pub struct Caps {
    /// Room events.
    pub events: i64,
    /// Ephemeral items.
    pub ephemeral: i64,
    /// To-device messages.
    pub to_device: i64,
    /// Device-list changes.
    pub device_lists: i64,
}

/// A transaction to send: its ID and rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingTransaction {
    /// The transaction ID, increasing per service.
    pub txn_id: i64,
    /// Its rows, oldest first.
    pub rows: Vec<AppServiceRow>,
}

/// Queues `payload` as a `kind` row for each service of `ids`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert(pool: &PgPool, ids: &[String], kind: &str, payload: &Value) -> AppResult<()> {
    sqlx::query(INSERT_SQL)
        .bind(ids)
        .bind(kind)
        .bind(payload)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// Drops the unsent ephemeral rows of `ids` of type `kind` whose `field` is `value`.
///
/// Typing and presence describe a current state, so a newer one replaces them.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete_superseded(
    pool: &PgPool,
    ids: &[String],
    (kind, field, value): (&str, &str, &str),
) -> AppResult<()> {
    sqlx::query(DELETE_SUPERSEDED_SQL)
        .bind(ids)
        .bind(kind)
        .bind(field)
        .bind(value)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// The rows of the service's unanswered transaction.
async fn pending(conn: &mut PgConnection, id: &str) -> AppResult<Vec<AppServiceRow>> {
    let rows = sqlx::query_as::<_, AppServiceRow>(PENDING_SQL)
        .bind(id)
        .fetch_all(conn)
        .await?;
    Ok(rows)
}

/// The transaction to send to the service `id` next, `None` when nothing waits.
///
/// An unanswered transaction is returned unchanged. Otherwise the oldest rows,
/// up to `caps`, form a new one under the next ID.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn next_transaction(
    pool: &PgPool,
    id: &str,
    caps: Caps,
) -> AppResult<Option<PendingTransaction>> {
    let mut tx = pool.begin().await?;
    sqlx::query(ENSURE_STREAM_SQL)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map(drop)?;
    let last: i64 = sqlx::query_scalar(LOCK_STREAM_SQL)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let mut rows = pending(&mut tx, id).await?;
    if rows.is_empty() {
        let next = last.saturating_add(1);
        let assigned = sqlx::query(ASSIGN_SQL)
            .bind(id)
            .bind(next)
            .bind(caps.events)
            .bind(caps.ephemeral)
            .bind(caps.to_device)
            .bind(caps.device_lists)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if assigned > 0 {
            sqlx::query(ADVANCE_SQL)
                .bind(id)
                .bind(next)
                .execute(&mut *tx)
                .await
                .map(drop)?;
            rows = pending(&mut tx, id).await?;
        }
    }
    tx.commit().await?;
    let txn_id = rows.first().and_then(|row| row.txn_id);
    Ok(txn_id.map(|txn_id| PendingTransaction { txn_id, rows }))
}

/// Deletes the rows of the accepted transaction `txn_id` and resets the back-off.
///
/// The to-device messages the transaction carried leave their devices' inboxes
/// in the same database transaction.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn complete(pool: &PgPool, id: &str, txn_id: i64) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    for statement in [DELETE_DELIVERED_SQL, DELETE_TXN_SQL] {
        sqlx::query(statement)
            .bind(id)
            .bind(txn_id)
            .execute(&mut *tx)
            .await
            .map(drop)?;
    }
    tx.commit().await?;
    sqlx::query(RESET_FAILURES_SQL)
        .bind(id)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// Counts a failed send to `id`; the failures in a row, at most [`MAX_FAILURES`].
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn record_failure(pool: &PgPool, id: &str) -> AppResult<i32> {
    let failures = sqlx::query_scalar::<_, i32>(COUNT_FAILURE_SQL)
        .bind(id)
        .bind(MAX_FAILURES)
        .fetch_one(pool)
        .await?;
    Ok(failures)
}

/// The services that have rows waiting, sorted.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn waiting_services(pool: &PgPool) -> AppResult<Vec<String>> {
    let found = sqlx::query_scalar::<_, String>(WAITING_SQL)
        .fetch_all(pool)
        .await?;
    Ok(found)
}

/// How many rows wait for the service `id`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn count(pool: &PgPool, id: &str) -> AppResult<i64> {
    let waiting = sqlx::query_scalar::<_, i64>(COUNT_SQL)
        .bind(id)
        .fetch_one(pool)
        .await?;
    Ok(waiting)
}

/// Marks the invite `event_id` as pushed to each service of `ids`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn record_invite_push(pool: &PgPool, ids: &[String], event_id: &str) -> AppResult<()> {
    sqlx::query(RECORD_INVITE_SQL)
        .bind(ids)
        .bind(event_id)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// The services the invite `event_id` was marked as pushed to, forgetting the marks.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn take_invite_pushes(pool: &PgPool, event_id: &str) -> AppResult<Vec<String>> {
    let ids = sqlx::query_scalar::<_, String>(TAKE_INVITE_SQL)
        .bind(event_id)
        .fetch_all(pool)
        .await?;
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Small limits, to see them applied.
    const CAPS: Caps = Caps {
        events: 2,
        ephemeral: 1,
        to_device: 1,
        device_lists: 1,
    };

    /// Queues `count` rows of `kind` for the service `a`.
    async fn fill(pool: &PgPool, kind: &str, count: usize) {
        for n in 0..count {
            insert(pool, &["a".to_owned()], kind, &json!({ "n": n }))
                .await
                .expect("a row");
        }
    }

    /// The transaction of the service `a`.
    async fn next(pool: &PgPool) -> Option<PendingTransaction> {
        next_transaction(pool, "a", CAPS).await.expect("reads")
    }

    #[tokio::test]
    async fn a_transaction_is_frozen_until_completed_and_ids_increase() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        assert!(next(pool).await.is_none(), "nothing queued");
        fill(pool, KIND_EVENT, 3).await;
        fill(pool, KIND_EPHEMERAL, 2).await;

        let first = next(pool).await.expect("a transaction");
        assert_eq!(first.txn_id, 1, "the first ID");
        assert_eq!(first.rows.len(), 3, "two events and one ephemeral");
        fill(pool, KIND_EVENT, 1).await;
        assert_eq!(next(pool).await.as_ref(), Some(&first), "unchanged");

        complete(pool, "a", 1).await.expect("completes");
        let second = next(pool).await.expect("the rest");
        assert_eq!(second.txn_id, 2, "increasing");
        assert_eq!(second.rows.len(), 3, "two events and one ephemeral");
        complete(pool, "a", 2).await.expect("completes");
        assert!(next(pool).await.is_none(), "drained");
        assert_eq!(count(pool, "a").await.expect("count"), 0);
    }

    #[tokio::test]
    async fn each_kind_has_its_own_cap() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        fill(pool, KIND_TO_DEVICE, 2).await;
        fill(pool, KIND_DEVICE_LIST, 2).await;

        let first = next(pool).await.expect("a transaction");
        let kinds: Vec<&str> = first.rows.iter().map(|row| row.kind.as_str()).collect();
        assert_eq!(kinds, [KIND_TO_DEVICE, KIND_DEVICE_LIST]);
        complete(pool, "a", first.txn_id).await.expect("completes");
        let second = next(pool).await.expect("the rest");
        assert_eq!(second.rows.len(), 2, "one of each");
    }

    #[tokio::test]
    async fn failures_count_up_to_the_cap_and_a_success_resets_them() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        assert!(next(pool).await.is_none(), "creates the stream");
        for expected in 1..=MAX_FAILURES {
            assert_eq!(record_failure(pool, "a").await.expect("counted"), expected);
        }
        assert_eq!(
            record_failure(pool, "a").await.expect("counted"),
            MAX_FAILURES,
            "capped"
        );
        complete(pool, "a", 0).await.expect("completes");
        assert_eq!(record_failure(pool, "a").await.expect("counted"), 1);
    }

    #[tokio::test]
    async fn only_unsent_rows_of_the_same_subject_are_superseded() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let ids = ["a".to_owned()];
        let typing = |room: &str| json!({"type": "m.typing", "room_id": room});
        insert(pool, &ids, KIND_EPHEMERAL, &typing("!r"))
            .await
            .expect("in flight");
        let _frozen = next(pool).await.expect("a transaction");
        for room in ["!r", "!s"] {
            insert(pool, &ids, KIND_EPHEMERAL, &typing(room))
                .await
                .expect("waiting");
        }

        delete_superseded(pool, &ids, ("m.typing", "room_id", "!r"))
            .await
            .expect("deletes");

        assert_eq!(count(pool, "a").await.expect("count"), 2, "sent and !s");
    }

    #[tokio::test]
    async fn invite_marks_are_taken_once() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        record_invite_push(pool, &["a".to_owned()], "$i")
            .await
            .expect("marked");
        assert_eq!(take_invite_pushes(pool, "$i").await.expect("taken"), ["a"]);
        assert_eq!(
            take_invite_pushes(pool, "$i").await.expect("none left"),
            Vec::<String>::new()
        );
    }
}
