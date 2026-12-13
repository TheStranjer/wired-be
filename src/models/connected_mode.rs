//! The Connected mode as SQL sees it, for writes that must stop in off mode.

use sqlx::PgConnection;

use crate::error::AppResult;

/// Whether the stored Connected mode lets ranking run (anything but `off`).
const IS_ON_SQL: &str = "SELECT coalesce(
    (SELECT value->>'mode' FROM config_entries
      WHERE group_name = ':wired' AND key = ':connected'),
    'passive') <> 'off'";

/// Whether the Connected feed is on, read in the caller's connection.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn is_on(conn: &mut PgConnection) -> AppResult<bool> {
    Ok(sqlx::query_scalar::<_, bool>(IS_ON_SQL)
        .fetch_one(conn)
        .await?)
}

/// Stores `mode` as the `:wired` `:connected` mode, for tests of the guarded writes.
///
/// # Panics
///
/// Panics if the insert fails, as a fixture's failure fails its test.
#[cfg(test)]
pub async fn store_mode(pool: &sqlx::PgPool, mode: &str) {
    sqlx::query(
        "INSERT INTO config_entries (group_name, key, value)
         VALUES (':wired', ':connected', jsonb_build_object('mode', $1::text))",
    )
    .bind(mode)
    .execute(pool)
    .await
    .map(drop)
    .expect("the mode stores");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What [`is_on`] answers once `mode`, if any, is stored.
    async fn answer(mode: Option<&str>) -> bool {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        if let Some(mode) = mode {
            store_mode(&pool, mode).await;
        }
        let mut conn = pool.acquire().await.expect("a connection");
        is_on(&mut conn).await.expect("read")
    }

    /// An empty store means passive, which is on.
    #[tokio::test]
    async fn no_row_is_on() {
        assert!(answer(None).await);
    }

    /// Passive and crawl are on.
    #[tokio::test]
    async fn passive_and_crawl_are_on() {
        for mode in ["passive", "crawl"] {
            assert!(answer(Some(mode)).await, "{mode}");
        }
    }

    /// Only off is off.
    #[tokio::test]
    async fn off_is_off() {
        assert!(!answer(Some("off")).await);
    }
}
