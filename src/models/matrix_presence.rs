//! Matrix presence rows (`matrix_presence`).
//!
//! One row per user who has set or synced presence, with the stream position
//! (`stream_id`) `/sync` reads changes by. Writes go through [`upsert`], which
//! takes a new stream position only when the caller says the change is one
//! other users should see. The room-sharing queries live here as well, since
//! presence is only shown to users who share a room.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgExecutor};

use crate::error::AppResult;

/// [`get`]: the row of one user.
const GET_SQL: &str = "SELECT * FROM matrix_presence WHERE user_id = $1";

/// [`upsert`]: writes the row, taking a new stream position when `$7` is set.
const UPSERT_SQL: &str = "INSERT INTO matrix_presence
       (user_id, state, status_msg, last_active_ts, last_user_sync_ts, currently_active)
     VALUES ($1, $2, $3, $4, $5, $6)
ON CONFLICT (user_id) DO UPDATE SET
       state = EXCLUDED.state,
       status_msg = EXCLUDED.status_msg,
       last_active_ts = EXCLUDED.last_active_ts,
       last_user_sync_ts = EXCLUDED.last_user_sync_ts,
       currently_active = EXCLUDED.currently_active,
       stream_id = CASE WHEN $7::boolean THEN nextval('matrix_presence_stream_id_seq')
                        ELSE matrix_presence.stream_id END";

/// [`timed_out`]: the rows that are due a timeout at `$1` (idle for `$2`
/// seconds, or silent for `$3`), among the users of server `$4`.
///
/// Remote users are left out: their own server applies their timeouts.
const TIMED_OUT_SQL: &str = "SELECT * FROM matrix_presence
     WHERE state <> 'offline'
       AND substr(user_id, strpos(user_id, ':') + 1) = $4
       AND (COALESCE(last_user_sync_ts, last_active_ts)
                <= $1::timestamptz - make_interval(secs => $3::float8)
            OR (state = 'online'
                AND last_active_ts <= $1::timestamptz - make_interval(secs => $2::float8)))
  ORDER BY stream_id";

/// [`demote`]: moves a row from one state to a quieter one.
///
/// It only writes when the row still has the state `$3` the caller saw, so
/// two sweeps never both announce one change.
const DEMOTE_SQL: &str = "UPDATE matrix_presence
     SET state = $2, currently_active = false,
         stream_id = nextval('matrix_presence_stream_id_seq')
   WHERE user_id = $1 AND state = $3";

/// [`changes_since`]: the changes past position `$2` of the user `$1` and the users
/// who share a joined room with them.
const SINCE_SQL: &str = "SELECT p.* FROM matrix_presence p
     WHERE p.stream_id > $2
       AND (p.user_id = $1 OR EXISTS (
            SELECT 1 FROM matrix_memberships mine
              JOIN matrix_memberships theirs ON theirs.room_id = mine.room_id
             WHERE mine.user_id = $1 AND mine.membership = 'join'
               AND theirs.user_id = p.user_id AND theirs.membership = 'join'))
  ORDER BY p.stream_id";

/// [`newly_shared`]: the rows of the users who began to share a joined room with `$1`
/// in `($2, $3]`, whoever joined: `$1` or the other user.
const NEWLY_SHARED_SQL: &str = "SELECT p.* FROM matrix_presence p
     WHERE p.user_id IN (
            SELECT theirs.user_id FROM matrix_memberships mine
              JOIN matrix_memberships theirs ON theirs.room_id = mine.room_id
             WHERE mine.user_id = $1 AND mine.membership = 'join'
               AND theirs.user_id <> $1 AND theirs.membership = 'join'
               AND ((mine.stream_ordering > $2 AND mine.stream_ordering <= $3)
                    OR (theirs.stream_ordering > $2 AND theirs.stream_ordering <= $3)))
  ORDER BY p.stream_id";

/// [`peers`]: the users of server `$2` who share a joined room with `$1`.
const PEERS_SQL: &str = "SELECT DISTINCT theirs.user_id
       FROM matrix_memberships mine
       JOIN matrix_memberships theirs ON theirs.room_id = mine.room_id
      WHERE mine.user_id = $1 AND mine.membership = 'join'
        AND theirs.membership = 'join' AND theirs.user_id <> $1
        AND substr(theirs.user_id, strpos(theirs.user_id, ':') + 1) = $2
   ORDER BY theirs.user_id";

/// [`room_mates`]: everyone joined to a room `$1` is joined to, `$1` included.
const ROOM_MATES_SQL: &str = "SELECT DISTINCT theirs.user_id
       FROM matrix_memberships mine
       JOIN matrix_memberships theirs ON theirs.room_id = mine.room_id
      WHERE mine.user_id = $1 AND mine.membership = 'join'
        AND theirs.membership = 'join'
   ORDER BY theirs.user_id";

/// [`shares_room`]: whether the users `$1` and `$2` are joined to one room.
const SHARES_ROOM_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM matrix_memberships mine
      JOIN matrix_memberships theirs ON theirs.room_id = mine.room_id
     WHERE mine.user_id = $1 AND mine.membership = 'join'
       AND theirs.user_id = $2 AND theirs.membership = 'join'
)";

/// One row of `matrix_presence`: a user's presence and where it sits in the stream.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct MatrixPresence {
    /// The Matrix user ID.
    pub user_id: String,
    /// `online`, `unavailable` or `offline`.
    pub state: String,
    /// The user's status message, if they set one.
    pub status_msg: Option<String>,
    /// When the user last did something that counts as being active.
    pub last_active_ts: DateTime<Utc>,
    /// When the user last synced or set their presence; `None` if never.
    pub last_user_sync_ts: Option<DateTime<Utc>>,
    /// Whether the user is active right now.
    pub currently_active: bool,
    /// The row's position in the presence stream.
    pub stream_id: i64,
}

/// A row to write with [`upsert`].
#[derive(Clone, Debug)]
pub struct PresenceWrite<'a> {
    /// The Matrix user ID.
    pub user_id: &'a str,
    /// `online`, `unavailable` or `offline`.
    pub state: &'a str,
    /// The status message to store.
    pub status_msg: Option<&'a str>,
    /// When the user was last active.
    pub last_active_ts: DateTime<Utc>,
    /// When the user last synced or set their presence.
    pub last_user_sync_ts: Option<DateTime<Utc>>,
    /// Whether the user is active right now.
    pub currently_active: bool,
    /// Whether this write is a change other users must be told about.
    pub bump_stream: bool,
}

/// The presence row of `user_id`, or `None` if they never set or synced it.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
) -> AppResult<Option<MatrixPresence>> {
    let row = sqlx::query_as::<_, MatrixPresence>(GET_SQL)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(row)
}

/// Writes `write`, creating the row or replacing the stored one.
///
/// A new stream position is taken when the row is new or `write.bump_stream`
/// is set; otherwise the old one stays.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn upsert<'e, E: PgExecutor<'e>>(
    executor: E,
    write: &PresenceWrite<'_>,
) -> AppResult<()> {
    sqlx::query(UPSERT_SQL)
        .bind(write.user_id)
        .bind(write.state)
        .bind(write.status_msg)
        .bind(write.last_active_ts)
        .bind(write.last_user_sync_ts)
        .bind(write.currently_active)
        .bind(write.bump_stream)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// The rows of `server_name`'s users not offline that are idle past `idle_secs` or silent past
/// `silent_secs` at `now`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn timed_out<'e, E: PgExecutor<'e>>(
    executor: E,
    now: DateTime<Utc>,
    idle_secs: f64,
    silent_secs: f64,
    server_name: &str,
) -> AppResult<Vec<MatrixPresence>> {
    let rows = sqlx::query_as::<_, MatrixPresence>(TIMED_OUT_SQL)
        .bind(now)
        .bind(idle_secs)
        .bind(silent_secs)
        .bind(server_name)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// Moves `user_id` from state `from` to `to`, if it is still in `from`.
///
/// Returns whether it wrote. The user stops being currently active.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn demote<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    from: &str,
    to: &str,
) -> AppResult<bool> {
    let written = sqlx::query(DEMOTE_SQL)
        .bind(user_id)
        .bind(to)
        .bind(from)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(written == 1)
}

/// The rows past stream position `since` that `user_id` may see, oldest first.
///
/// That is the user's own row and those of the users who share a joined room
/// with them.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn changes_since<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    since: i64,
) -> AppResult<Vec<MatrixPresence>> {
    let rows = sqlx::query_as::<_, MatrixPresence>(SINCE_SQL)
        .bind(user_id)
        .bind(since)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// The rows of the users who began to share a joined room with `user_id` in `(after, up_to]`.
///
/// Either `user_id` joined a room in the range, which gives them its other
/// joined members, or another user joined a room `user_id` is in. A user
/// with no presence row has none here.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn newly_shared<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    after: i64,
    up_to: i64,
) -> AppResult<Vec<MatrixPresence>> {
    let rows = sqlx::query_as::<_, MatrixPresence>(NEWLY_SHARED_SQL)
        .bind(user_id)
        .bind(after)
        .bind(up_to)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// The users of `server_name` who share a joined room with `user_id`, sorted.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn peers<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    server_name: &str,
) -> AppResult<Vec<String>> {
    let users = sqlx::query_scalar::<_, String>(PEERS_SQL)
        .bind(user_id)
        .bind(server_name)
        .fetch_all(executor)
        .await?;
    Ok(users)
}

/// Everyone, local or remote, joined to a room `user_id` is joined to, them included.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn room_mates<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
) -> AppResult<Vec<String>> {
    let users = sqlx::query_scalar::<_, String>(ROOM_MATES_SQL)
        .bind(user_id)
        .fetch_all(executor)
        .await?;
    Ok(users)
}

/// Whether `user_id` and `other` are both joined to some room.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn shares_room<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    other: &str,
) -> AppResult<bool> {
    let shared = sqlx::query_scalar::<_, bool>(SHARES_ROOM_SQL)
        .bind(user_id)
        .bind(other)
        .fetch_one(executor)
        .await?;
    Ok(shared)
}
