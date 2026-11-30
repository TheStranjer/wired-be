//! Redactions: `matrix_events.redacted_by` and the `matrix_pending_redactions` table.
//!
//! An accepted `m.room.redaction` marks its target with [`set_redacted_by`].
//! When the target is not stored yet the redaction waits in
//! `matrix_pending_redactions` ([`insert_pending`]) until [`take_pending`]
//! hands it over as the target arrives. Shape follows Synapse's `redactions`
//! table.

use sqlx::PgExecutor;

use crate::error::AppResult;

/// [`set_redacted_by`]: marks a stored event, unless a redaction already did.
const SET_REDACTED_BY_SQL: &str = "UPDATE matrix_events
       SET redacted_by = $2
     WHERE event_id = $1 AND redacted_by IS NULL";

/// [`insert_pending`]: remembers a redaction of an unknown event; the first one stays.
const INSERT_PENDING_SQL: &str = "INSERT INTO matrix_pending_redactions (target_id, redaction_id)
     VALUES ($1, $2)
ON CONFLICT (target_id) DO NOTHING";

/// [`take_pending`]: removes and returns the redaction waiting for an event.
const TAKE_PENDING_SQL: &str = "DELETE FROM matrix_pending_redactions
     WHERE target_id = $1
 RETURNING redaction_id";

/// [`pending_for`]: the redaction waiting for an event.
const PENDING_FOR_SQL: &str = "SELECT redaction_id FROM matrix_pending_redactions
     WHERE target_id = $1";

/// Marks the stored event `target_id` as redacted by `redaction_id`.
///
/// Returns whether the event was marked: `false` when it is not stored or
/// is redacted already (the first redaction stays).
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn set_redacted_by<'e, E: PgExecutor<'e>>(
    executor: E,
    target_id: &str,
    redaction_id: &str,
) -> AppResult<bool> {
    let changed = sqlx::query(SET_REDACTED_BY_SQL)
        .bind(target_id)
        .bind(redaction_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(changed == 1)
}

/// Records that `redaction_id` redacts `target_id`, an event not stored yet.
///
/// A target that already has a pending redaction keeps the first one.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn insert_pending<'e, E: PgExecutor<'e>>(
    executor: E,
    target_id: &str,
    redaction_id: &str,
) -> AppResult<()> {
    sqlx::query(INSERT_PENDING_SQL)
        .bind(target_id)
        .bind(redaction_id)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Removes the redaction waiting for `target_id` and returns its event ID, if any.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn take_pending<'e, E: PgExecutor<'e>>(
    executor: E,
    target_id: &str,
) -> AppResult<Option<String>> {
    let taken = sqlx::query_scalar::<_, String>(TAKE_PENDING_SQL)
        .bind(target_id)
        .fetch_optional(executor)
        .await?;
    Ok(taken)
}

/// The redaction waiting for `target_id`, without removing it.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn pending_for<'e, E: PgExecutor<'e>>(
    executor: E,
    target_id: &str,
) -> AppResult<Option<String>> {
    let found = sqlx::query_scalar::<_, String>(PENDING_FOR_SQL)
        .bind(target_id)
        .fetch_optional(executor)
        .await?;
    Ok(found)
}
