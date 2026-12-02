//! The outbound federation queue: PDUs and EDUs waiting for a destination.
//!
//! `matrix_federation_outbox` holds one row per item. A PDU row's payload is
//! the JSON string of the event ID; an EDU row's payload is the EDU itself.
//! [`next_batch`] reads a destination's oldest rows, [`delete`] removes the
//! ones a transaction carried, and [`delete_expired_edus`] drops the EDUs that
//! have gone stale.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;

use crate::error::AppResult;

/// The `kind` of a row holding an event ID.
pub const KIND_PDU: &str = "pdu";
/// The `kind` of a row holding an EDU.
pub const KIND_EDU: &str = "edu";

/// [`insert_pdu`]: one row per destination.
const INSERT_PDU_SQL: &str = "INSERT INTO matrix_federation_outbox (destination, kind, payload)
 SELECT destination, 'pdu', $2 FROM unnest($1::text[]) AS destination";

/// [`insert_edu`]: one row.
const INSERT_EDU_SQL: &str =
    "INSERT INTO matrix_federation_outbox (destination, kind, payload) VALUES ($1, 'edu', $2)";

/// [`next_batch`]: the oldest PDU rows and the oldest EDU rows, merged oldest first.
const BATCH_SQL: &str = "SELECT id, kind, payload FROM (
     (SELECT id, kind, payload FROM matrix_federation_outbox
       WHERE destination = $1 AND kind = 'pdu' ORDER BY id LIMIT $2)
     UNION ALL
     (SELECT id, kind, payload FROM matrix_federation_outbox
       WHERE destination = $1 AND kind = 'edu' ORDER BY id LIMIT $3)
 ) AS batch ORDER BY id";

/// [`delete`]: the rows of a sent transaction.
const DELETE_SQL: &str = "DELETE FROM matrix_federation_outbox WHERE id = ANY($1)";

/// [`delete_expired_edus`]: the EDUs queued before a cutoff.
const DELETE_EXPIRED_SQL: &str = "DELETE FROM matrix_federation_outbox
 WHERE destination = $1 AND kind = 'edu' AND inserted_at < $2";

/// [`delete_destination`]: everything queued for a destination.
const DELETE_DESTINATION_SQL: &str = "DELETE FROM matrix_federation_outbox WHERE destination = $1";

/// [`delete_presence_edus`]: the queued `m.presence` EDUs about one user.
const DELETE_PRESENCE_SQL: &str = "DELETE FROM matrix_federation_outbox
 WHERE destination = $1 AND kind = 'edu' AND payload->>'edu_type' = 'm.presence'
   AND payload->'content'->'push'->0->>'user_id' = $2";

/// [`destinations`]: every destination with a row.
const DESTINATIONS_SQL: &str =
    "SELECT DISTINCT destination FROM matrix_federation_outbox ORDER BY destination";

/// [`count`]: how many rows wait for a destination.
const COUNT_SQL: &str = "SELECT count(*) FROM matrix_federation_outbox WHERE destination = $1";

/// [`count_pdus`]: how many PDU rows wait for a destination.
const COUNT_PDUS_SQL: &str =
    "SELECT count(*) FROM matrix_federation_outbox WHERE destination = $1 AND kind = 'pdu'";

/// [`drop_pdus`]: deletes the PDU rows, first listing their rooms (at 0) for the destination.
const DROP_PDUS_SQL: &str = "WITH dropped AS (
     DELETE FROM matrix_federation_outbox
      WHERE destination = $1 AND kind = 'pdu'
     RETURNING payload #>> '{}' AS event_id
 ), rooms AS (
     INSERT INTO matrix_destination_rooms (destination, room_id, last_successful_stream_ordering)
     SELECT DISTINCT $1::text, e.room_id, 0
       FROM matrix_events e WHERE e.event_id IN (SELECT event_id FROM dropped)
     ON CONFLICT (destination, room_id) DO NOTHING
 )
 SELECT count(*) FROM dropped";

/// One queued PDU or EDU.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct OutboxRow {
    /// The row's id; rows leave a destination's queue in this order.
    pub id: i64,
    /// [`KIND_PDU`] or [`KIND_EDU`].
    pub kind: String,
    /// The event ID (a JSON string) of a PDU, or the JSON of an EDU.
    pub payload: Value,
}

/// Queues the event `event_id` for each of `destinations`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert_pdu(pool: &PgPool, destinations: &[String], event_id: &str) -> AppResult<()> {
    sqlx::query(INSERT_PDU_SQL)
        .bind(destinations)
        .bind(Value::String(event_id.to_owned()))
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// Queues the EDU `edu` for `destination`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert_edu(pool: &PgPool, destination: &str, edu: &Value) -> AppResult<()> {
    sqlx::query(INSERT_EDU_SQL)
        .bind(destination)
        .bind(edu)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// The oldest `pdu_cap` PDU rows and oldest `edu_cap` EDU rows of `destination`, oldest first.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn next_batch(
    pool: &PgPool,
    destination: &str,
    pdu_cap: i64,
    edu_cap: i64,
) -> AppResult<Vec<OutboxRow>> {
    let rows = sqlx::query_as::<_, OutboxRow>(BATCH_SQL)
        .bind(destination)
        .bind(pdu_cap)
        .bind(edu_cap)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Removes the rows with `ids`, and says how many there were.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete(pool: &PgPool, ids: &[i64]) -> AppResult<u64> {
    let deleted = sqlx::query(DELETE_SQL)
        .bind(ids)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(deleted)
}

/// Removes the EDUs of `destination` queued before `cutoff`, and says how many there were.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete_expired_edus(
    pool: &PgPool,
    destination: &str,
    cutoff: DateTime<Utc>,
) -> AppResult<u64> {
    let deleted = sqlx::query(DELETE_EXPIRED_SQL)
        .bind(destination)
        .bind(cutoff)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(deleted)
}

/// Removes everything queued for `destination`, and says how many rows there were.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete_destination(pool: &PgPool, destination: &str) -> AppResult<u64> {
    let deleted = sqlx::query(DELETE_DESTINATION_SQL)
        .bind(destination)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(deleted)
}

/// Removes the queued `m.presence` EDUs of `destination` about `user_id`; says how many.
///
/// A newer state of the user replaces the ones still waiting.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete_presence_edus(
    pool: &PgPool,
    destination: &str,
    user_id: &str,
) -> AppResult<u64> {
    let deleted = sqlx::query(DELETE_PRESENCE_SQL)
        .bind(destination)
        .bind(user_id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(deleted)
}

/// The destinations that have rows waiting, sorted.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn destinations(pool: &PgPool) -> AppResult<Vec<String>> {
    let found = sqlx::query_scalar::<_, String>(DESTINATIONS_SQL)
        .fetch_all(pool)
        .await?;
    Ok(found)
}

/// How many rows wait for `destination`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn count(pool: &PgPool, destination: &str) -> AppResult<i64> {
    let waiting = sqlx::query_scalar::<_, i64>(COUNT_SQL)
        .bind(destination)
        .fetch_one(pool)
        .await?;
    Ok(waiting)
}

/// How many PDU rows wait for `destination`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn count_pdus(pool: &PgPool, destination: &str) -> AppResult<i64> {
    let waiting = sqlx::query_scalar::<_, i64>(COUNT_PDUS_SQL)
        .bind(destination)
        .fetch_one(pool)
        .await?;
    Ok(waiting)
}

/// Removes the PDU rows of `destination` and says how many there were.
///
/// The rooms of the dropped events are listed in `matrix_destination_rooms`
/// (at 0 where they had no entry), so a catch-up finds them. EDU rows stay.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn drop_pdus(pool: &PgPool, destination: &str) -> AppResult<i64> {
    let dropped = sqlx::query_scalar::<_, i64>(DROP_PDUS_SQL)
        .bind(destination)
        .fetch_one(pool)
        .await?;
    Ok(dropped)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Queues `pdus` PDUs and `edus` EDUs for `destination`, interleaved.
    async fn fill(pool: &PgPool, destination: &str, pdus: usize, edus: usize) {
        for n in 0..pdus.max(edus) {
            if n < pdus {
                insert_pdu(pool, &[destination.to_owned()], &format!("$e{n}:x.test"))
                    .await
                    .expect("a PDU row");
            }
            if n < edus {
                insert_edu(pool, destination, &json!({"edu_type": "m.typing", "n": n}))
                    .await
                    .expect("an EDU row");
            }
        }
    }

    /// One PDU insert queues a row for every destination.
    #[tokio::test]
    async fn a_pdu_is_queued_for_each_destination() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let destinations = ["a.test".to_owned(), "b.test".to_owned()];
        insert_pdu(pool, &destinations, "$e:x.test")
            .await
            .expect("queued");
        for destination in &destinations {
            let rows = next_batch(pool, destination, 10, 10).await.expect("rows");
            assert_eq!(rows.len(), 1, "{destination}: one row");
            let row = rows.first().expect("one row");
            assert_eq!(row.kind, KIND_PDU, "{destination}: a PDU");
            assert_eq!(row.payload, json!("$e:x.test"), "{destination}: its id");
        }
    }

    /// The batch takes the oldest of each kind, up to each limit, in id order.
    #[tokio::test]
    async fn a_batch_is_limited_per_kind_and_oldest_first() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        fill(pool, "a.test", 5, 5).await;
        fill(pool, "b.test", 3, 3).await;

        let rows = next_batch(pool, "a.test", 2, 3).await.expect("rows");

        let pdus: Vec<&Value> = rows
            .iter()
            .filter(|row| row.kind == KIND_PDU)
            .map(|row| &row.payload)
            .collect();
        assert_eq!(pdus, [&json!("$e0:x.test"), &json!("$e1:x.test")], "2 PDUs");
        assert_eq!(
            rows.iter().filter(|row| row.kind == KIND_EDU).count(),
            3,
            "3 EDUs"
        );
        assert!(rows.iter().map(|row| row.id).is_sorted(), "in id order");
        assert_eq!(count(pool, "a.test").await.expect("count"), 10, "all kept");
    }

    /// Deleting by id removes those rows only.
    #[tokio::test]
    async fn delete_removes_the_named_rows() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        fill(pool, "a.test", 3, 0).await;
        let rows = next_batch(pool, "a.test", 10, 10).await.expect("rows");
        let ids: Vec<i64> = rows.iter().take(2).map(|row| row.id).collect();

        let deleted = delete(pool, &ids).await.expect("deleted");

        assert_eq!(deleted, 2, "two rows");
        assert_eq!(count(pool, "a.test").await.expect("count"), 1, "one left");
    }

    /// Only the EDUs older than the cutoff go.
    #[tokio::test]
    async fn expired_edus_are_deleted_but_not_pdus_or_fresh_edus() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        fill(pool, "a.test", 1, 2).await;
        sqlx::query(
            "UPDATE matrix_federation_outbox SET inserted_at = now() - interval '2 hours'
              WHERE kind IN ('pdu', 'edu') AND id <= (SELECT min(id) + 1 FROM matrix_federation_outbox)",
        )
        .execute(pool)
        .await
        .map(drop)
        .expect("back-dated");

        let cutoff = Utc::now() - chrono::TimeDelta::hours(1);
        let deleted = delete_expired_edus(pool, "a.test", cutoff)
            .await
            .expect("deleted");

        assert_eq!(deleted, 1, "the old EDU");
        let left = next_batch(pool, "a.test", 10, 10).await.expect("rows");
        assert_eq!(left.len(), 2, "the old PDU and the fresh EDU stay");
    }

    /// Only the presence EDUs about the named user, for the named destination, go.
    #[tokio::test]
    async fn presence_edus_of_one_user_are_deleted() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let about = |user: &str| json!({"edu_type": "m.presence", "content": {"push": [{"user_id": user}]}});
        insert_edu(pool, "a.test", &about("@u:x.test"))
            .await
            .expect("u for a");
        insert_edu(pool, "a.test", &about("@v:x.test"))
            .await
            .expect("v for a");
        insert_edu(pool, "b.test", &about("@u:x.test"))
            .await
            .expect("u for b");
        insert_edu(
            pool,
            "a.test",
            &json!({"edu_type": "m.typing", "content": {}}),
        )
        .await
        .expect("typing for a");

        let deleted = delete_presence_edus(pool, "a.test", "@u:x.test")
            .await
            .expect("deleted");

        assert_eq!(deleted, 1, "u's EDU for a.test");
        assert_eq!(
            count(pool, "a.test").await.expect("count"),
            2,
            "v and typing stay"
        );
        assert_eq!(
            count(pool, "b.test").await.expect("count"),
            1,
            "b.test stays"
        );
    }

    /// Dropping a destination clears its queue and no other.
    #[tokio::test]
    async fn a_destination_can_be_cleared() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        fill(pool, "a.test", 2, 1).await;
        fill(pool, "b.test", 1, 0).await;

        let deleted = delete_destination(pool, "a.test").await.expect("deleted");

        assert_eq!(deleted, 3, "all of a.test");
        assert_eq!(
            count(pool, "b.test").await.expect("count"),
            1,
            "b.test kept"
        );
    }
}
