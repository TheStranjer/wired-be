//! The `matrix_media_pending` table: media ids reserved and not yet uploaded.
//!
//! `POST /_matrix/media/v1/create` [`reserve`]s an id for a user; the upload
//! to it [`claim`]s the reservation in the transaction that records the file.
//! A reservation is live until `expires_at`; [`get_live`] and [`count_live`]
//! ignore an expired one and [`purge_expired`] deletes them.

use chrono::{DateTime, Utc};
use sqlx::{PgExecutor, PgPool};

use crate::error::AppResult;

/// [`reserve`]: records a reservation.
const RESERVE_SQL: &str = "INSERT INTO matrix_media_pending
     (server_name, media_id, uploader, expires_at)
 VALUES ($1, $2, $3, $4)";

/// [`get_live`]: one reservation that has not expired.
const GET_LIVE_SQL: &str = "SELECT server_name, media_id, uploader, created_at, expires_at
  FROM matrix_media_pending
  WHERE server_name = $1 AND media_id = $2 AND expires_at > now()";

/// [`count_live`]: how many unexpired reservations a user holds.
const COUNT_LIVE_SQL: &str = "SELECT count(*) FROM matrix_media_pending
  WHERE uploader = $1 AND expires_at > now()";

/// [`purge_expired`]: deletes every reservation that has expired.
const PURGE_SQL: &str = "DELETE FROM matrix_media_pending WHERE expires_at <= now()";

/// [`claim`]: deletes one unexpired reservation.
const CLAIM_SQL: &str = "DELETE FROM matrix_media_pending
  WHERE server_name = $1 AND media_id = $2 AND expires_at > now()";

/// One row of `matrix_media_pending`.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct PendingMedia {
    /// The server the reserved `mxc://` URI names.
    pub server_name: String,
    /// The reserved id.
    pub media_id: String,
    /// The Matrix user ID that reserved it.
    pub uploader: String,
    /// When it was reserved.
    pub created_at: DateTime<Utc>,
    /// When the reservation lapses if nothing is uploaded.
    pub expires_at: DateTime<Utc>,
}

/// Records that `uploader` reserved `mxc://{server_name}/{media_id}` until `expires_at`.
///
/// # Errors
///
/// A `(server_name, media_id)` already reserved fails the primary key; any
/// database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn reserve(
    pool: &PgPool,
    server_name: &str,
    media_id: &str,
    uploader: &str,
    expires_at: DateTime<Utc>,
) -> AppResult<()> {
    sqlx::query(RESERVE_SQL)
        .bind(server_name)
        .bind(media_id)
        .bind(uploader)
        .bind(expires_at)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// The reservation of `mxc://{server_name}/{media_id}`, if it has not expired.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get_live(
    pool: &PgPool,
    server_name: &str,
    media_id: &str,
) -> AppResult<Option<PendingMedia>> {
    let row = sqlx::query_as::<_, PendingMedia>(GET_LIVE_SQL)
        .bind(server_name)
        .bind(media_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// How many unexpired reservations `uploader` holds.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn count_live(pool: &PgPool, uploader: &str) -> AppResult<i64> {
    let count = sqlx::query_scalar::<_, i64>(COUNT_LIVE_SQL)
        .bind(uploader)
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Deletes every expired reservation and returns how many there were.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn purge_expired(pool: &PgPool) -> AppResult<u64> {
    let deleted = sqlx::query(PURGE_SQL).execute(pool).await?.rows_affected();
    Ok(deleted)
}

/// Takes the unexpired reservation of `mxc://{server_name}/{media_id}`; whether there was one.
///
/// Run it in the transaction that records the upload, so one reservation
/// takes exactly one upload.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn claim<'e, E>(executor: E, server_name: &str, media_id: &str) -> AppResult<bool>
where
    E: PgExecutor<'e>,
{
    let deleted = sqlx::query(CLAIM_SQL)
        .bind(server_name)
        .bind(media_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(deleted > 0)
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    /// A moment `hours` from now, negative for the past.
    fn in_hours(hours: i64) -> DateTime<Utc> {
        Utc::now() + Duration::hours(hours)
    }

    #[tokio::test]
    async fn a_live_reservation_reads_back_and_is_counted() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        reserve(
            db.pool(),
            "example.org",
            "abc",
            "@a:example.org",
            in_hours(1),
        )
        .await
        .expect("reserve");

        let found = get_live(db.pool(), "example.org", "abc")
            .await
            .expect("get");
        let count = count_live(db.pool(), "@a:example.org")
            .await
            .expect("count");
        let other = count_live(db.pool(), "@b:example.org")
            .await
            .expect("count");

        assert_eq!(
            found.map(|row| row.uploader).as_deref(),
            Some("@a:example.org")
        );
        assert_eq!(count, 1, "the holder has one");
        assert_eq!(other, 0, "another user has none");
    }

    #[tokio::test]
    async fn an_expired_reservation_is_ignored_and_purged() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        reserve(
            db.pool(),
            "example.org",
            "old",
            "@a:example.org",
            in_hours(-1),
        )
        .await
        .expect("reserve");
        reserve(
            db.pool(),
            "example.org",
            "new",
            "@a:example.org",
            in_hours(1),
        )
        .await
        .expect("reserve");

        let old = get_live(db.pool(), "example.org", "old")
            .await
            .expect("get");
        let count = count_live(db.pool(), "@a:example.org")
            .await
            .expect("count");
        let purged = purge_expired(db.pool()).await.expect("purge");
        let kept = get_live(db.pool(), "example.org", "new")
            .await
            .expect("get");

        assert_eq!(old, None, "expired is not live");
        assert_eq!(count, 1, "expired is not counted");
        assert_eq!(purged, 1, "one row removed");
        assert!(kept.is_some(), "the live one stays");
    }

    #[tokio::test]
    async fn a_reservation_is_claimed_once() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        reserve(
            db.pool(),
            "example.org",
            "abc",
            "@a:example.org",
            in_hours(1),
        )
        .await
        .expect("reserve");

        let first = claim(db.pool(), "example.org", "abc").await.expect("claim");
        let second = claim(db.pool(), "example.org", "abc").await.expect("claim");

        assert!(first, "the first claim takes it");
        assert!(!second, "the second finds nothing");
    }

    #[tokio::test]
    async fn an_expired_reservation_cannot_be_claimed() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        reserve(
            db.pool(),
            "example.org",
            "abc",
            "@a:example.org",
            in_hours(-1),
        )
        .await
        .expect("reserve");

        let claimed = claim(db.pool(), "example.org", "abc").await.expect("claim");

        assert!(!claimed, "an expired reservation is gone");
    }

    #[tokio::test]
    async fn reserving_an_id_twice_fails() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        reserve(
            db.pool(),
            "example.org",
            "abc",
            "@a:example.org",
            in_hours(1),
        )
        .await
        .expect("reserve");

        let again = reserve(
            db.pool(),
            "example.org",
            "abc",
            "@b:example.org",
            in_hours(1),
        )
        .await;

        assert!(again.is_err(), "the primary key refuses a duplicate");
    }
}
