//! What becomes of a stored outlier: promoted into the graph, or forgotten.
//!
//! An outlier is held for its own sake and is not part of the timeline. When
//! the event is persisted again as a regular one its row is promoted in place.

use sqlx::{PgConnection, PgExecutor};

use super::MatrixEvent;
use crate::error::AppResult;

/// [`promote_outlier`]: gives a stored outlier its place in the graph.
///
/// `$5` moves it to the next position of the backfill sequence.
const PROMOTE_SQL: &str = "UPDATE matrix_events
       SET outlier = false, rejected_reason = $2, soft_failed = $3, topological_ordering = $4,
           stream_ordering = CASE WHEN $5::boolean THEN nextval('matrix_backfill_stream_seq')
                                  ELSE stream_ordering
                             END
     WHERE event_id = $1 AND outlier
 RETURNING *";

/// [`forget_rejected_outliers`]: deletes the rejected outliers of a room among `$2`, with their links.
///
/// Returns the number of events deleted.
const FORGET_REJECTED_OUTLIERS_SQL: &str = "WITH gone AS (
    DELETE FROM matrix_events
     WHERE room_id = $1 AND event_id = ANY($2::text[])
       AND outlier AND rejected_reason IS NOT NULL
 RETURNING event_id
), edges AS (
    DELETE FROM matrix_event_edges WHERE event_id IN (SELECT event_id FROM gone)
), auth AS (
    DELETE FROM matrix_event_auth WHERE event_id IN (SELECT event_id FROM gone)
)
SELECT count(*) FROM gone";

/// What [`promote_outlier`] sets on the stored outlier.
#[derive(Clone, Copy, Debug)]
pub struct Promotion<'a> {
    /// The event to promote.
    pub event_id: &'a str,
    /// Why the event failed the auth rules, if it did.
    pub rejected_reason: Option<&'a str>,
    /// Whether the event is soft-failed.
    pub soft_failed: bool,
    /// The event's new topological ordering.
    pub topological_ordering: i64,
    /// Whether the event is promoted as a backfilled one, to a negative position.
    pub backfilled: bool,
}

/// Turns the stored outlier `promotion.event_id` into an event with a place in the graph.
///
/// The flags, the rejection and the topological ordering change; the event
/// keeps its PDU and its links. It keeps its position too, unless it is
/// promoted as backfilled: then it takes the next negative `stream_ordering`,
/// as [`insert_backfilled`](super::insert_backfilled) gives a new event. The
/// answer is the updated row, or `None` when no event with that ID is stored or
/// it is not an outlier.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn promote_outlier(
    conn: &mut PgConnection,
    promotion: &Promotion<'_>,
) -> AppResult<Option<MatrixEvent>> {
    let promoted = sqlx::query_as::<_, MatrixEvent>(PROMOTE_SQL)
        .bind(promotion.event_id)
        .bind(promotion.rejected_reason)
        .bind(promotion.soft_failed)
        .bind(promotion.topological_ordering)
        .bind(promotion.backfilled)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(promoted)
}

/// Deletes the stored outliers among `event_ids` of `room_id` that are flagged rejected.
///
/// A rejected outlier moved nothing (no state, extremity or timeline), so
/// removing it leaves the room as it was; persisting the same event again
/// checks it afresh. Returns how many were deleted.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn forget_rejected_outliers<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    event_ids: &[String],
) -> AppResult<i64> {
    let deleted = sqlx::query_scalar::<_, i64>(FORGET_REJECTED_OUTLIERS_SQL)
        .bind(room_id)
        .bind(event_ids)
        .fetch_one(executor)
        .await?;
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::models::matrix_event::{NewMatrixEvent, insert};

    /// Stores an outlier `id` and returns its row.
    async fn outlier(conn: &mut PgConnection, id: &str) -> MatrixEvent {
        let body = json!({"type": "m.room.message", "content": {}});
        let new = NewMatrixEvent {
            event_id: id,
            room_id: "!outlier:example.test",
            kind: "m.room.message",
            state_key: None,
            sender: "@alice:example.test",
            origin_server_ts: 1,
            depth: 1,
            topological_ordering: 1,
            json: &body,
            outlier: true,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        };
        insert(conn, &new)
            .await
            .expect("the outlier inserts")
            .expect("the outlier is new")
    }

    /// The promotion of `event_id`, as backfilled or not.
    const fn promotion(event_id: &str, backfilled: bool) -> Promotion<'_> {
        Promotion {
            event_id,
            rejected_reason: None,
            soft_failed: false,
            topological_ordering: 7,
            backfilled,
        }
    }

    #[tokio::test]
    async fn only_a_backfilled_promotion_moves_to_a_negative_position() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let mut conn = db.pool().acquire().await.expect("a connection");
        let live = outlier(&mut conn, "$live").await;
        let old = outlier(&mut conn, "$old").await;

        let kept = promote_outlier(&mut conn, &promotion("$live", false))
            .await
            .expect("the promotion runs")
            .expect("an outlier is promoted");
        let moved = promote_outlier(&mut conn, &promotion("$old", true))
            .await
            .expect("the promotion runs")
            .expect("an outlier is promoted");
        let again = promote_outlier(&mut conn, &promotion("$old", true))
            .await
            .expect("the promotion runs");

        assert_eq!(kept.stream_ordering, live.stream_ordering, "kept");
        assert!(old.stream_ordering > 0, "stored at a live position");
        assert!(moved.stream_ordering < 0, "a backfilled position");
        assert!(!moved.outlier, "no longer an outlier");
        assert_eq!(moved.topological_ordering, 7, "the ordering is set");
        assert_eq!(again, None, "an event that is no outlier is left alone");
    }
}
