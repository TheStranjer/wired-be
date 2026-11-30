//! Reads of `matrix_events` by stream position, for `/sync`.
//!
//! A sync response covers the events a room gained in `(since, now]`, the
//! positions of `matrix_events.stream_ordering`. Backfilled events have
//! negative positions and so never fall in a range that starts at 0 or above.
//! Outliers, rejected events and soft-failed events are never returned.

use sqlx::PgExecutor;

use super::matrix_event::MatrixEvent;
use crate::error::AppResult;

/// [`events_in_range`]: a room's events in `($2, $3]`, newest first.
const RANGE_SQL: &str = "SELECT * FROM matrix_events
     WHERE room_id = $1 AND NOT outlier AND rejected_reason IS NULL AND NOT soft_failed
       AND stream_ordering > $2 AND stream_ordering <= $3
  ORDER BY stream_ordering DESC
     LIMIT $4";

/// [`rooms_with_events`]: which of the rooms in `$1` have an event in `($2, $3]`.
const ROOMS_WITH_EVENTS_SQL: &str = "SELECT DISTINCT room_id FROM matrix_events
     WHERE room_id = ANY($1) AND NOT outlier AND rejected_reason IS NULL AND NOT soft_failed
       AND stream_ordering > $2 AND stream_ordering <= $3";

/// A room's stream positions to read: `(after, up_to]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamRange<'a> {
    /// The room.
    pub room_id: &'a str,
    /// The position the range starts after; the event at it is not returned.
    pub after: i64,
    /// The last position in the range; the event at it is returned.
    pub up_to: i64,
}

/// Up to `limit` events of the range, newest first.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn events_in_range<'e, E: PgExecutor<'e>>(
    executor: E,
    range: &StreamRange<'_>,
    limit: i64,
) -> AppResult<Vec<MatrixEvent>> {
    let rows = sqlx::query_as::<_, MatrixEvent>(RANGE_SQL)
        .bind(range.room_id)
        .bind(range.after)
        .bind(range.up_to)
        .bind(limit)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// The rooms of `room_ids` that have an event in `(after, up_to]`, sorted.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn rooms_with_events<'e, E: PgExecutor<'e>>(
    executor: E,
    room_ids: &[String],
    after: i64,
    up_to: i64,
) -> AppResult<Vec<String>> {
    let mut rooms = sqlx::query_scalar::<_, String>(ROOMS_WITH_EVENTS_SQL)
        .bind(room_ids)
        .bind(after)
        .bind(up_to)
        .fetch_all(executor)
        .await?;
    rooms.sort();
    Ok(rooms)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use super::*;
    use crate::models::matrix_event::{NewMatrixEvent, insert, insert_backfilled};

    /// Stores a message `id` in `room`, flagged by `soft_failed` and `outlier`, and returns it.
    async fn store(
        pool: &PgPool,
        room: &str,
        id: &str,
        flags: (bool, bool),
        backfilled: bool,
    ) -> MatrixEvent {
        let body = json!({"type": "m.room.message", "content": {}});
        let new = NewMatrixEvent {
            event_id: id,
            room_id: room,
            kind: "m.room.message",
            state_key: None,
            sender: "@alice:example.test",
            origin_server_ts: 1_700_000_000_000,
            depth: 1,
            topological_ordering: 1,
            json: &body,
            outlier: flags.1,
            rejected_reason: None,
            soft_failed: flags.0,
            prev_events: &[],
            auth_events: &[],
        };
        let mut conn = pool.acquire().await.expect("a connection");
        let stored = if backfilled {
            insert_backfilled(&mut conn, &new).await
        } else {
            insert(&mut conn, &new).await
        };
        stored
            .expect("the event inserts")
            .expect("the event is new")
    }

    #[tokio::test]
    async fn a_range_holds_the_visible_live_events_newest_first() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let old = store(pool, "!a:example.test", "$old", (false, false), true).await;
        let first = store(pool, "!a:example.test", "$first", (false, false), false).await;
        let _soft = store(pool, "!a:example.test", "$soft", (true, false), false).await;
        let _outlier = store(pool, "!a:example.test", "$outlier", (false, true), false).await;
        let last = store(pool, "!a:example.test", "$last", (false, false), false).await;
        let _other = store(pool, "!b:example.test", "$other", (false, false), false).await;
        assert!(
            old.stream_ordering < 0,
            "a backfilled event has a negative position"
        );

        let range = StreamRange {
            room_id: "!a:example.test",
            after: 0,
            up_to: last.stream_ordering,
        };
        let all = events_in_range(pool, &range, 10)
            .await
            .expect("the range reads");
        let ids: Vec<&str> = all.iter().map(|event| event.event_id.as_str()).collect();
        assert_eq!(ids, ["$last", "$first"], "live, visible, newest first");

        let after_first = StreamRange {
            after: first.stream_ordering,
            ..range
        };
        let newer = events_in_range(pool, &after_first, 10)
            .await
            .expect("reads");
        assert_eq!(newer.len(), 1, "the event at `after` is not in the range");

        let limited = events_in_range(pool, &range, 1).await.expect("reads");
        assert_eq!(limited.len(), 1, "the limit applies");
    }

    #[tokio::test]
    async fn rooms_with_events_names_the_rooms_with_news() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let quiet = store(pool, "!quiet:example.test", "$quiet", (false, false), false).await;
        let busy = store(pool, "!busy:example.test", "$busy", (false, false), false).await;
        let rooms = vec![
            "!busy:example.test".to_owned(),
            "!quiet:example.test".to_owned(),
            "!none:example.test".to_owned(),
        ];

        let news = rooms_with_events(pool, &rooms, quiet.stream_ordering, busy.stream_ordering)
            .await
            .expect("the rooms read");

        assert_eq!(
            news,
            ["!busy:example.test"],
            "only the room with an event after the position"
        );
    }
}
