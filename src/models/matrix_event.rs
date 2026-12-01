//! The Matrix event graph: the `matrix_events` table and its edge tables.
//!
//! A room is a DAG of events (PDUs). Each event names its `prev_events` (its
//! graph parents, rows of `matrix_event_edges`) and its `auth_events` (the
//! events that authorise it, rows of `matrix_event_auth`); the graph's current
//! leaves are the room's forward extremities (`matrix_forward_extremities`).
//! Shape and indexes follow Synapse's `events`, `event_edges`, `event_auth` and
//! `event_forward_extremities` tables.
//!
//! [`insert`] writes the event row and both edge sets on the caller's
//! connection, so a persist pipeline stores an event and its links in one
//! transaction. The whole PDU lives in the `json` column as `jsonb`, which
//! keeps values but not key order or whitespace; anything that needs the exact
//! bytes (hashing, signing) must rebuild canonical JSON from the value, which
//! Matrix requires anyway.
//!
//! No foreign keys back the ids: an event may name parents and auth events this
//! server has not stored yet (backfill gaps, outliers), so a missing id is data,
//! not an error.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgExecutor};

use crate::error::AppResult;

/// [`insert`]: the event row.
///
/// `stream_ordering` comes from the live serial, or from the descending
/// backfill sequence when `$13` is true; `redacted_by` and `inserted_at` from
/// their defaults. `ON CONFLICT (event_id) DO NOTHING` makes a repeated
/// insert a no-op that returns no row, so the caller can tell a new event from
/// one already stored.
const INSERT_SQL: &str = "INSERT INTO matrix_events
       (event_id, room_id, \"type\", state_key, sender, origin_server_ts, depth,
        topological_ordering, json, outlier, rejected_reason, soft_failed, stream_ordering)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
             CASE WHEN $13::boolean THEN nextval('matrix_backfill_stream_seq')
                  ELSE nextval(pg_get_serial_sequence('matrix_events', 'stream_ordering'))
             END)
ON CONFLICT (event_id) DO NOTHING
  RETURNING *";

/// [`promote_outlier`]: gives a stored outlier its place in the graph.
const PROMOTE_SQL: &str = "UPDATE matrix_events
       SET outlier = false, rejected_reason = $2, soft_failed = $3, topological_ordering = $4
     WHERE event_id = $1 AND outlier
 RETURNING *";

/// [`insert`]: one edge row per distinct parent in `$2`.
const INSERT_EDGES_SQL: &str = "INSERT INTO matrix_event_edges (event_id, prev_event_id)
     SELECT $1::text, prev_event_id FROM unnest($2::text[]) AS prev_event_id
ON CONFLICT DO NOTHING";

/// [`insert`]: one auth row per distinct auth event in `$2`.
const INSERT_AUTH_SQL: &str = "INSERT INTO matrix_event_auth (event_id, auth_id)
     SELECT $1::text, auth_id FROM unnest($2::text[]) AS auth_id
ON CONFLICT DO NOTHING";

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

/// [`get`]: one event by id.
const GET_SQL: &str = "SELECT * FROM matrix_events WHERE event_id = $1";

/// [`get_many`]: the stored events among the ids in `$1`, in persist order.
const GET_MANY_SQL: &str = "SELECT * FROM matrix_events
     WHERE event_id = ANY($1::text[])
  ORDER BY stream_ordering";

/// [`prev_ids`]: an event's graph parents.
const PREV_IDS_SQL: &str = "SELECT prev_event_id FROM matrix_event_edges
     WHERE event_id = $1
  ORDER BY prev_event_id";

/// [`auth_ids`]: an event's authorising events.
const AUTH_IDS_SQL: &str = "SELECT auth_id FROM matrix_event_auth
     WHERE event_id = $1
  ORDER BY auth_id";

/// [`forward_extremities`]: a room's current leaves.
const FORWARD_EXTREMITIES_SQL: &str = "SELECT event_id FROM matrix_forward_extremities
     WHERE room_id = $1
  ORDER BY event_id";

/// [`set_forward_extremities`]: replaces a room's leaves in one statement.
///
/// The delete removes only the rows not in the new set and the insert skips the
/// ones already there, so the two sub-statements never touch the same row and
/// the primary key cannot clash between them.
const SET_FORWARD_EXTREMITIES_SQL: &str = "WITH removed AS (
    DELETE FROM matrix_forward_extremities
     WHERE room_id = $1 AND event_id <> ALL($2::text[])
)
INSERT INTO matrix_forward_extremities (room_id, event_id)
     SELECT $1::text, event_id FROM unnest($2::text[]) AS event_id
ON CONFLICT DO NOTHING";

/// [`max_stream_ordering`]: the newest persisted event of a room.
const MAX_STREAM_ORDERING_SQL: &str =
    "SELECT max(stream_ordering) FROM matrix_events WHERE room_id = $1";

/// [`last_at_or_before`]: the room's newest non-outlier event at or before a position.
const LAST_AT_OR_BEFORE_SQL: &str = "SELECT * FROM matrix_events
     WHERE room_id = $1 AND stream_ordering <= $2 AND NOT outlier
  ORDER BY stream_ordering DESC
     LIMIT 1";

/// [`first_of_kind`]: the room's earliest event of one type, in timeline order.
const FIRST_OF_KIND_SQL: &str = "SELECT * FROM matrix_events
     WHERE room_id = $1 AND type = $2 AND NOT outlier
       AND rejected_reason IS NULL AND NOT soft_failed
  ORDER BY topological_ordering, stream_ordering
     LIMIT 1";

/// [`timeline_page`]: events before `($2, $3)`, newest first.
///
/// An event is before the position when it sorts before it by `(topological,
/// stream)`, or when it was persisted before it (a lower stream ordering) at a
/// greater depth: a fork whose branches were persisted in another order than
/// their depths put them in. A token made at the first event of a `/sync`
/// timeline then still reaches the older events of a branch that is deeper.
///
/// `$4`/`$5` (both NULL for none) bound the page below, exclusively.
const TIMELINE_BACKWARDS_SQL: &str = "SELECT * FROM matrix_events
     WHERE room_id = $1 AND NOT outlier AND rejected_reason IS NULL AND NOT soft_failed
       AND ((topological_ordering, stream_ordering) < ($2, $3)
            OR (topological_ordering > $2 AND stream_ordering < $3))
       AND ($4::bigint IS NULL OR (topological_ordering, stream_ordering) > ($4, $5))
  ORDER BY topological_ordering DESC, stream_ordering DESC
     LIMIT $6";

/// [`timeline_page`]: events strictly after `($2, $3)`, oldest first.
///
/// `$4`/`$5` (both NULL for none) bound the page above, inclusively.
const TIMELINE_FORWARDS_SQL: &str = "SELECT * FROM matrix_events
     WHERE room_id = $1 AND NOT outlier AND rejected_reason IS NULL AND NOT soft_failed
       AND (topological_ordering, stream_ordering) > ($2, $3)
       AND ($4::bigint IS NULL OR (topological_ordering, stream_ordering) <= ($4, $5))
  ORDER BY topological_ordering, stream_ordering
     LIMIT $6";

/// One row of `matrix_events`: a stored event and its bookkeeping.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct MatrixEvent {
    /// The event ID, the primary key.
    pub event_id: String,
    /// The room the event belongs to.
    pub room_id: String,
    /// The event type, the `type` column.
    #[sqlx(rename = "type")]
    pub kind: String,
    /// The state key; `None` for a non-state event (`Some("")` is a state key).
    pub state_key: Option<String>,
    /// The user ID that sent the event.
    pub sender: String,
    /// The sending server's timestamp, in milliseconds since the epoch.
    pub origin_server_ts: i64,
    /// The event's depth in the graph.
    pub depth: i64,
    /// This server's persist order; strictly increasing across inserts.
    pub stream_ordering: i64,
    /// The ordering `/messages` paginates by within the room.
    pub topological_ordering: i64,
    /// The whole PDU, as received or built.
    pub json: Value,
    /// Whether the event is held without its place in the graph known.
    pub outlier: bool,
    /// Why the event failed the auth rules; `None` when it did not.
    pub rejected_reason: Option<String>,
    /// Whether the event passed auth against its own prev state only.
    pub soft_failed: bool,
    /// The ID of the redaction applied to the event, if any.
    pub redacted_by: Option<String>,
    /// When this server stored the event.
    pub inserted_at: DateTime<Utc>,
}

/// What [`insert`] stores: an event, its flags and its graph links.
#[derive(Clone, Copy, Debug)]
pub struct NewMatrixEvent<'a> {
    /// The event ID.
    pub event_id: &'a str,
    /// The room the event belongs to.
    pub room_id: &'a str,
    /// The event type.
    pub kind: &'a str,
    /// The state key; `None` for a non-state event.
    pub state_key: Option<&'a str>,
    /// The user ID that sent the event.
    pub sender: &'a str,
    /// The sending server's timestamp, in milliseconds since the epoch.
    pub origin_server_ts: i64,
    /// The event's depth in the graph.
    pub depth: i64,
    /// The ordering `/messages` paginates by within the room.
    pub topological_ordering: i64,
    /// The whole PDU.
    pub json: &'a Value,
    /// Whether the event is held without its place in the graph known.
    pub outlier: bool,
    /// Why the event failed the auth rules; `None` when it did not.
    pub rejected_reason: Option<&'a str>,
    /// Whether the event passed auth against its own prev state only.
    pub soft_failed: bool,
    /// The event's `prev_events`: its graph parents.
    pub prev_events: &'a [String],
    /// The event's `auth_events`: the events that authorise it.
    pub auth_events: &'a [String],
}

/// Stores an event with its edge and auth rows, returning the stored row.
///
/// Runs on the caller's connection so the three writes commit or roll back
/// together. An event whose ID is already stored is left as it is, along with
/// its links, and the answer is `None`. Duplicate ids within `prev_events` or
/// `auth_events` collapse to one row each.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn insert(
    conn: &mut PgConnection,
    new: &NewMatrixEvent<'_>,
) -> AppResult<Option<MatrixEvent>> {
    insert_at(conn, new, false).await
}

/// Stores a backfilled event, as [`insert`] does, at a negative `stream_ordering`.
///
/// The position comes from a separate descending sequence, so a backfilled
/// event sorts before every live one and before the backfilled events stored
/// earlier.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn insert_backfilled(
    conn: &mut PgConnection,
    new: &NewMatrixEvent<'_>,
) -> AppResult<Option<MatrixEvent>> {
    insert_at(conn, new, true).await
}

/// The body of [`insert`] and [`insert_backfilled`].
async fn insert_at(
    conn: &mut PgConnection,
    new: &NewMatrixEvent<'_>,
    backfilled: bool,
) -> AppResult<Option<MatrixEvent>> {
    let stored = sqlx::query_as::<_, MatrixEvent>(INSERT_SQL)
        .bind(new.event_id)
        .bind(new.room_id)
        .bind(new.kind)
        .bind(new.state_key)
        .bind(new.sender)
        .bind(new.origin_server_ts)
        .bind(new.depth)
        .bind(new.topological_ordering)
        .bind(new.json)
        .bind(new.outlier)
        .bind(new.rejected_reason)
        .bind(new.soft_failed)
        .bind(backfilled)
        .fetch_optional(&mut *conn)
        .await?;
    if stored.is_some() {
        insert_links(&mut *conn, INSERT_EDGES_SQL, new.event_id, new.prev_events).await?;
        insert_links(&mut *conn, INSERT_AUTH_SQL, new.event_id, new.auth_events).await?;
    }
    Ok(stored)
}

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
}

/// Turns the stored outlier `promotion.event_id` into an event with a place in the graph.
///
/// Only the flags, the rejection and the topological ordering change; the
/// event keeps its position, its PDU and its links. The answer is the updated
/// row, or `None` when no event with that ID is stored or it is not an outlier.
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

/// Runs one of the link-insert statements for `event_id` and `ids`.
async fn insert_links(
    conn: &mut PgConnection,
    sql: &'static str,
    event_id: &str,
    ids: &[String],
) -> AppResult<()> {
    sqlx::query(sql)
        .bind(event_id)
        .bind(ids)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    Ok(())
}

/// The stored event with this ID, or `None`.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E: PgExecutor<'e>>(
    executor: E,
    event_id: &str,
) -> AppResult<Option<MatrixEvent>> {
    let found = sqlx::query_as::<_, MatrixEvent>(GET_SQL)
        .bind(event_id)
        .fetch_optional(executor)
        .await?;
    Ok(found)
}

/// The stored events among `event_ids`, oldest persisted first.
///
/// An id that is not stored is skipped, so the answer may be shorter than the
/// request.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn get_many<'e, E: PgExecutor<'e>>(
    executor: E,
    event_ids: &[String],
) -> AppResult<Vec<MatrixEvent>> {
    let found = sqlx::query_as::<_, MatrixEvent>(GET_MANY_SQL)
        .bind(event_ids)
        .fetch_all(executor)
        .await?;
    Ok(found)
}

/// The IDs of the events `event_id` names as its `prev_events`, sorted.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn prev_ids<'e, E: PgExecutor<'e>>(
    executor: E,
    event_id: &str,
) -> AppResult<Vec<String>> {
    let ids = sqlx::query_scalar::<_, String>(PREV_IDS_SQL)
        .bind(event_id)
        .fetch_all(executor)
        .await?;
    Ok(ids)
}

/// The IDs of the events `event_id` names as its `auth_events`, sorted.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn auth_ids<'e, E: PgExecutor<'e>>(
    executor: E,
    event_id: &str,
) -> AppResult<Vec<String>> {
    let ids = sqlx::query_scalar::<_, String>(AUTH_IDS_SQL)
        .bind(event_id)
        .fetch_all(executor)
        .await?;
    Ok(ids)
}

/// The IDs of the room's forward extremities (the graph's leaves), sorted.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn forward_extremities<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
) -> AppResult<Vec<String>> {
    let ids = sqlx::query_scalar::<_, String>(FORWARD_EXTREMITIES_SQL)
        .bind(room_id)
        .fetch_all(executor)
        .await?;
    Ok(ids)
}

/// Replaces the room's forward extremities with `event_ids`, in one statement.
///
/// Rows of other rooms are never touched; an empty set clears the room's.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn set_forward_extremities<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    event_ids: &[String],
) -> AppResult<()> {
    sqlx::query(SET_FORWARD_EXTREMITIES_SQL)
        .bind(room_id)
        .bind(event_ids)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// The highest `stream_ordering` among the room's events, or `None` for a room
/// with none.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn max_stream_ordering<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
) -> AppResult<Option<i64>> {
    let max = sqlx::query_scalar::<_, Option<i64>>(MAX_STREAM_ORDERING_SQL)
        .bind(room_id)
        .fetch_one(executor)
        .await?;
    Ok(max)
}

/// The room's newest non-outlier event with `stream_ordering <= position`, or `None`.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn last_at_or_before<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    position: i64,
) -> AppResult<Option<MatrixEvent>> {
    let found = sqlx::query_as::<_, MatrixEvent>(LAST_AT_OR_BEFORE_SQL)
        .bind(room_id)
        .bind(position)
        .fetch_optional(executor)
        .await?;
    Ok(found)
}

/// The room's first event of type `kind` in timeline order, or `None`.
///
/// Outliers, rejected events and soft-failed events are skipped.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn first_of_kind<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    kind: &str,
) -> AppResult<Option<MatrixEvent>> {
    let found = sqlx::query_as::<_, MatrixEvent>(FIRST_OF_KIND_SQL)
        .bind(room_id)
        .bind(kind)
        .fetch_optional(executor)
        .await?;
    Ok(found)
}

/// A point in a room's timeline: the pair `/messages` orders events by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimelinePosition {
    /// The event's `topological_ordering`.
    pub topological_ordering: i64,
    /// The event's `stream_ordering`, which breaks ties.
    pub stream_ordering: i64,
}

/// Which way [`timeline_page`] walks the timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// From newer events to older ones.
    Backwards,
    /// From older events to newer ones.
    Forwards,
}

/// What [`timeline_page`] asks for.
#[derive(Clone, Copy, Debug)]
pub struct TimelineQuery<'a> {
    /// The room.
    pub room_id: &'a str,
    /// The way to walk.
    pub direction: Direction,
    /// Where to start; the event at this point is not returned.
    pub from: TimelinePosition,
    /// Where to stop: excluded going backwards, included going forwards.
    pub to: Option<TimelinePosition>,
    /// The most events to return.
    pub limit: i64,
}

/// One page of a room's timeline for `/messages`, in the order of `query.direction`.
///
/// Outliers, rejected events and soft-failed events are never returned.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn timeline_page<'e, E: PgExecutor<'e>>(
    executor: E,
    query: &TimelineQuery<'_>,
) -> AppResult<Vec<MatrixEvent>> {
    let sql = match query.direction {
        Direction::Backwards => TIMELINE_BACKWARDS_SQL,
        Direction::Forwards => TIMELINE_FORWARDS_SQL,
    };
    let rows = sqlx::query_as::<_, MatrixEvent>(sql)
        .bind(query.room_id)
        .bind(query.from.topological_ordering)
        .bind(query.from.stream_ordering)
        .bind(query.to.map(|to| to.topological_ordering))
        .bind(query.to.map(|to| to.stream_ordering))
        .bind(query.limit)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use super::*;

    /// A room ID the tests share.
    const ROOM: &str = "!room:example.test";

    /// Owned ids from literals.
    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// A plain message event with no links, for tests to adjust.
    const fn message<'a>(event_id: &'a str, body: &'a Value) -> NewMatrixEvent<'a> {
        NewMatrixEvent {
            event_id,
            room_id: ROOM,
            kind: "m.room.message",
            state_key: None,
            sender: "@alice:example.test",
            origin_server_ts: 1_700_000_000_000,
            depth: 3,
            topological_ordering: 3,
            json: body,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        }
    }

    /// Stores `new` in its own transaction and returns the stored row.
    async fn store(pool: &PgPool, new: &NewMatrixEvent<'_>) -> MatrixEvent {
        let mut tx = pool.begin().await.expect("a transaction begins");
        let stored = insert(&mut tx, new).await.expect("the event inserts");
        tx.commit().await.expect("the transaction commits");
        stored.expect("the event was new")
    }

    #[tokio::test]
    async fn an_event_round_trips_with_its_json_exact() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let pdu = json!({
            "type": "m.room.member",
            "state_key": "@bob:example.test",
            "content": {"membership": "join", "nested": {"list": [1, 2.5, null, "x"]}},
            "unsigned": {},
            "depth": 3,
        });
        let new = NewMatrixEvent {
            kind: "m.room.member",
            state_key: Some("@bob:example.test"),
            ..message("$one", &pdu)
        };
        let stored = store(&pool, &new).await;
        let fetched = get(&pool, "$one")
            .await
            .expect("the event reads")
            .expect("the event is stored");

        assert_eq!(fetched, stored, "get returns what insert returned");
        assert_eq!(fetched.json, pdu, "the PDU is stored exactly");
        assert_eq!(fetched.event_id, "$one", "the event id is the argument");
        assert_eq!(fetched.room_id, ROOM, "the room is the argument");
        assert_eq!(fetched.kind, "m.room.member", "the type is the argument");
        assert_eq!(
            fetched.state_key.as_deref(),
            Some("@bob:example.test"),
            "the state key"
        );
        assert_eq!(fetched.sender, "@alice:example.test", "the sender");
        assert_eq!(fetched.origin_server_ts, 1_700_000_000_000, "the timestamp");
        assert_eq!(fetched.depth, 3, "the depth");
        assert_eq!(fetched.topological_ordering, 3, "the topological ordering");
        assert_eq!(fetched.redacted_by, None, "nothing redacts a new event");
        assert!(fetched.inserted_at <= Utc::now(), "stamped by the insert");
    }

    #[tokio::test]
    async fn a_missing_event_is_none_and_a_non_state_event_has_no_state_key() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let pdu = json!({"content": {"body": "hi"}});
        let stored = store(&pool, &message("$msg", &pdu)).await;
        let empty_key_pdu = json!({});
        let empty_key = NewMatrixEvent {
            kind: "m.room.name",
            state_key: Some(""),
            ..message("$name", &empty_key_pdu)
        };
        let named = store(&pool, &empty_key).await;

        assert_eq!(stored.state_key, None, "a message has no state key");
        assert_eq!(named.state_key.as_deref(), Some(""), "empty is a state key");
        assert_eq!(
            get(&pool, "$absent").await.expect("the lookup runs"),
            None,
            "an unknown id is None"
        );
    }

    #[tokio::test]
    async fn insert_writes_the_edge_and_auth_rows() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let pdu = json!({"content": {}});
        let prev = ids(&["$p2", "$p1", "$p2"]);
        let auth = ids(&["$a1"]);
        let linked = NewMatrixEvent {
            prev_events: &prev,
            auth_events: &auth,
            ..message("$child", &pdu)
        };
        let _stored = store(&pool, &linked).await;
        let _other = store(&pool, &message("$loner", &pdu)).await;

        assert_eq!(
            prev_ids(&pool, "$child").await.expect("prev ids read"),
            ids(&["$p1", "$p2"]),
            "one sorted row per distinct parent"
        );
        assert_eq!(
            auth_ids(&pool, "$child").await.expect("auth ids read"),
            ids(&["$a1"]),
            "the auth events"
        );
        assert!(
            prev_ids(&pool, "$loner")
                .await
                .expect("prev ids read")
                .is_empty(),
            "an event without parents has no edges"
        );
        assert!(
            auth_ids(&pool, "$loner")
                .await
                .expect("auth ids read")
                .is_empty(),
            "an event without auth events has no auth rows"
        );
    }

    #[tokio::test]
    async fn inserting_a_stored_event_again_changes_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let first_pdu = json!({"content": {"body": "first"}});
        let second_pdu = json!({"content": {"body": "second"}});
        let prev = ids(&["$p1"]);
        let first = NewMatrixEvent {
            prev_events: &prev,
            ..message("$dup", &first_pdu)
        };
        let stored = store(&pool, &first).await;

        let other_prev = ids(&["$p9"]);
        let again = NewMatrixEvent {
            prev_events: &other_prev,
            ..message("$dup", &second_pdu)
        };
        let mut tx = pool.begin().await.expect("a transaction begins");
        let second = insert(&mut tx, &again).await.expect("the insert runs");
        tx.commit().await.expect("the transaction commits");

        assert_eq!(second, None, "a stored event is not inserted again");
        assert_eq!(
            get(&pool, "$dup").await.expect("the event reads"),
            Some(stored),
            "the first row stays"
        );
        assert_eq!(
            prev_ids(&pool, "$dup").await.expect("prev ids read"),
            prev,
            "and so do its edges"
        );
    }

    #[tokio::test]
    async fn a_rolled_back_insert_leaves_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let pdu = json!({});
        let prev = ids(&["$p1"]);
        let new = NewMatrixEvent {
            prev_events: &prev,
            ..message("$gone", &pdu)
        };
        let mut tx = pool.begin().await.expect("a transaction begins");
        let stored = insert(&mut tx, &new).await.expect("the insert runs");
        tx.rollback().await.expect("the transaction rolls back");

        assert!(stored.is_some(), "the insert itself succeeded");
        assert_eq!(get(&pool, "$gone").await.expect("reads"), None, "no event");
        assert!(
            prev_ids(&pool, "$gone").await.expect("reads").is_empty(),
            "and no edges"
        );
    }

    #[tokio::test]
    async fn outlier_rejected_and_soft_failed_flags_are_stored() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let pdu = json!({});
        let plain = store(&pool, &message("$plain", &pdu)).await;
        let flagged_new = NewMatrixEvent {
            outlier: true,
            rejected_reason: Some("auth_error"),
            soft_failed: true,
            ..message("$flagged", &pdu)
        };
        let flagged = store(&pool, &flagged_new).await;

        assert!(!plain.outlier, "events are not outliers by default");
        assert_eq!(plain.rejected_reason, None, "nor rejected");
        assert!(!plain.soft_failed, "nor soft-failed");
        assert!(flagged.outlier, "the outlier flag is stored");
        assert_eq!(
            flagged.rejected_reason.as_deref(),
            Some("auth_error"),
            "the rejection reason is stored"
        );
        assert!(flagged.soft_failed, "the soft-failed flag is stored");

        let reread = get(&pool, "$flagged")
            .await
            .expect("the event reads")
            .expect("the event is stored");
        assert_eq!(reread, flagged, "and they survive a read");
    }

    #[tokio::test]
    async fn forgetting_rejected_outliers_leaves_everything_else() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let pdu = json!({});
        let prev = ids(&["$p1"]);
        let auth = ids(&["$a1"]);
        let linked = NewMatrixEvent {
            outlier: true,
            rejected_reason: Some("missing auth event $a1"),
            prev_events: &prev,
            auth_events: &auth,
            ..message("$bad", &pdu)
        };
        drop(store(&pool, &linked).await);
        let good_outlier = NewMatrixEvent {
            outlier: true,
            ..message("$good", &pdu)
        };
        drop(store(&pool, &good_outlier).await);
        let rejected_live = NewMatrixEvent {
            rejected_reason: Some("auth_error"),
            ..message("$live", &pdu)
        };
        drop(store(&pool, &rejected_live).await);
        let wanted = ids(&["$bad", "$good", "$live"]);

        let elsewhere = forget_rejected_outliers(&pool, "!other:example.test", &wanted)
            .await
            .expect("deletes");
        let deleted = forget_rejected_outliers(&pool, ROOM, &wanted)
            .await
            .expect("deletes");

        assert_eq!(elsewhere, 0, "another room's events are not touched");
        assert_eq!(deleted, 1, "only the rejected outlier goes");
        assert_eq!(get(&pool, "$bad").await.expect("reads"), None, "gone");
        assert!(get(&pool, "$good").await.expect("reads").is_some(), "kept");
        assert!(get(&pool, "$live").await.expect("reads").is_some(), "kept");
        assert!(
            prev_ids(&pool, "$bad").await.expect("reads").is_empty(),
            "its edges go"
        );
        assert!(
            auth_ids(&pool, "$bad").await.expect("reads").is_empty(),
            "and its auth links"
        );
        let again = store(&pool, &linked).await;
        assert_eq!(again.event_id, "$bad", "it can be stored afresh");
    }

    #[tokio::test]
    async fn get_many_returns_the_stored_events_in_persist_order() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let pdu = json!({});
        let _a = store(&pool, &message("$a", &pdu)).await;
        let _b = store(&pool, &message("$b", &pdu)).await;
        let _c = store(&pool, &message("$c", &pdu)).await;

        let found = get_many(&pool, &ids(&["$c", "$missing", "$a"]))
            .await
            .expect("the events read");
        let found_ids: Vec<&str> = found.iter().map(|event| event.event_id.as_str()).collect();
        assert_eq!(found_ids, ["$a", "$c"], "stored ones only, oldest first");

        let none = get_many(&pool, &[]).await.expect("an empty request reads");
        assert!(none.is_empty(), "no ids, no events");
    }

    #[tokio::test]
    async fn stream_ordering_increases_per_insert() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let pdu = json!({});
        assert_eq!(
            max_stream_ordering(&pool, ROOM).await.expect("max reads"),
            None,
            "a room without events has no maximum"
        );

        let first = store(&pool, &message("$s1", &pdu)).await;
        let second = store(&pool, &message("$s2", &pdu)).await;
        let third = store(&pool, &message("$s3", &pdu)).await;
        assert!(first.stream_ordering < second.stream_ordering, "1 < 2");
        assert!(second.stream_ordering < third.stream_ordering, "2 < 3");

        let elsewhere_new = NewMatrixEvent {
            room_id: "!other:example.test",
            ..message("$s4", &pdu)
        };
        let elsewhere = store(&pool, &elsewhere_new).await;
        assert_eq!(
            max_stream_ordering(&pool, ROOM).await.expect("max reads"),
            Some(third.stream_ordering),
            "the maximum is the room's own newest event"
        );
        assert_eq!(
            max_stream_ordering(&pool, "!other:example.test")
                .await
                .expect("max reads"),
            Some(elsewhere.stream_ordering),
            "another room has its own"
        );
    }

    #[tokio::test]
    async fn setting_forward_extremities_replaces_the_set() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let other = "!other:example.test";
        assert!(
            forward_extremities(&pool, ROOM)
                .await
                .expect("reads")
                .is_empty(),
            "a new room has no extremities"
        );

        set_forward_extremities(&pool, ROOM, &ids(&["$a", "$b"]))
            .await
            .expect("the set is written");
        set_forward_extremities(&pool, other, &ids(&["$z"]))
            .await
            .expect("the other room's set is written");
        assert_eq!(
            forward_extremities(&pool, ROOM).await.expect("reads"),
            ids(&["$a", "$b"]),
            "the first set"
        );

        set_forward_extremities(&pool, ROOM, &ids(&["$b", "$c", "$c"]))
            .await
            .expect("the set is replaced");
        assert_eq!(
            forward_extremities(&pool, ROOM).await.expect("reads"),
            ids(&["$b", "$c"]),
            "the old leaf is gone, the kept one stays, the new one is added"
        );
        assert_eq!(
            forward_extremities(&pool, other).await.expect("reads"),
            ids(&["$z"]),
            "another room's set is untouched"
        );

        set_forward_extremities(&pool, ROOM, &[])
            .await
            .expect("the set is cleared");
        assert!(
            forward_extremities(&pool, ROOM)
                .await
                .expect("reads")
                .is_empty(),
            "an empty set clears the room"
        );
        assert_eq!(
            forward_extremities(&pool, other).await.expect("reads"),
            ids(&["$z"]),
            "still without touching the other room"
        );
    }
}
