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

/// [`last_gap`]: the newest visible event in `($2, $3]` with a prev event that is not stored as a live event.
const LAST_GAP_SQL: &str = "SELECT MAX(e.stream_ordering) FROM matrix_events e
     WHERE e.room_id = $1 AND NOT e.outlier AND e.rejected_reason IS NULL AND NOT e.soft_failed
       AND e.stream_ordering > $2 AND e.stream_ordering <= $3
       AND EXISTS (
           SELECT 1 FROM matrix_event_edges g
            WHERE g.event_id = e.event_id
              AND NOT EXISTS (
                  SELECT 1 FROM matrix_events p
                   WHERE p.event_id = g.prev_event_id AND NOT p.outlier
              )
       )";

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

/// The position of the newest event of the range that follows a gap, if any.
///
/// An event follows a gap when a prev event of it is not stored as a live
/// event (it is unknown, or only an outlier): history before it is missing
/// here, so a client that read up to `range.after` has not seen all of it.
/// The event at the returned position is the first one after the gap.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn last_gap<'e, E: PgExecutor<'e>>(
    executor: E,
    range: &StreamRange<'_>,
) -> AppResult<Option<i64>> {
    let position = sqlx::query_scalar::<_, Option<i64>>(LAST_GAP_SQL)
        .bind(range.room_id)
        .bind(range.after)
        .bind(range.up_to)
        .fetch_one(executor)
        .await?;
    Ok(position)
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

    /// Records that `event` follows `prev`.
    async fn follow(pool: &PgPool, event: &str, prev: &str) {
        sqlx::query("INSERT INTO matrix_event_edges (event_id, prev_event_id) VALUES ($1, $2)")
            .bind(event)
            .bind(prev)
            .execute(pool)
            .await
            .map(drop)
            .expect("the edge inserts");
    }

    #[tokio::test]
    async fn the_last_gap_is_the_newest_event_after_a_prev_that_is_not_live() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let room = "!gap:example.test";
        let first = store(pool, room, "$first", (false, false), false).await;
        let lost = store(pool, room, "$lost", (false, false), false).await;
        let known = store(pool, room, "$known", (false, false), false).await;
        let _outlier = store(pool, room, "$outlier", (false, true), false).await;
        let shallow = store(pool, room, "$shallow", (false, false), false).await;
        follow(pool, "$lost", "$never-stored").await;
        follow(pool, "$known", "$lost").await;
        follow(pool, "$shallow", "$outlier").await;
        let whole = StreamRange {
            room_id: room,
            after: 0,
            up_to: shallow.stream_ordering,
        };

        let newest = last_gap(pool, &whole).await.expect("reads");
        let before_shallow = StreamRange {
            up_to: known.stream_ordering,
            ..whole
        };
        let first_gap = last_gap(pool, &before_shallow).await.expect("reads");
        let after_lost = StreamRange {
            after: lost.stream_ordering,
            up_to: known.stream_ordering,
            ..whole
        };
        let none = last_gap(pool, &after_lost).await.expect("reads");
        let only_first = StreamRange {
            up_to: first.stream_ordering,
            ..whole
        };
        let nothing = last_gap(pool, &only_first).await.expect("reads");

        assert_eq!(
            newest,
            Some(shallow.stream_ordering),
            "a prev that is only an outlier is a gap"
        );
        assert_eq!(
            first_gap,
            Some(lost.stream_ordering),
            "a prev that is not stored is a gap"
        );
        assert_eq!(none, None, "the event after the lost one has its prev");
        assert_eq!(nothing, None, "an event without prevs is no gap");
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
