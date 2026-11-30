//! Reads that decide who may see a room or one of its events.
//!
//! Matrix lets a user read an event by the room's history visibility at the
//! time of the event and the user's membership then and now. The facts come
//! from the stored events: the last `m.room.history_visibility` and the user's
//! last `m.room.member` event at or before an event's `stream_ordering`, plus
//! the denormalised current memberships. Events that failed auth (rejected)
//! are ignored.

use sqlx::PgExecutor;

use crate::error::AppResult;

/// [`room_exists`]: whether any event of the room is stored.
const ROOM_EXISTS_SQL: &str = "SELECT EXISTS (SELECT 1 FROM matrix_events WHERE room_id = $1)";

/// [`history_visibility_at`]: the setting of the last visibility event at or
/// before the position.
const HISTORY_VISIBILITY_AT_SQL: &str = "SELECT json -> 'content' ->> 'history_visibility'
       FROM matrix_events
      WHERE room_id = $1
        AND \"type\" = 'm.room.history_visibility'
        AND state_key = ''
        AND stream_ordering <= $2
        AND rejected_reason IS NULL
   ORDER BY stream_ordering DESC
      LIMIT 1";

/// [`membership_at`]: the membership of the user's last member event at or
/// before the position.
const MEMBERSHIP_AT_SQL: &str = "SELECT json -> 'content' ->> 'membership'
       FROM matrix_events
      WHERE room_id = $1
        AND \"type\" = 'm.room.member'
        AND state_key = $2
        AND stream_ordering <= $3
        AND rejected_reason IS NULL
   ORDER BY stream_ordering DESC
      LIMIT 1";

/// [`current_membership`]: the user's membership row.
const CURRENT_MEMBERSHIP_SQL: &str =
    "SELECT membership FROM matrix_memberships WHERE room_id = $1 AND user_id = $2";

/// [`ever_joined`]: whether any accepted member event of the user says `join`.
const EVER_JOINED_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM matrix_events
     WHERE room_id = $1
       AND \"type\" = 'm.room.member'
       AND state_key = $2
       AND json -> 'content' ->> 'membership' = 'join'
       AND rejected_reason IS NULL
)";

/// Whether this server stores any event of the room.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn room_exists<'e, E: PgExecutor<'e>>(executor: E, room_id: &str) -> AppResult<bool> {
    let exists = sqlx::query_scalar::<_, bool>(ROOM_EXISTS_SQL)
        .bind(room_id)
        .fetch_one(executor)
        .await?;
    Ok(exists)
}

/// The room's `history_visibility` as of `stream_ordering`.
///
/// `None` when it had never been set (the room then behaves as `shared`).
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn history_visibility_at<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    stream_ordering: i64,
) -> AppResult<Option<String>> {
    let setting = sqlx::query_scalar::<_, Option<String>>(HISTORY_VISIBILITY_AT_SQL)
        .bind(room_id)
        .bind(stream_ordering)
        .fetch_optional(executor)
        .await?;
    Ok(setting.flatten())
}

/// The user's membership of the room as of `stream_ordering`.
///
/// `None` when they had no member event by then.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn membership_at<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
    stream_ordering: i64,
) -> AppResult<Option<String>> {
    let membership = sqlx::query_scalar::<_, Option<String>>(MEMBERSHIP_AT_SQL)
        .bind(room_id)
        .bind(user_id)
        .bind(stream_ordering)
        .fetch_optional(executor)
        .await?;
    Ok(membership.flatten())
}

/// The user's membership of the room now, or `None` when they never had one.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn current_membership<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<Option<String>> {
    let membership = sqlx::query_scalar::<_, String>(CURRENT_MEMBERSHIP_SQL)
        .bind(room_id)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(membership)
}

/// Whether the user has ever been joined to the room, whatever they are now.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn ever_joined<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<bool> {
    let joined = sqlx::query_scalar::<_, bool>(EVER_JOINED_SQL)
        .bind(room_id)
        .bind(user_id)
        .fetch_one(executor)
        .await?;
    Ok(joined)
}
