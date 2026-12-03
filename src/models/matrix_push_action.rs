//! The `matrix_event_push_actions` table: which events notify which local users.
//!
//! The persist pipeline writes a row with [`insert`], in the transaction that
//! stores the event, for every local member it notifies or highlights. `/sync`
//! reads [`unread_counts`]; `GET /notifications` reads [`list`]; a daily job
//! calls [`delete_older_than`].
//!
//! A row is unread while its `stream_ordering` is after the user's latest
//! `m.read` or `m.read.private` receipt in the room (compared by the stream
//! ordering of the receipt's event). An unthreaded receipt (empty `thread_id`)
//! covers every thread; a threaded one covers only its own thread. Shape
//! follows Synapse's `event_push_actions`.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{FromRow, PgConnection, PgExecutor};

use crate::error::AppResult;

/// The `thread_id` of an event that is in no thread.
pub const MAIN_THREAD: &str = "main";

/// [`insert`]: one row; a repeated `(event, user)` is left as it is.
const INSERT_SQL: &str = "INSERT INTO matrix_event_push_actions
       (event_id, user_id, room_id, stream_ordering, notify, highlight, thread_id, actions)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
ON CONFLICT (event_id, user_id) DO NOTHING";

/// The SQL of the stream ordering of the user's latest receipt covering row `p`, or 0 without one.
///
/// A macro, so `concat!` can splice it into the static query strings.
macro_rules! read_up_to_sql {
    () => {
        "COALESCE((SELECT MAX(e.stream_ordering)
          FROM matrix_receipts r
          JOIN matrix_events e ON e.event_id = r.event_id
         WHERE r.room_id = p.room_id AND r.user_id = p.user_id
           AND r.receipt_type IN ('m.read', 'm.read.private')
           AND r.thread_id IN ('', p.thread_id)), 0)"
    };
}

/// [`unread_counts`]: the unread counts per room and thread of user `$1` in rooms `$2`.
const UNREAD_COUNTS_SQL: &str = concat!(
    "SELECT p.room_id, p.thread_id,
            COUNT(*) FILTER (WHERE p.notify) AS notification_count,
            COUNT(*) FILTER (WHERE p.highlight) AS highlight_count
       FROM matrix_event_push_actions p
      WHERE p.user_id = $1 AND p.room_id = ANY($2)
        AND p.stream_ordering > ",
    read_up_to_sql!(),
    "
   GROUP BY p.room_id, p.thread_id
   ORDER BY p.room_id, p.thread_id"
);

/// [`list`]: the notifications of user `$1`, before `$2`, highlighted only if `$3`, up to `$4`.
const LIST_SQL: &str = concat!(
    "SELECT p.event_id, p.room_id, p.actions, p.stream_ordering, p.inserted_at,
            p.stream_ordering <= ",
    read_up_to_sql!(),
    " AS \"read\"
       FROM matrix_event_push_actions p
      WHERE p.user_id = $1 AND p.notify
        AND ($2::bigint IS NULL OR p.stream_ordering < $2)
        AND (NOT $3::boolean OR p.highlight)
   ORDER BY p.stream_ordering DESC
      LIMIT $4"
);

/// [`delete_older_than`]: rows inserted before `$1`.
const DELETE_SQL: &str = "DELETE FROM matrix_event_push_actions WHERE inserted_at < $1";

/// One row to store with [`insert`].
#[derive(Clone, Copy, Debug)]
pub struct NewPushAction<'a> {
    /// The event.
    pub event_id: &'a str,
    /// The local user the event notifies.
    pub user_id: &'a str,
    /// The room.
    pub room_id: &'a str,
    /// The event's `stream_ordering`.
    pub stream_ordering: i64,
    /// Whether the event notifies the user.
    pub notify: bool,
    /// Whether the event is highlighted for the user.
    pub highlight: bool,
    /// The thread root the event is in, or [`MAIN_THREAD`].
    pub thread_id: &'a str,
    /// The action list of the rule that matched.
    pub actions: &'a Value,
}

/// The unread counts of one thread of one room.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct UnreadCount {
    /// The room.
    pub room_id: String,
    /// The thread root, or [`MAIN_THREAD`].
    pub thread_id: String,
    /// Unread events that notify.
    pub notification_count: i64,
    /// Unread events that are highlighted.
    pub highlight_count: i64,
}

/// One notification of `GET /notifications`.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct NotificationRow {
    /// The event.
    pub event_id: String,
    /// The room.
    pub room_id: String,
    /// The action list of the rule that matched.
    pub actions: Value,
    /// The event's `stream_ordering`, which the paging token is made of.
    pub stream_ordering: i64,
    /// When the notification was recorded.
    pub inserted_at: DateTime<Utc>,
    /// Whether the user's latest receipt covers the event.
    pub read: bool,
}

/// What [`list`] reads.
#[derive(Clone, Copy, Debug)]
pub struct NotificationQuery<'a> {
    /// The local user's full Matrix user ID.
    pub user_id: &'a str,
    /// Only rows with a `stream_ordering` below this; `None` for the newest.
    pub before: Option<i64>,
    /// Whether only highlighted notifications are returned.
    pub highlight_only: bool,
    /// The most rows to return.
    pub limit: i64,
}

/// Stores a push action.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert(conn: &mut PgConnection, new: &NewPushAction<'_>) -> AppResult<()> {
    sqlx::query(INSERT_SQL)
        .bind(new.event_id)
        .bind(new.user_id)
        .bind(new.room_id)
        .bind(new.stream_ordering)
        .bind(new.notify)
        .bind(new.highlight)
        .bind(new.thread_id)
        .bind(new.actions)
        .execute(conn)
        .await
        .map(drop)?;
    Ok(())
}

/// The unread counts of `user_id` in `room_ids`, per room and thread.
///
/// A room or thread with nothing unread has no entry.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn unread_counts<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    room_ids: &[String],
) -> AppResult<Vec<UnreadCount>> {
    let rows = sqlx::query_as::<_, UnreadCount>(UNREAD_COUNTS_SQL)
        .bind(user_id)
        .bind(room_ids)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// The notifications of a user, newest first.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn list<'e, E: PgExecutor<'e>>(
    executor: E,
    query: &NotificationQuery<'_>,
) -> AppResult<Vec<NotificationRow>> {
    let rows = sqlx::query_as::<_, NotificationRow>(LIST_SQL)
        .bind(query.user_id)
        .bind(query.before)
        .bind(query.highlight_only)
        .bind(query.limit)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// Deletes the rows inserted before `cutoff` and returns how many there were.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete_older_than<'e, E: PgExecutor<'e>>(
    executor: E,
    cutoff: DateTime<Utc>,
) -> AppResult<u64> {
    let deleted = sqlx::query(DELETE_SQL)
        .bind(cutoff)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(deleted)
}
