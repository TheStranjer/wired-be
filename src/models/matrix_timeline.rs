//! Paged reads of a room's events around a position, and the room versions they need.
//!
//! The client history endpoints (`/context`, `/timestamp_to_event`) walk a
//! room's timeline in one of four orders: by `(topological_ordering,
//! stream_ordering)` or by `(origin_server_ts, stream_ordering)`, each towards
//! older or newer events. A [`Position`] is a point in one of those orders and
//! every read is strictly beyond it. Only events a client may be shown are
//! read: not outliers, not rejected, not soft-failed.

use std::collections::HashMap;

use sqlx::PgExecutor;

use super::matrix_event::{Direction, MatrixEvent};
use crate::error::AppResult;

/// [`page`] towards older events by topological order.
const TOPOLOGICAL_BEFORE_SQL: &str = "SELECT * FROM matrix_events
     WHERE room_id = $1
       AND NOT outlier AND NOT soft_failed AND rejected_reason IS NULL
       AND (topological_ordering, stream_ordering) < ($2, $3)
  ORDER BY topological_ordering DESC, stream_ordering DESC
     LIMIT $4";

/// [`page`] towards newer events by topological order.
const TOPOLOGICAL_AFTER_SQL: &str = "SELECT * FROM matrix_events
     WHERE room_id = $1
       AND NOT outlier AND NOT soft_failed AND rejected_reason IS NULL
       AND (topological_ordering, stream_ordering) > ($2, $3)
  ORDER BY topological_ordering ASC, stream_ordering ASC
     LIMIT $4";

/// [`page`] towards older events by `origin_server_ts`.
const TIMESTAMP_BEFORE_SQL: &str = "SELECT * FROM matrix_events
     WHERE room_id = $1
       AND NOT outlier AND NOT soft_failed AND rejected_reason IS NULL
       AND (origin_server_ts, stream_ordering) < ($2, $3)
  ORDER BY origin_server_ts DESC, stream_ordering DESC
     LIMIT $4";

/// [`page`] towards newer events by `origin_server_ts`.
const TIMESTAMP_AFTER_SQL: &str = "SELECT * FROM matrix_events
     WHERE room_id = $1
       AND NOT outlier AND NOT soft_failed AND rejected_reason IS NULL
       AND (origin_server_ts, stream_ordering) > ($2, $3)
  ORDER BY origin_server_ts ASC, stream_ordering ASC
     LIMIT $4";

/// [`room_versions`]: the version of each room in `$1`.
const ROOM_VERSIONS_SQL: &str = "SELECT room_id, room_version
       FROM matrix_rooms
      WHERE room_id = ANY($1::text[])";

/// [`has_gap_from`]: whether a visible event stamped at or after `$2` lacks a prev event.
const GAP_FROM_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM matrix_events e
     WHERE e.room_id = $1 AND NOT e.outlier AND e.rejected_reason IS NULL
       AND e.origin_server_ts >= $2
       AND EXISTS (
           SELECT 1 FROM matrix_event_edges g
            WHERE g.event_id = e.event_id
              AND NOT EXISTS (
                  SELECT 1 FROM matrix_events p
                   WHERE p.event_id = g.prev_event_id AND NOT p.outlier
              )
       )
)";

/// The order a timeline is read in, and the way along it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Towards older events, by topological then stream ordering.
    TopologicalBefore,
    /// Towards newer events, by topological then stream ordering.
    TopologicalAfter,
    /// Towards older events, by `origin_server_ts` then stream ordering.
    TimestampBefore,
    /// Towards newer events, by `origin_server_ts` then stream ordering.
    TimestampAfter,
}

impl Order {
    /// The timestamp order that walks the way `direction` names.
    #[must_use]
    pub const fn by_timestamp(direction: Direction) -> Self {
        match direction {
            Direction::Forwards => Self::TimestampAfter,
            Direction::Backwards => Self::TimestampBefore,
        }
    }

    /// The position just before (towards newer) or after (towards older) every event stamped `ts`.
    ///
    /// Reads are strictly beyond a position, so a read towards newer events
    /// from here starts with the events stamped `ts`, and one towards older
    /// events ends with them.
    #[must_use]
    pub const fn start_at(self, ts: i64) -> Position {
        match self {
            Self::TimestampAfter | Self::TopologicalAfter => Position {
                key: ts.saturating_sub(1),
                stream: i64::MAX,
            },
            Self::TimestampBefore | Self::TopologicalBefore => Position {
                key: ts.saturating_add(1),
                stream: i64::MIN,
            },
        }
    }

    /// The page query of this order.
    const fn sql(self) -> &'static str {
        match self {
            Self::TopologicalBefore => TOPOLOGICAL_BEFORE_SQL,
            Self::TopologicalAfter => TOPOLOGICAL_AFTER_SQL,
            Self::TimestampBefore => TIMESTAMP_BEFORE_SQL,
            Self::TimestampAfter => TIMESTAMP_AFTER_SQL,
        }
    }

    /// Where `event` sits in this order.
    #[must_use]
    pub const fn position_of(self, event: &MatrixEvent) -> Position {
        let key = match self {
            Self::TopologicalBefore | Self::TopologicalAfter => event.topological_ordering,
            Self::TimestampBefore | Self::TimestampAfter => event.origin_server_ts,
        };
        Position {
            key,
            stream: event.stream_ordering,
        }
    }
}

/// A point in an [`Order`]: the primary key (depth or timestamp) and the stream ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    /// The `topological_ordering` or `origin_server_ts`, by the order.
    pub key: i64,
    /// The `stream_ordering`, which breaks ties in `key`.
    pub stream: i64,
}

/// Up to `limit` events of `room_id` strictly beyond `from` in `order`, nearest first.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn page<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    order: Order,
    from: Position,
    limit: i64,
) -> AppResult<Vec<MatrixEvent>> {
    let events = sqlx::query_as::<_, MatrixEvent>(order.sql())
        .bind(room_id)
        .bind(from.key)
        .bind(from.stream)
        .bind(limit)
        .fetch_all(executor)
        .await?;
    Ok(events)
}

/// Whether an event of `room_id` stamped at or after `ts` has a prev event this server lacks.
///
/// Such an event sits next to a gap in the history: events that belong
/// before it may be missing. A prev held only as an outlier is lacking too.
/// Outliers and rejected events do not count as events next to a gap.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn has_gap_from<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    ts: i64,
) -> AppResult<bool> {
    let found = sqlx::query_scalar::<_, bool>(GAP_FROM_SQL)
        .bind(room_id)
        .bind(ts)
        .fetch_one(executor)
        .await?;
    Ok(found)
}

/// The version string of each of `room_ids` that is stored, by room ID.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn room_versions<'e, E: PgExecutor<'e>>(
    executor: E,
    room_ids: &[String],
) -> AppResult<HashMap<String, String>> {
    let rows = sqlx::query_as::<_, (String, String)>(ROOM_VERSIONS_SQL)
        .bind(room_ids)
        .fetch_all(executor)
        .await?;
    Ok(rows.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use super::*;
    use crate::models::matrix_event::{self, NewMatrixEvent};

    /// The room the tests read.
    const ROOM: &str = "!timeline:example.test";

    /// The position before every event.
    const FIRST: Position = Position { key: 0, stream: 0 };

    /// The position after every event.
    const LAST: Position = Position {
        key: i64::MAX,
        stream: i64::MAX,
    };

    /// One event to store.
    #[derive(Clone, Copy, Debug)]
    struct Row<'a> {
        /// The event ID.
        id: &'a str,
        /// The room.
        room: &'a str,
        /// The topological ordering.
        topological: i64,
        /// The `origin_server_ts`.
        ts: i64,
        /// Whether the event is an outlier.
        outlier: bool,
        /// Whether the event is soft-failed.
        soft_failed: bool,
        /// Why the event was rejected, if it was.
        rejected: Option<&'a str>,
    }

    impl<'a> Row<'a> {
        /// An accepted event of [`ROOM`].
        const fn new(id: &'a str, topological: i64, ts: i64) -> Self {
            Self {
                id,
                room: ROOM,
                topological,
                ts,
                outlier: false,
                soft_failed: false,
                rejected: None,
            }
        }
    }

    /// Stores `row`, in order, and returns its row.
    async fn put(pool: &PgPool, row: Row<'_>) -> MatrixEvent {
        let pdu = json!({"type": "m.room.message", "content": {}});
        let new = NewMatrixEvent {
            event_id: row.id,
            room_id: row.room,
            kind: "m.room.message",
            state_key: None,
            sender: "@alice:example.test",
            origin_server_ts: row.ts,
            depth: row.topological,
            topological_ordering: row.topological,
            json: &pdu,
            outlier: row.outlier,
            rejected_reason: row.rejected,
            soft_failed: row.soft_failed,
            prev_events: &[],
            auth_events: &[],
        };
        let mut conn = pool.acquire().await.expect("a connection");
        matrix_event::insert(&mut conn, &new)
            .await
            .expect("the event inserts")
            .expect("the event is new")
    }

    /// The IDs of `events`.
    fn names(events: &[MatrixEvent]) -> Vec<&str> {
        events.iter().map(|event| event.event_id.as_str()).collect()
    }

    #[tokio::test]
    async fn topological_pages_run_both_ways_and_break_ties_by_stream() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let first = put(db.pool(), Row::new("$a", 1, 10)).await;
        let second = put(db.pool(), Row::new("$b", 2, 20)).await;
        let third = put(db.pool(), Row::new("$c", 2, 30)).await;
        let fourth = put(db.pool(), Row::new("$d", 3, 40)).await;
        let from = |event: &MatrixEvent| Order::TopologicalAfter.position_of(event);

        let after_all = page(db.pool(), ROOM, Order::TopologicalAfter, FIRST, 10).await;
        let before_all = page(db.pool(), ROOM, Order::TopologicalBefore, LAST, 10).await;
        let after_b = page(db.pool(), ROOM, Order::TopologicalAfter, from(&second), 10).await;
        let before_c = page(db.pool(), ROOM, Order::TopologicalBefore, from(&third), 10).await;

        assert_eq!(
            names(&after_all.expect("reads")),
            ["$a", "$b", "$c", "$d"],
            "oldest first"
        );
        assert_eq!(
            names(&before_all.expect("reads")),
            ["$d", "$c", "$b", "$a"],
            "newest first"
        );
        assert_eq!(
            names(&after_b.expect("reads")),
            ["$c", "$d"],
            "strictly after"
        );
        assert_eq!(
            names(&before_c.expect("reads")),
            ["$b", "$a"],
            "strictly before"
        );
        assert_eq!(first.topological_ordering, 1, "the stored ordering");
        assert!(
            fourth.stream_ordering > third.stream_ordering,
            "persist order"
        );
    }

    #[tokio::test]
    async fn a_page_holds_at_most_the_limit() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        for (index, id) in ["$a", "$b", "$c"].into_iter().enumerate() {
            let depth = i64::try_from(index).expect("a small index");
            let _row = put(db.pool(), Row::new(id, depth + 1, depth)).await;
        }

        let found = page(db.pool(), ROOM, Order::TopologicalAfter, FIRST, 2)
            .await
            .expect("reads");

        assert_eq!(names(&found), ["$a", "$b"], "the nearest two");
    }

    #[tokio::test]
    async fn timestamp_pages_follow_the_timestamp_not_the_depth() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let _x = put(db.pool(), Row::new("$x", 1, 300)).await;
        let _y = put(db.pool(), Row::new("$y", 2, 100)).await;
        let _z = put(db.pool(), Row::new("$z", 3, 200)).await;

        let forward = page(db.pool(), ROOM, Order::TimestampAfter, FIRST, 10).await;
        let backward = page(db.pool(), ROOM, Order::TimestampBefore, LAST, 10).await;

        assert_eq!(
            names(&forward.expect("reads")),
            ["$y", "$z", "$x"],
            "by ts ascending"
        );
        assert_eq!(
            names(&backward.expect("reads")),
            ["$x", "$z", "$y"],
            "by ts descending"
        );
    }

    #[tokio::test]
    async fn events_a_client_may_not_be_shown_are_not_read() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let _ok = put(db.pool(), Row::new("$ok", 1, 10)).await;
        let _outlier = put(
            db.pool(),
            Row {
                outlier: true,
                ..Row::new("$outlier", 2, 20)
            },
        )
        .await;
        let _rejected = put(
            db.pool(),
            Row {
                rejected: Some("auth"),
                ..Row::new("$rejected", 3, 30)
            },
        )
        .await;
        let _soft = put(
            db.pool(),
            Row {
                soft_failed: true,
                ..Row::new("$soft", 4, 40)
            },
        )
        .await;
        let _elsewhere = put(
            db.pool(),
            Row {
                room: "!elsewhere:example.test",
                ..Row::new("$elsewhere", 5, 50)
            },
        )
        .await;

        let by_depth = page(db.pool(), ROOM, Order::TopologicalAfter, FIRST, 10).await;
        let by_ts = page(db.pool(), ROOM, Order::TimestampBefore, LAST, 10).await;

        assert_eq!(
            names(&by_depth.expect("reads")),
            ["$ok"],
            "only the accepted event"
        );
        assert_eq!(names(&by_ts.expect("reads")), ["$ok"], "in both orders");
    }

    /// Stores `$id` stamped `ts`, naming `prevs` as its prev events.
    async fn put_after(pool: &PgPool, id: &str, ts: i64, prevs: &[String]) {
        let pdu = json!({"type": "m.room.message", "content": {}});
        let new = NewMatrixEvent {
            event_id: id,
            room_id: ROOM,
            kind: "m.room.message",
            state_key: None,
            sender: "@alice:example.test",
            origin_server_ts: ts,
            depth: ts,
            topological_ordering: ts,
            json: &pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: prevs,
            auth_events: &[],
        };
        let mut conn = pool.acquire().await.expect("a connection");
        let stored = matrix_event::insert(&mut conn, &new)
            .await
            .expect("the event inserts");
        assert!(stored.is_some(), "{id} is new");
    }

    #[tokio::test]
    async fn a_gap_is_an_event_missing_a_prev_at_or_after_the_timestamp() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        put_after(pool, "$old", 10, &["$lost".to_owned()]).await;
        put_after(pool, "$next", 20, &["$old".to_owned()]).await;

        let from_start = has_gap_from(pool, ROOM, 0).await.expect("reads");
        let at_the_gap = has_gap_from(pool, ROOM, 10).await.expect("reads");
        let past_the_gap = has_gap_from(pool, ROOM, 11).await.expect("reads");
        let other_room = has_gap_from(pool, "!other:example.test", 0)
            .await
            .expect("reads");

        assert!(from_start, "the first event lacks its prev");
        assert!(at_the_gap, "the bound is inclusive");
        assert!(!past_the_gap, "the later event has its prev");
        assert!(!other_room, "another room has no gap");
    }

    #[tokio::test]
    async fn a_prev_that_is_stored_is_no_gap() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        put_after(pool, "$first", 10, &[]).await;
        put_after(pool, "$second", 20, &["$first".to_owned()]).await;

        let gap = has_gap_from(pool, ROOM, 0).await.expect("reads");

        assert!(!gap, "every prev is stored");
    }

    #[tokio::test]
    async fn a_prev_that_is_only_an_outlier_is_a_gap() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        put_after(pool, "$first", 10, &[]).await;
        put_after(pool, "$second", 20, &["$first".to_owned()]).await;
        sqlx::query("UPDATE matrix_events SET outlier = true WHERE event_id = '$first'")
            .execute(pool)
            .await
            .map(drop)
            .expect("the event becomes an outlier");

        let gap = has_gap_from(pool, ROOM, 0).await.expect("reads");

        assert!(gap, "history before the second event is missing");
    }

    #[test]
    fn a_timestamp_start_excludes_events_before_it() {
        let forward = Order::by_timestamp(Direction::Forwards);
        let backward = Order::by_timestamp(Direction::Backwards);

        assert_eq!(
            forward,
            Order::TimestampAfter,
            "forwards reads newer events"
        );
        assert_eq!(
            backward,
            Order::TimestampBefore,
            "backwards reads older events"
        );
        assert_eq!(
            forward.start_at(5),
            Position {
                key: 4,
                stream: i64::MAX
            },
            "just before every event stamped 5"
        );
        assert_eq!(
            backward.start_at(5),
            Position {
                key: 6,
                stream: i64::MIN
            },
            "just after every event stamped 5"
        );
    }

    #[tokio::test]
    async fn room_versions_name_the_rooms_that_are_stored() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        for (room, version) in [("!one:example.test", "10"), ("!two:example.test", "11")] {
            sqlx::query(
                "INSERT INTO matrix_rooms (room_id, room_version, creator) VALUES ($1, $2, $3)",
            )
            .bind(room)
            .bind(version)
            .bind("@alice:example.test")
            .execute(db.pool())
            .await
            .map(drop)
            .expect("the room inserts");
        }
        let wanted = vec![
            "!one:example.test".to_owned(),
            "!two:example.test".to_owned(),
            "!unknown:example.test".to_owned(),
        ];

        let versions = room_versions(db.pool(), &wanted).await.expect("reads");

        assert_eq!(versions.len(), 2, "the unknown room is absent");
        assert_eq!(
            versions.get("!one:example.test").map(String::as_str),
            Some("10"),
            "room one"
        );
        assert_eq!(
            versions.get("!two:example.test").map(String::as_str),
            Some("11"),
            "room two"
        );
    }
}
