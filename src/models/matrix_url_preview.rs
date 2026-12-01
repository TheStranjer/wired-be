//! The `matrix_url_preview` table: cached answers of the Matrix URL preview endpoint.
//!
//! A preview is keyed by the page URL and the hour-long bucket of the
//! request's `ts`. [`get_fresh`] reads one fetched after a cutoff, [`store`]
//! writes or replaces one and [`purge_before`] deletes the old ones.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgExecutor;

use crate::error::AppResult;

/// [`get_fresh`]: one preview fetched at or after a cutoff.
const GET_FRESH_SQL: &str = "SELECT preview FROM matrix_url_preview
  WHERE url = $1 AND ts_bucket = $2 AND fetched_at >= $3";

/// [`store`]: writes a preview, replacing the one of the same URL and bucket.
const STORE_SQL: &str = "INSERT INTO matrix_url_preview (url, ts_bucket, preview, fetched_at)
 VALUES ($1, $2, $3, now())
 ON CONFLICT (url, ts_bucket)
 DO UPDATE SET preview = EXCLUDED.preview, fetched_at = EXCLUDED.fetched_at";

/// [`purge_before`]: deletes the previews fetched before a cutoff.
const PURGE_SQL: &str = "DELETE FROM matrix_url_preview WHERE fetched_at < $1";

/// The preview of `url` for `ts_bucket`, if it was fetched at or after `cutoff`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get_fresh<'e, E>(
    executor: E,
    url: &str,
    ts_bucket: i64,
    cutoff: DateTime<Utc>,
) -> AppResult<Option<Value>>
where
    E: PgExecutor<'e>,
{
    let row = sqlx::query_scalar::<_, Value>(GET_FRESH_SQL)
        .bind(url)
        .bind(ts_bucket)
        .bind(cutoff)
        .fetch_optional(executor)
        .await?;
    Ok(row)
}

/// Records `preview` as the answer for `url` and `ts_bucket`, fetched now.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn store<'e, E>(executor: E, url: &str, ts_bucket: i64, preview: &Value) -> AppResult<()>
where
    E: PgExecutor<'e>,
{
    sqlx::query(STORE_SQL)
        .bind(url)
        .bind(ts_bucket)
        .bind(preview)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Deletes every preview fetched before `cutoff` and returns how many there were.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn purge_before<'e, E>(executor: E, cutoff: DateTime<Utc>) -> AppResult<u64>
where
    E: PgExecutor<'e>,
{
    let deleted = sqlx::query(PURGE_SQL)
        .bind(cutoff)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use serde_json::json;

    use super::*;

    /// A stored preview is read back while fresh, and a stale cutoff hides it.
    #[tokio::test]
    async fn a_stored_preview_is_fresh_until_the_cutoff() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let preview = json!({"og:title": "T"});
        store(db.pool(), "https://a.example/", 7, &preview)
            .await
            .expect("stored");

        let fresh = get_fresh(
            db.pool(),
            "https://a.example/",
            7,
            Utc::now() - Duration::hours(1),
        )
        .await
        .expect("read");
        let stale = get_fresh(
            db.pool(),
            "https://a.example/",
            7,
            Utc::now() + Duration::hours(1),
        )
        .await
        .expect("read");
        let other_bucket = get_fresh(
            db.pool(),
            "https://a.example/",
            8,
            Utc::now() - Duration::hours(1),
        )
        .await
        .expect("read");

        assert_eq!(fresh, Some(preview), "fresh");
        assert_eq!(stale, None, "older than the cutoff");
        assert_eq!(other_bucket, None, "another bucket is another preview");
    }

    /// Storing again replaces the preview of the same URL and bucket.
    #[tokio::test]
    async fn storing_again_replaces_the_preview() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        store(db.pool(), "https://b.example/", 1, &json!({"v": 1}))
            .await
            .expect("first");
        store(db.pool(), "https://b.example/", 1, &json!({"v": 2}))
            .await
            .expect("second");

        let read = get_fresh(
            db.pool(),
            "https://b.example/",
            1,
            Utc::now() - Duration::hours(1),
        )
        .await
        .expect("read");

        assert_eq!(read, Some(json!({"v": 2})), "the second write won");
    }

    /// `purge_before` deletes the rows older than the cutoff only.
    #[tokio::test]
    async fn purge_deletes_only_old_previews() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        store(db.pool(), "https://c.example/", 1, &json!({}))
            .await
            .expect("stored");

        let none = purge_before(db.pool(), Utc::now() - Duration::days(1))
            .await
            .expect("purge");
        let all = purge_before(db.pool(), Utc::now() + Duration::days(1))
            .await
            .expect("purge");

        assert_eq!(none, 0, "nothing is that old");
        assert_eq!(all, 1, "the row is older than a future cutoff");
    }
}
