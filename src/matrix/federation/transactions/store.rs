//! The `matrix_federation_txns` table: the answers of transactions already handled.

use serde_json::Value;
use sqlx::PgConnection;
use tracing::warn;

use crate::matrix::error::MatrixError;

/// Takes the transaction-scoped advisory lock of `origin`, waiting for its holder.
const LOCK_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('matrix_federation_txn:' || $1::text, 0))";
/// Deletes the answers older than the 24 hours they are kept.
const SWEEP_SQL: &str =
    "DELETE FROM matrix_federation_txns WHERE inserted_at < now() - interval '24 hours'";
/// The answer kept for a transaction.
const FIND_SQL: &str =
    "SELECT response FROM matrix_federation_txns WHERE origin = $1 AND txn_id = $2";
/// Keeps the answer of a transaction.
const SAVE_SQL: &str = "INSERT INTO matrix_federation_txns (origin, txn_id, response) \
                        VALUES ($1, $2, $3) ON CONFLICT (origin, txn_id) DO NOTHING";

/// The 500 a database failure is answered with.
pub(super) fn db_failure(err: &sqlx::Error) -> MatrixError {
    warn!(%err, "the Matrix transaction store failed");
    MatrixError::unknown("Internal server error")
}

/// Waits for the lock that lets one transaction of `origin` run at a time.
///
/// Held until the database transaction `conn` belongs to ends.
pub(super) async fn lock(conn: &mut PgConnection, origin: &str) -> Result<(), MatrixError> {
    sqlx::query(LOCK_SQL)
        .bind(origin)
        .execute(&mut *conn)
        .await
        .map(drop)
        .map_err(|err| db_failure(&err))
}

/// Deletes the answers older than 24 hours.
pub(super) async fn sweep(conn: &mut PgConnection) -> Result<(), MatrixError> {
    sqlx::query(SWEEP_SQL)
        .execute(&mut *conn)
        .await
        .map(drop)
        .map_err(|err| db_failure(&err))
}

/// The answer kept for `(origin, txn_id)`, if it was handled before.
pub(super) async fn find(
    conn: &mut PgConnection,
    origin: &str,
    txn_id: &str,
) -> Result<Option<Value>, MatrixError> {
    sqlx::query_scalar::<_, Value>(FIND_SQL)
        .bind(origin)
        .bind(txn_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|err| db_failure(&err))
}

/// Keeps `response` as the answer of `(origin, txn_id)`.
pub(super) async fn save(
    conn: &mut PgConnection,
    origin: &str,
    txn_id: &str,
    response: &Value,
) -> Result<(), MatrixError> {
    sqlx::query(SAVE_SQL)
        .bind(origin)
        .bind(txn_id)
        .bind(response)
        .execute(&mut *conn)
        .await
        .map(drop)
        .map_err(|err| db_failure(&err))
}
