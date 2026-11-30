//! Event relations: the `matrix_event_relations` table.
//!
//! An event relates to a parent through `content["m.relates_to"]`. The persist
//! pipeline records each such link with [`insert`]; [`children`] lists the
//! events that relate to a parent, directly or, with a depth above 1,
//! through other related events. Shape follows Synapse's `event_relations`
//! table and `get_related_events_for_event`.
//!
//! The parent need not be stored: a relation to an event this server has not
//! seen yet is kept, and found once the parent arrives.

use sqlx::{PgConnection, PgExecutor};

use super::matrix_event::{Direction, MatrixEvent, TimelinePosition};
use crate::error::AppResult;

/// [`insert`]: one relation; a repeated child is left as it is.
const INSERT_SQL: &str = "INSERT INTO matrix_event_relations
       (event_id, relates_to_id, rel_type, aggregation_key, room_id)
     VALUES ($1, $2, $3, $4, $5)
ON CONFLICT (event_id) DO NOTHING";

/// [`get`]: the relation of one child event.
const GET_SQL: &str = "SELECT event_id, relates_to_id, rel_type, aggregation_key, room_id
     FROM matrix_event_relations
    WHERE event_id = $1";

/// [`children`]: the events related to `$1` in room `$2`, up to depth `$3`.
///
/// `$4` and `$5` (NULL for any) filter by relation type and event type;
/// `$6` false leaves out `m.replace` relations. `$7` is 1 going forwards and
/// -1 going backwards: multiplying both ordering columns by it turns every
/// comparison into "further along in the direction of the walk". `$8`/`$9`
/// and `$10`/`$11` (NULL for none) are the exclusive start and end of the
/// walk, `$12` the page size. Outliers, rejected and soft-failed events are
/// never returned.
const CHILDREN_SQL: &str = "WITH RECURSIVE related (event_id, rel_type, depth) AS (
    SELECT event_id, rel_type, 1
      FROM matrix_event_relations
     WHERE relates_to_id = $1 AND room_id = $2
    UNION ALL
    SELECT child.event_id, child.rel_type, parent.depth + 1
      FROM related parent
      JOIN matrix_event_relations child
        ON child.relates_to_id = parent.event_id AND child.room_id = $2
     WHERE parent.depth < $3
)
SELECT e.* FROM matrix_events e
 WHERE e.event_id IN (
           SELECT event_id FROM related
            WHERE ($4::text IS NULL OR rel_type = $4)
              AND ($6::boolean OR rel_type <> 'm.replace'))
   AND e.event_id <> $1
   AND NOT e.outlier AND e.rejected_reason IS NULL AND NOT e.soft_failed
   AND ($5::text IS NULL OR e.\"type\" = $5)
   AND ($8::bigint IS NULL
        OR (e.topological_ordering * $7, e.stream_ordering * $7)
           > ($8::bigint * $7, $9::bigint * $7))
   AND ($10::bigint IS NULL
        OR (e.topological_ordering * $7, e.stream_ordering * $7)
           < ($10::bigint * $7, $11::bigint * $7))
 ORDER BY e.topological_ordering * $7, e.stream_ordering * $7
 LIMIT $12";

/// One row of `matrix_event_relations`.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct EventRelation {
    /// The child event, the one carrying `m.relates_to`.
    pub event_id: String,
    /// The parent event the child points at.
    pub relates_to_id: String,
    /// The relation type, such as `m.thread`.
    pub rel_type: String,
    /// The relation's `key`, such as the emoji of a reaction.
    pub aggregation_key: Option<String>,
    /// The room of both events.
    pub room_id: String,
}

/// What [`insert`] stores.
#[derive(Clone, Copy, Debug)]
pub struct NewRelation<'a> {
    /// The child event.
    pub event_id: &'a str,
    /// The parent event.
    pub relates_to_id: &'a str,
    /// The relation type.
    pub rel_type: &'a str,
    /// The relation's `key`, if it has one.
    pub aggregation_key: Option<&'a str>,
    /// The room of the child event.
    pub room_id: &'a str,
}

/// What [`children`] asks for.
#[derive(Clone, Copy, Debug)]
pub struct ChildrenQuery<'a> {
    /// The room both the parent and the children are in.
    pub room_id: &'a str,
    /// The parent event.
    pub parent_id: &'a str,
    /// Only children related by this type; `None` for any.
    pub rel_type: Option<&'a str>,
    /// Only children of this event type; `None` for any.
    pub event_type: Option<&'a str>,
    /// How many relations deep to look: 1 for the direct children only.
    pub max_depth: i32,
    /// Whether `m.replace` relations (edits) are returned.
    pub include_edits: bool,
    /// The order of the walk.
    pub direction: Direction,
    /// Where the walk starts; the event at this point is not returned.
    pub from: Option<TimelinePosition>,
    /// Where the walk stops; the event at this point is not returned.
    pub to: Option<TimelinePosition>,
    /// The most events to return.
    pub limit: i64,
}

/// Records that `new.event_id` relates to `new.relates_to_id`.
///
/// A child that already has a relation keeps it. Returns whether a row was
/// written.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn insert(conn: &mut PgConnection, new: &NewRelation<'_>) -> AppResult<bool> {
    let written = sqlx::query(INSERT_SQL)
        .bind(new.event_id)
        .bind(new.relates_to_id)
        .bind(new.rel_type)
        .bind(new.aggregation_key)
        .bind(new.room_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    Ok(written > 0)
}

/// The relation the child event `event_id` has, if it has one.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E: PgExecutor<'e>>(
    executor: E,
    event_id: &str,
) -> AppResult<Option<EventRelation>> {
    let found = sqlx::query_as::<_, EventRelation>(GET_SQL)
        .bind(event_id)
        .fetch_optional(executor)
        .await?;
    Ok(found)
}

/// One page of the events related to a parent, in the order of the walk.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn children<'e, E: PgExecutor<'e>>(
    executor: E,
    query: &ChildrenQuery<'_>,
) -> AppResult<Vec<MatrixEvent>> {
    let sign: i64 = match query.direction {
        Direction::Forwards => 1,
        Direction::Backwards => -1,
    };
    let rows = sqlx::query_as::<_, MatrixEvent>(CHILDREN_SQL)
        .bind(query.parent_id)
        .bind(query.room_id)
        .bind(query.max_depth)
        .bind(query.rel_type)
        .bind(query.event_type)
        .bind(query.include_edits)
        .bind(sign)
        .bind(query.from.map(|from| from.topological_ordering))
        .bind(query.from.map(|from| from.stream_ordering))
        .bind(query.to.map(|to| to.topological_ordering))
        .bind(query.to.map(|to| to.stream_ordering))
        .bind(query.limit)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// [`thread_roots`]: the roots of the threads of room `$1`, newest reply first.
///
/// The inner query groups the `m.thread` relations by root, with the stream
/// ordering of the newest reply and whether `$2` (NULL for nobody) sent one.
/// `$2` set keeps only threads `$2` started or replied to. `$3`/`$4` (NULL for
/// the first page) are the newest-reply ordering and root ID of the last
/// thread of the previous page; `$5` is the page size. Replies that are
/// outliers, rejected or soft-failed do not count, and neither do roots that
/// are, or that this server does not hold.
const THREAD_ROOTS_SQL: &str = "SELECT root.*, threads.latest
  FROM (
        SELECT r.relates_to_id AS root_id,
               MAX(c.stream_ordering) AS latest,
               bool_or(c.sender = $2) AS replied
          FROM matrix_event_relations r
          JOIN matrix_events c ON c.event_id = r.event_id
         WHERE r.room_id = $1 AND r.rel_type = 'm.thread'
           AND NOT c.outlier AND c.rejected_reason IS NULL AND NOT c.soft_failed
         GROUP BY r.relates_to_id
       ) threads
  JOIN matrix_events root ON root.event_id = threads.root_id
 WHERE root.room_id = $1
   AND NOT root.outlier AND root.rejected_reason IS NULL AND NOT root.soft_failed
   AND ($2::text IS NULL OR threads.replied OR root.sender = $2)
   AND ($3::bigint IS NULL
        OR (threads.latest, threads.root_id) < ($3::bigint, $4::text))
 ORDER BY threads.latest DESC, threads.root_id DESC
 LIMIT $5";

/// A thread root and the stream ordering of its newest reply.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ThreadRoot {
    /// The event the thread hangs off.
    #[sqlx(flatten)]
    pub root: MatrixEvent,
    /// The stream ordering of the thread's newest reply.
    pub latest: i64,
}

/// Where a walk over the threads of a room continues: just after one thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadCursor {
    /// The stream ordering of the newest reply of that thread.
    pub latest: i64,
    /// That thread's root event.
    pub root_id: String,
}

/// What [`thread_roots`] asks for.
#[derive(Clone, Copy, Debug)]
pub struct ThreadsQuery<'a> {
    /// The room whose threads are listed.
    pub room_id: &'a str,
    /// Only threads this user started or replied to; `None` for all of them.
    pub participant: Option<&'a str>,
    /// The thread the walk continues after; `None` starts at the newest.
    pub after: Option<&'a ThreadCursor>,
    /// The most threads to return.
    pub limit: i64,
}

/// One page of the thread roots of a room, ordered by newest reply, newest first.
///
/// Ties on the newest reply cannot happen between threads (a reply has one
/// root); the root ID only keeps the order total.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn thread_roots<'e, E: PgExecutor<'e>>(
    executor: E,
    query: &ThreadsQuery<'_>,
) -> AppResult<Vec<ThreadRoot>> {
    let rows = sqlx::query_as::<_, ThreadRoot>(THREAD_ROOTS_SQL)
        .bind(query.room_id)
        .bind(query.participant)
        .bind(query.after.map(|cursor| cursor.latest))
        .bind(query.after.map(|cursor| cursor.root_id.as_str()))
        .bind(query.limit)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}
