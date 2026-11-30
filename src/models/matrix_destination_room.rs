//! What each destination has received of each room, for catching it up.
//!
//! `matrix_destination_rooms` holds, per destination and room, the stream
//! ordering of the last event the destination accepted. [`record_sent`] moves
//! it forward after every successful transaction, [`track_event_room`] makes
//! sure a room is listed (at 0) when an event for it was not queued, and
//! [`catch_up_events`] finds the local forward extremities a destination that
//! was down must be sent.

use sqlx::PgPool;

use crate::error::AppResult;

/// [`record_sent`]: the newest event of each room among the sent ones.
const RECORD_SENT_SQL: &str = "INSERT INTO matrix_destination_rooms
     (destination, room_id, last_successful_stream_ordering)
 SELECT $1::text, room_id, max(stream_ordering) FROM matrix_events
  WHERE event_id = ANY($2::text[]) GROUP BY room_id
 ON CONFLICT (destination, room_id) DO UPDATE SET
     last_successful_stream_ordering = GREATEST(
         matrix_destination_rooms.last_successful_stream_ordering,
         EXCLUDED.last_successful_stream_ordering)";

/// [`track_event_room`]: lists the event's room for each destination, if it is not yet.
const TRACK_SQL: &str = "INSERT INTO matrix_destination_rooms
     (destination, room_id, last_successful_stream_ordering)
 SELECT destination, e.room_id, 0
   FROM unnest($1::text[]) AS destination
  CROSS JOIN (SELECT room_id FROM matrix_events WHERE event_id = $2) AS e
 ON CONFLICT (destination, room_id) DO NOTHING";

/// [`last_successful`]: one room of one destination.
const LAST_SQL: &str = "SELECT last_successful_stream_ordering FROM matrix_destination_rooms
 WHERE destination = $1 AND room_id = $2";

/// [`catch_up_events`]: the local forward extremities newer than what the destination has.
///
/// Only rooms the destination still has a joined member in count.
const CATCH_UP_SQL: &str = "SELECT e.event_id, e.room_id, e.stream_ordering
   FROM matrix_destination_rooms dr
   JOIN matrix_forward_extremities fe ON fe.room_id = dr.room_id
   JOIN matrix_events e ON e.event_id = fe.event_id
  WHERE dr.destination = $1
    AND e.stream_ordering > dr.last_successful_stream_ordering
    AND substr(e.sender, strpos(e.sender, ':') + 1) = $2
    AND NOT e.outlier AND NOT e.soft_failed AND e.rejected_reason IS NULL
    AND EXISTS (SELECT 1 FROM matrix_memberships m
                 WHERE m.room_id = dr.room_id AND m.membership = 'join'
                   AND substr(m.user_id, strpos(m.user_id, ':') + 1) = dr.destination)
  ORDER BY e.stream_ordering
  LIMIT $3";

/// A local forward extremity a destination has yet to receive.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct CatchUpEvent {
    /// The event.
    pub event_id: String,
    /// The room it is an extremity of.
    pub room_id: String,
    /// Where it sits in this server's stream.
    pub stream_ordering: i64,
}

/// Records that `destination` accepted the events `event_ids`, per room.
///
/// An event that is not stored is ignored, and a room's position never moves back.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn record_sent(pool: &PgPool, destination: &str, event_ids: &[String]) -> AppResult<()> {
    if event_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(RECORD_SENT_SQL)
        .bind(destination)
        .bind(event_ids)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// Lists the room of `event_id` for each of `destinations`, at 0 when it is not listed yet.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn track_event_room(
    pool: &PgPool,
    destinations: &[String],
    event_id: &str,
) -> AppResult<()> {
    if destinations.is_empty() {
        return Ok(());
    }
    sqlx::query(TRACK_SQL)
        .bind(destinations)
        .bind(event_id)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// The stream ordering of the last event of `room_id` that `destination` accepted, if known.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn last_successful(
    pool: &PgPool,
    destination: &str,
    room_id: &str,
) -> AppResult<Option<i64>> {
    let found = sqlx::query_scalar::<_, i64>(LAST_SQL)
        .bind(destination)
        .bind(room_id)
        .fetch_optional(pool)
        .await?;
    Ok(found)
}

/// The oldest `limit` forward extremities sent by `origin` that `destination` lacks.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn catch_up_events(
    pool: &PgPool,
    destination: &str,
    origin: &str,
    limit: i64,
) -> AppResult<Vec<CatchUpEvent>> {
    let found = sqlx::query_as::<_, CatchUpEvent>(CATCH_UP_SQL)
        .bind(destination)
        .bind(origin)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(found)
}
