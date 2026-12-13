//! The `embedding_runs` table: the last run of each embedding job.
//!
//! One row per kind, rewritten by every run that did or tried something, for
//! the admin status page.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};

use crate::error::AppResult;

/// The write behind [`record`].
const RECORD_SQL: &str = "INSERT INTO embedding_runs
       (kind, ran_at, embedded, millis, peak_rss_kb, error)
     VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (kind) DO UPDATE
        SET ran_at = EXCLUDED.ran_at, embedded = EXCLUDED.embedded,
            millis = EXCLUDED.millis, peak_rss_kb = EXCLUDED.peak_rss_kb,
            error = EXCLUDED.error";

/// The read behind [`get`].
const GET_SQL: &str = "SELECT * FROM embedding_runs WHERE kind = $1";

/// One row of `embedding_runs`.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct EmbeddingRun {
    /// Which job ran: `"text"` or `"image"`.
    pub kind: String,
    /// When the run finished.
    pub ran_at: DateTime<Utc>,
    /// The vectors the run stored.
    pub embedded: i32,
    /// How long the run took, in milliseconds.
    pub millis: i64,
    /// Peak resident memory of the process so far, in KiB, when known.
    pub peak_rss_kb: Option<i64>,
    /// Why the run failed, `None` when it did not.
    pub error: Option<String>,
}

/// Stores `run` as the last run of its kind.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn record(pool: &PgPool, run: &EmbeddingRun) -> AppResult<()> {
    sqlx::query(RECORD_SQL)
        .bind(&run.kind)
        .bind(run.ran_at)
        .bind(run.embedded)
        .bind(run.millis)
        .bind(run.peak_rss_kb)
        .bind(&run.error)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// The last run of `kind`, `None` when it never ran.
///
/// # Errors
///
/// Any database failure (connection, decoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn get(pool: &PgPool, kind: &str) -> AppResult<Option<EmbeddingRun>> {
    Ok(sqlx::query_as::<_, EmbeddingRun>(GET_SQL)
        .bind(kind)
        .fetch_optional(pool)
        .await?)
}

#[cfg(test)]
mod tests {
    use chrono::SubsecRound as _;

    use super::*;

    /// A run of `kind` that stored `embedded` vectors, at database precision.
    fn run(kind: &str, embedded: i32) -> EmbeddingRun {
        EmbeddingRun {
            kind: kind.to_owned(),
            ran_at: Utc::now().trunc_subsecs(6),
            embedded,
            millis: 12,
            peak_rss_kb: Some(2048),
            error: None,
        }
    }

    /// Each kind keeps its own last run, and a later one replaces it.
    #[tokio::test]
    async fn record_replaces_the_row_of_its_kind() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        assert_eq!(get(&pool, "text").await.expect("read"), None, "never ran");

        let image = run("image", 7);
        record(&pool, &image).await.expect("the image run stores");
        record(&pool, &run("text", 3))
            .await
            .expect("the first run stores");
        let failed = EmbeddingRun {
            peak_rss_kb: None,
            error: Some("no model".to_owned()),
            ..run("text", 0)
        };
        record(&pool, &failed).await.expect("the second run stores");

        assert_eq!(
            get(&pool, "text").await.expect("read"),
            Some(failed),
            "the last text run"
        );
        assert_eq!(
            get(&pool, "image").await.expect("read"),
            Some(image),
            "the other kind is left alone"
        );
    }
}
