//! The `matrix_register_nonces` table: the single-use nonces of shared-secret registration.

use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;

use crate::{error::AppResult, util::token::random_hex};

/// How long a nonce is accepted after it was issued.
pub const NONCE_LIFETIME: Duration = Duration::seconds(60);

/// The random bytes behind a nonce.
const NONCE_BYTES: usize = 16;

/// Issues a nonce that is good for [`NONCE_LIFETIME`] from `now`.
///
/// Nonces already expired at `now` are deleted on the way, so the table does
/// not grow without a job to clean it.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(super) async fn issue(pool: &PgPool, now: DateTime<Utc>) -> AppResult<String> {
    let purged = sqlx::query("DELETE FROM matrix_register_nonces WHERE expires_at <= $1")
        .bind(now)
        .execute(pool)
        .await?
        .rows_affected();
    tracing::debug!(purged, "purged expired registration nonces");
    let nonce = random_hex(NONCE_BYTES);
    sqlx::query("INSERT INTO matrix_register_nonces (nonce, expires_at) VALUES ($1, $2)")
        .bind(&nonce)
        .bind(now + NONCE_LIFETIME)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(nonce)
}

/// Uses `nonce` up and says whether it was good at `now`.
///
/// A nonce works once: whether the request that used it goes on to succeed or
/// not, asking again with it is `false`. So is an unknown or expired one.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(super) async fn consume(pool: &PgPool, nonce: &str, now: DateTime<Utc>) -> AppResult<bool> {
    let removed =
        sqlx::query("DELETE FROM matrix_register_nonces WHERE nonce = $1 AND expires_at > $2")
            .bind(nonce)
            .bind(now)
            .execute(pool)
            .await?
            .rows_affected();
    Ok(removed > 0)
}
