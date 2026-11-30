//! Matrix typing state: who is typing in which room, until when.
//!
//! Typing is never a room event. `matrix_typing` is an `UNLOGGED` table the
//! app processes share, one row per `(room, user)`. A row counts as typing
//! only while its `typing` flag holds and `expires_at` is in the future, so
//! readers filter expired rows themselves; [`expire`] and [`prune`] are the
//! sweep that tidies the table.
//!
//! Every change of a room's typers takes a new `stream_id` from the table's
//! sequence, which is the typing stream position. A user who stops, or whose
//! timeout the sweep finds run out, keeps a tombstone row (`typing = false`,
//! `expires_at` = when it changed) so [`rows_in_changed_rooms`] still finds
//! the change; [`prune`] deletes tombstones once they are old.
//!
//! Every function that depends on the time takes it as `now`, so a test sets
//! the clock instead of waiting.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgExecutor};

/// The table the typing stream position is read from.
pub const POSITION_TABLE: &str = "matrix_typing";
/// The query for the typing stream position: the highest `stream_id`, 0 if empty.
pub const POSITION_SQL: &str = "SELECT COALESCE(MAX(stream_id), 0)::bigint FROM matrix_typing";

/// [`start`]: marks the user typing until `$3`.
///
/// `$4` is now. The row takes a new `stream_id` unless the user was already
/// typing, so a client refreshing its timer does not wake every `/sync`. The
/// result says whether the room's typers changed.
const START_SQL: &str = "WITH prior AS (
    SELECT (typing AND expires_at > $4) AS active
      FROM matrix_typing
     WHERE room_id = $1 AND user_id = $2
)
INSERT INTO matrix_typing (room_id, user_id, expires_at, typing)
     VALUES ($1, $2, $3, true)
ON CONFLICT (room_id, user_id) DO UPDATE SET
       expires_at = EXCLUDED.expires_at,
       typing = true,
       stream_id = CASE WHEN matrix_typing.typing AND matrix_typing.expires_at > $4
                        THEN matrix_typing.stream_id
                        ELSE nextval('matrix_typing_stream_id_seq') END
RETURNING NOT COALESCE((SELECT active FROM prior), false)";

/// [`stop`]: turns the user's live row into a tombstone as of `$3`.
const STOP_SQL: &str = "UPDATE matrix_typing
       SET typing = false, expires_at = $3, stream_id = nextval('matrix_typing_stream_id_seq')
     WHERE room_id = $1 AND user_id = $2 AND typing AND expires_at > $3";

/// [`rows_in_changed_rooms`]: every row of the rooms in `$1` where some row
/// has a `stream_id` above `$2`, with whether it is typing at `$3`.
const CHANGED_ROOMS_SQL: &str = "SELECT room_id, user_id, (typing AND expires_at > $3) AS active
  FROM matrix_typing
 WHERE room_id = ANY($1::text[])
   AND room_id IN (SELECT room_id FROM matrix_typing
                    WHERE room_id = ANY($1::text[]) AND stream_id > $2)
 ORDER BY room_id, stream_id";

/// [`expire`]: turns the rows whose timeout ran out at `$1` into tombstones.
const EXPIRE_SQL: &str = "UPDATE matrix_typing
       SET typing = false, expires_at = $1, stream_id = nextval('matrix_typing_stream_id_seq')
     WHERE typing AND expires_at <= $1
 RETURNING room_id";

/// [`prune`]: deletes the tombstones from `$1` or earlier.
const PRUNE_SQL: &str = "DELETE FROM matrix_typing WHERE NOT typing AND expires_at <= $1";

/// One user's row in a room that changed.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct TypingRow {
    /// The room.
    pub room_id: String,
    /// The user the row is about.
    pub user_id: String,
    /// Whether the user is typing at the time asked about.
    pub active: bool,
}

/// Marks `user_id` typing in `room_id` until `expires_at`.
///
/// Returns whether the room's typers changed: `false` when the user was
/// already typing and only their timer moved.
///
/// # Errors
///
/// The database error if the statement fails.
pub async fn start<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
    expires_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar::<_, bool>(START_SQL)
        .bind(room_id)
        .bind(user_id)
        .bind(expires_at)
        .bind(now)
        .fetch_one(executor)
        .await
}

/// Marks `user_id` as no longer typing in `room_id` at `now`.
///
/// Returns whether the room's typers changed: `false` when the user was not
/// typing.
///
/// # Errors
///
/// The database error if the statement fails.
pub async fn stop<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let stopped = sqlx::query(STOP_SQL)
        .bind(room_id)
        .bind(user_id)
        .bind(now)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(stopped > 0)
}

/// Every row of those of `rooms` where something changed after `since`.
///
/// Each row says whether its user is typing at `now`, in the order the
/// changes happened.
///
/// # Errors
///
/// The database error if the query fails.
pub async fn rows_in_changed_rooms<'e, E: PgExecutor<'e>>(
    executor: E,
    rooms: &[String],
    since: i64,
    now: DateTime<Utc>,
) -> Result<Vec<TypingRow>, sqlx::Error> {
    sqlx::query_as::<_, TypingRow>(CHANGED_ROOMS_SQL)
        .bind(rooms)
        .bind(since)
        .bind(now)
        .fetch_all(executor)
        .await
}

/// The highest typing stream position, 0 when nothing was ever recorded.
///
/// # Errors
///
/// The database error if the query fails.
pub async fn position<'e, E: PgExecutor<'e>>(executor: E) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(POSITION_SQL)
        .fetch_one(executor)
        .await
}

/// Turns the rows that timed out by `now` into tombstones with a new position.
///
/// Returns the rooms whose typers changed, once each in no set order.
///
/// # Errors
///
/// The database error if the statement fails.
pub async fn expire<'e, E: PgExecutor<'e>>(
    executor: E,
    now: DateTime<Utc>,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>(EXPIRE_SQL)
        .bind(now)
        .fetch_all(executor)
        .await
}

/// Deletes the tombstones recorded at or before `before`, returning how many.
///
/// # Errors
///
/// The database error if the statement fails.
pub async fn prune<'e, E: PgExecutor<'e>>(
    executor: E,
    before: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let deleted = sqlx::query(PRUNE_SQL)
        .bind(before)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(deleted)
}
