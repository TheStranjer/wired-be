//! Matrix read receipts and the fully-read marker.
//!
//! One row of `matrix_receipts` per `(room, user, receipt type, thread)`
//! holds the newest event the user has read there. Receipts of type
//! [`READ`] and [`READ_PRIVATE`] go through [`advance`], which never moves
//! one backwards (events are compared by `stream_ordering`). The
//! [`FULLY_READ`] marker is room account data; until that has its own table
//! it is kept here by [`set_marker`], which moves freely, and [`since`] never
//! reports it as a receipt.
//!
//! Every write takes a fresh `stream_id` from the table's sequence: that is
//! the receipts position of a sync token.

use sqlx::{FromRow, PgExecutor};

use crate::error::AppResult;

/// The receipt type of a public read receipt.
pub const READ: &str = "m.read";
/// The receipt type of a private read receipt, shown to nobody but its owner.
pub const READ_PRIVATE: &str = "m.read.private";
/// The type of the fully-read marker, which is account data, not a receipt.
pub const FULLY_READ: &str = "m.fully_read";

/// [`advance`]: stores a receipt unless the stored one is as new or newer.
///
/// An event this server does not hold counts as `stream_ordering` 0, so a
/// receipt on a vanished event is replaced by any real one.
const ADVANCE_SQL: &str = "INSERT INTO matrix_receipts
        (room_id, user_id, receipt_type, thread_id, event_id, ts)
     VALUES ($1, $2, $3, $4, $5, $6)
ON CONFLICT (room_id, user_id, receipt_type, thread_id) DO UPDATE
        SET event_id = EXCLUDED.event_id,
            ts = EXCLUDED.ts,
            stream_id = nextval('matrix_receipts_stream_id_seq')
      WHERE COALESCE((SELECT stream_ordering FROM matrix_events
                       WHERE event_id = EXCLUDED.event_id), 0)
          > COALESCE((SELECT stream_ordering FROM matrix_events
                       WHERE event_id = matrix_receipts.event_id), 0)
  RETURNING stream_id";

/// [`set_marker`]: stores a marker wherever it points.
const SET_MARKER_SQL: &str = "INSERT INTO matrix_receipts
        (room_id, user_id, receipt_type, thread_id, event_id, ts)
     VALUES ($1, $2, $3, $4, $5, $6)
ON CONFLICT (room_id, user_id, receipt_type, thread_id) DO UPDATE
        SET event_id = EXCLUDED.event_id,
            ts = EXCLUDED.ts,
            stream_id = nextval('matrix_receipts_stream_id_seq')
  RETURNING stream_id";

/// [`fully_read`]: the event a user's marker in a room points at.
const FULLY_READ_SQL: &str = "SELECT event_id FROM matrix_receipts
     WHERE room_id = $1 AND user_id = $2 AND receipt_type = 'm.fully_read'
       AND thread_id = ''";

/// [`since`]: the receipts a viewer may see in some rooms after a position.
const SINCE_SQL: &str = "SELECT room_id, user_id, receipt_type, thread_id, event_id, ts, stream_id
       FROM matrix_receipts
      WHERE room_id = ANY($2)
        AND stream_id > $3
        AND receipt_type <> 'm.fully_read'
        AND (receipt_type <> 'm.read.private' OR user_id = $1)
   ORDER BY stream_id";

/// One row of `matrix_receipts`.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct MatrixReceipt {
    /// The room.
    pub room_id: String,
    /// The reader's user ID.
    pub user_id: String,
    /// [`READ`], [`READ_PRIVATE`] or [`FULLY_READ`].
    pub receipt_type: String,
    /// The thread the receipt is for; empty for an unthreaded receipt.
    pub thread_id: String,
    /// The newest event the user has read.
    pub event_id: String,
    /// When the receipt was sent, in milliseconds since the epoch.
    pub ts: i64,
    /// The receipts stream position of the write.
    pub stream_id: i64,
}

/// What [`advance`] and [`set_marker`] store.
#[derive(Clone, Copy, Debug)]
pub struct NewReceipt<'a> {
    /// The room.
    pub room_id: &'a str,
    /// The reader's user ID.
    pub user_id: &'a str,
    /// [`READ`], [`READ_PRIVATE`] or [`FULLY_READ`].
    pub receipt_type: &'a str,
    /// The thread; empty for an unthreaded receipt.
    pub thread_id: &'a str,
    /// The event read.
    pub event_id: &'a str,
    /// The time of the receipt, in milliseconds since the epoch.
    pub ts: i64,
}

/// Stores a receipt unless it would move the stored one backwards.
///
/// The answer is the new stream position, or `None` when the stored receipt
/// points at the same event or a newer one and nothing changed.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn advance<'e, E: PgExecutor<'e>>(
    executor: E,
    new: &NewReceipt<'_>,
) -> AppResult<Option<i64>> {
    let stream_id = sqlx::query_scalar::<_, i64>(ADVANCE_SQL)
        .bind(new.room_id)
        .bind(new.user_id)
        .bind(new.receipt_type)
        .bind(new.thread_id)
        .bind(new.event_id)
        .bind(new.ts)
        .fetch_optional(executor)
        .await?;
    Ok(stream_id)
}

/// Stores a marker, moving it forwards or backwards; returns its new stream position.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn set_marker<'e, E: PgExecutor<'e>>(
    executor: E,
    new: &NewReceipt<'_>,
) -> AppResult<i64> {
    let stream_id = sqlx::query_scalar::<_, i64>(SET_MARKER_SQL)
        .bind(new.room_id)
        .bind(new.user_id)
        .bind(new.receipt_type)
        .bind(new.thread_id)
        .bind(new.event_id)
        .bind(new.ts)
        .fetch_one(executor)
        .await?;
    Ok(stream_id)
}

/// The event the user's fully-read marker in the room points at, if one is set.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn fully_read<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<Option<String>> {
    let event_id = sqlx::query_scalar::<_, String>(FULLY_READ_SQL)
        .bind(room_id)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(event_id)
}

/// The receipts in `room_ids` written after stream position `after`, oldest first.
///
/// `viewer` sees every public receipt and only their own private ones; the
/// fully-read marker is never a receipt.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn since<'e, E: PgExecutor<'e>>(
    executor: E,
    viewer: &str,
    room_ids: &[String],
    after: i64,
) -> AppResult<Vec<MatrixReceipt>> {
    let rows = sqlx::query_as::<_, MatrixReceipt>(SINCE_SQL)
        .bind(viewer)
        .bind(room_ids)
        .bind(after)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}
