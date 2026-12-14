//! The `connected_models` table: every training attempt of the learned
//! Connected ranking.
//!
//! Each nightly run of [`connected.train`](crate::jobs::connected_train) adds
//! one row, with the trained heads when there was enough data to train on. The
//! model in force is the newest activated row of the current feature schema.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{FromRow, PgPool, types::Json};
use tracing::warn;
use uuid::Uuid;

use crate::{
    error::AppResult,
    services::connected::{features::SCHEMA_VERSION, learning::Heads},
};

/// How many attempts are kept.
const KEPT: i64 = 30;

/// The write behind [`insert`].
const INSERT_SQL: &str = "INSERT INTO connected_models
       (id, trained_at, schema_version, examples, positives,
        auc_model, auc_baseline, heads, activated)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)";

/// The read behind [`active`].
const ACTIVE_SQL: &str = "SELECT trained_at, examples, positives,
       auc_model, auc_baseline, activated, heads
  FROM connected_models
 WHERE activated AND schema_version = $1
 ORDER BY trained_at DESC, id DESC
 LIMIT 1";

/// The read behind [`latest`].
const LATEST_SQL: &str = "SELECT trained_at, examples, positives,
       auc_model, auc_baseline, activated
  FROM connected_models
 ORDER BY trained_at DESC, id DESC
 LIMIT 1";

/// [`prune`]: every row but the newest `$1`.
const PRUNE_SQL: &str = "DELETE FROM connected_models WHERE id NOT IN
       (SELECT id FROM connected_models ORDER BY trained_at DESC, id DESC LIMIT $1)";

/// What one training attempt found.
#[derive(Clone, Copy, Debug, PartialEq, FromRow)]
pub struct TrainingRecord {
    /// When the attempt finished.
    pub trained_at: DateTime<Utc>,
    /// The examples there were.
    pub examples: i32,
    /// The examples the reader engaged with.
    pub positives: i32,
    /// The learned model's held-out AUC, `None` when it was not evaluated.
    pub auc_model: Option<f64>,
    /// The hand weights' held-out AUC, `None` when it was not evaluated.
    pub auc_baseline: Option<f64>,
    /// Whether the model may rank.
    pub activated: bool,
}

/// One row of [`ACTIVE_SQL`].
#[derive(Debug, FromRow)]
struct ActiveRow {
    /// What the attempt found.
    #[sqlx(flatten)]
    record: TrainingRecord,
    /// The stored heads.
    heads: Option<Value>,
}

/// Stores one attempt of the current schema, answering its id.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn insert(
    pool: &PgPool,
    record: &TrainingRecord,
    heads: Option<&Heads>,
) -> AppResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(INSERT_SQL)
        .bind(id)
        .bind(record.trained_at)
        .bind(SCHEMA_VERSION)
        .bind(record.examples)
        .bind(record.positives)
        .bind(record.auc_model)
        .bind(record.auc_baseline)
        .bind(heads.map(Json))
        .bind(record.activated)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(id)
}

/// The stored heads as [`Heads`], `None` (with a warning) when unreadable.
fn decoded(heads: Option<Value>) -> Option<Heads> {
    match serde_json::from_value(heads.unwrap_or(Value::Null)) {
        Ok(model) => Some(model),
        Err(error) => {
            warn!(%error, "the activated ranking model is unreadable");
            None
        }
    }
}

/// The model in force: the newest activated one of the current schema.
///
/// A model whose heads cannot be read counts as no model.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn active(pool: &PgPool) -> AppResult<Option<(Heads, TrainingRecord)>> {
    let row = sqlx::query_as::<_, ActiveRow>(ACTIVE_SQL)
        .bind(SCHEMA_VERSION)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(|found| decoded(found.heads).map(|model| (model, found.record))))
}

/// The newest attempt, activated or not.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn latest(pool: &PgPool) -> AppResult<Option<TrainingRecord>> {
    Ok(sqlx::query_as::<_, TrainingRecord>(LATEST_SQL)
        .fetch_optional(pool)
        .await?)
}

/// Deletes all but the newest 30 attempts, answering how many went.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn prune(pool: &PgPool) -> AppResult<u64> {
    Ok(sqlx::query(PRUNE_SQL)
        .bind(KEPT)
        .execute(pool)
        .await?
        .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::connected::{features::FEATURE_COUNT, learning::Head};

    /// Heads that all have the intercept `bias`.
    fn heads(bias: f64) -> Heads {
        let head = Head {
            bias,
            weights: [0.25; FEATURE_COUNT],
        };
        Heads {
            like: head,
            reply: head,
            boost: head,
            show_less: head,
            dwell: head,
        }
    }

    /// An evaluated attempt made `second` seconds into the fixture's time.
    fn record(second: i64, activated: bool) -> TrainingRecord {
        TrainingRecord {
            trained_at: DateTime::from_timestamp(1_800_000_000 + second, 0).expect("a valid time"),
            examples: 2500,
            positives: 60,
            auc_model: Some(0.75),
            auc_baseline: Some(0.5),
            activated,
        }
    }

    /// Stores `attempt` with `heads`.
    async fn store(pool: &PgPool, attempt: &TrainingRecord, heads: Option<&Heads>) -> Uuid {
        insert(pool, attempt, heads)
            .await
            .expect("the attempt stores")
    }

    /// Nothing stored answers no model and no attempt.
    #[tokio::test]
    async fn an_empty_table_has_no_model() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();

        assert_eq!(active(&pool).await.expect("read"), None, "no model");
        assert_eq!(latest(&pool).await.expect("read"), None, "no attempt");
    }

    /// An activated model reads back with its record.
    #[tokio::test]
    async fn an_activated_model_round_trips() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let attempt = record(0, true);
        let id = store(&pool, &attempt, Some(&heads(1.5))).await;

        assert_eq!(id.get_version_num(), 7, "a UUIDv7");
        assert_eq!(
            active(&pool).await.expect("read"),
            Some((heads(1.5), attempt))
        );
        assert_eq!(latest(&pool).await.expect("read"), Some(attempt));
    }

    /// A newer inactive attempt is the latest but does not hide the model.
    #[tokio::test]
    async fn a_newer_inactive_attempt_does_not_hide_the_model() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let older = record(0, true);
        let newer = TrainingRecord {
            auc_model: None,
            auc_baseline: None,
            ..record(1, false)
        };
        let _older = store(&pool, &older, Some(&heads(1.0))).await;
        let _newer = store(&pool, &newer, None).await;

        assert_eq!(
            active(&pool).await.expect("read"),
            Some((heads(1.0), older))
        );
        assert_eq!(latest(&pool).await.expect("read"), Some(newer));
    }

    /// A model of another feature schema is not used.
    #[tokio::test]
    async fn another_schemas_model_is_ignored() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let id = store(&pool, &record(0, true), Some(&heads(1.0))).await;
        let changed = sqlx::query("UPDATE connected_models SET schema_version = 0 WHERE id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .expect("the version changes")
            .rows_affected();
        assert_eq!(changed, 1, "one row of another schema");

        assert_eq!(active(&pool).await.expect("read"), None);
    }

    /// Heads that are missing or not heads count as no model.
    #[tokio::test]
    async fn unreadable_heads_are_no_model() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let _bare = store(&pool, &record(0, true), None).await;
        assert_eq!(active(&pool).await.expect("read"), None, "no heads");

        let id = store(&pool, &record(1, true), Some(&heads(1.0))).await;
        let changed =
            sqlx::query("UPDATE connected_models SET heads = '{\"like\": 1}'::jsonb WHERE id = $1")
                .bind(id)
                .execute(&pool)
                .await
                .expect("the heads change")
                .rows_affected();
        assert_eq!(changed, 1, "one row spoiled");

        assert_eq!(active(&pool).await.expect("read"), None, "not heads");
    }

    /// Pruning keeps the newest thirty attempts.
    #[tokio::test]
    async fn prune_keeps_the_newest_thirty() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        for second in 0..32 {
            let _id = store(&pool, &record(second, false), None).await;
        }

        let pruned = prune(&pool).await.expect("the prune runs");

        assert_eq!(pruned, 2, "the two oldest");
        let (kept, oldest): (i64, DateTime<Utc>) =
            sqlx::query_as("SELECT count(*), min(trained_at) FROM connected_models")
                .fetch_one(&pool)
                .await
                .expect("the rows count");
        assert_eq!(kept, 30, "thirty stay");
        assert_eq!(oldest, record(2, false).trained_at, "the newest ones");
    }
}
