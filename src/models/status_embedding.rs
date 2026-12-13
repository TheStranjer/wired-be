//! The `status_embeddings` table: one vector per post and kind.
//!
//! A row names the model that made its vector (a fingerprint of the model's
//! files). Vectors from different models are never compared, so every read
//! asks for one model. A row goes when the post's row does.

use std::collections::HashMap;

use sqlx::PgPool;
use uuid::Uuid;

use crate::error::AppResult;

/// [`upsert`]: one row per post and kind, rewritten in place.
const UPSERT_SQL: &str = "INSERT INTO status_embeddings (status_id, kind, model, vector)
     VALUES ($1, $2, $3, $4)
        ON CONFLICT (status_id, kind) DO UPDATE
        SET model = EXCLUDED.model, vector = EXCLUDED.vector, created_at = now()";

/// The read behind [`for_statuses`].
const FOR_STATUSES_SQL: &str = "SELECT status_id, vector FROM status_embeddings
     WHERE kind = $1 AND model = $2 AND status_id = ANY($3)";

/// The write behind [`delete_other_models`].
const DELETE_OTHER_MODELS_SQL: &str =
    "DELETE FROM status_embeddings WHERE kind = $1 AND model <> $2";

/// The read behind [`newest_model_count`].
const NEWEST_MODEL_COUNT_SQL: &str = "SELECT model, count(*) FROM status_embeddings
     WHERE kind = $1
       AND model = (SELECT model FROM status_embeddings WHERE kind = $1
                     ORDER BY created_at DESC LIMIT 1)
     GROUP BY model";

/// Which model family a vector comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbeddingKind {
    /// Made from the post's composed text.
    Text,
    /// Made from the post's media.
    Image,
}

impl EmbeddingKind {
    /// The text the `kind` column stores.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
        }
    }
}

/// Stores `vectors` (status id, vector) of `kind` made by `model`, replacing older rows.
///
/// The whole batch is one transaction, and the answer is the number of rows
/// written.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError); an unknown status id
/// arrives as the foreign-key violation, and nothing of the batch is stored.
pub async fn upsert(
    pool: &PgPool,
    kind: EmbeddingKind,
    model: &str,
    vectors: &[(Uuid, Vec<f32>)],
) -> AppResult<u64> {
    let mut tx = pool.begin().await?;
    let mut written = 0;
    for (status_id, vector) in vectors {
        written += sqlx::query(UPSERT_SQL)
            .bind(status_id)
            .bind(kind.name())
            .bind(model)
            .bind(vector)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    tx.commit().await?;
    Ok(written)
}

/// The vectors of `kind` by `model` for `ids`, keyed by status id.
///
/// Statuses without such a vector are absent from the map.
///
/// # Errors
///
/// Any database failure (connection, decoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn for_statuses(
    pool: &PgPool,
    kind: EmbeddingKind,
    model: &str,
    ids: &[Uuid],
) -> AppResult<HashMap<Uuid, Vec<f32>>> {
    let ids = ids.to_vec();
    let rows = sqlx::query_as::<_, (Uuid, Vec<f32>)>(FOR_STATUSES_SQL)
        .bind(kind.name())
        .bind(model)
        .bind(&ids)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// The model of the newest vector of `kind`, with how many vectors it made.
///
/// `None` when there is no vector of that kind.
///
/// # Errors
///
/// Any database failure (connection, decoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn newest_model_count(
    pool: &PgPool,
    kind: EmbeddingKind,
) -> AppResult<Option<(String, i64)>> {
    Ok(sqlx::query_as::<_, (String, i64)>(NEWEST_MODEL_COUNT_SQL)
        .bind(kind.name())
        .fetch_optional(pool)
        .await?)
}

/// Deletes every row of `kind` made by a model other than `model`.
///
/// The answer is the number of rows deleted.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn delete_other_models(
    pool: &PgPool,
    kind: EmbeddingKind,
    model: &str,
) -> AppResult<u64> {
    let deleted = sqlx::query(DELETE_OTHER_MODELS_SQL)
        .bind(kind.name())
        .bind(model)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::TEST_BASE_URL,
        models::{
            status::{NewStatus, insert},
            user::User,
        },
        test_fixtures::local_user,
    };

    /// The id of a new post by `author`.
    async fn post(pool: &PgPool, author: &User) -> Uuid {
        insert(pool, TEST_BASE_URL, &NewStatus::local(author, "a post"))
            .await
            .expect("the fixture status inserts")
            .id
    }

    /// Stores `vectors` and answers the number of rows written.
    async fn stored(
        pool: &PgPool,
        kind: EmbeddingKind,
        model: &str,
        vectors: &[(Uuid, Vec<f32>)],
    ) -> u64 {
        upsert(pool, kind, model, vectors)
            .await
            .expect("the vectors store")
    }

    /// The vectors of `kind` by `model` for `ids`.
    async fn read(
        pool: &PgPool,
        kind: EmbeddingKind,
        model: &str,
        ids: &[Uuid],
    ) -> HashMap<Uuid, Vec<f32>> {
        for_statuses(pool, kind, model, ids)
            .await
            .expect("the vectors read")
    }

    /// Each kind is stored under its own column text.
    #[test]
    fn kinds_have_their_column_names() {
        assert_eq!(EmbeddingKind::Text.name(), "text", "the text kind");
        assert_eq!(EmbeddingKind::Image.name(), "image", "the image kind");
    }

    /// A stored vector reads back unchanged, for its kind, model and ids only.
    #[tokio::test]
    async fn upsert_then_for_statuses_returns_the_vector_unchanged() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let first = post(&pool, &alice).await;
        let second = post(&pool, &alice).await;
        let vector = vec![0.25, -1.5, 3.0e-7];

        let written = stored(
            &pool,
            EmbeddingKind::Text,
            "m1",
            &[(first, vector.clone()), (second, vec![1.0])],
        )
        .await;

        assert_eq!(written, 2, "one row per vector");
        assert_eq!(
            read(&pool, EmbeddingKind::Text, "m1", &[first]).await,
            HashMap::from([(first, vector)]),
            "only the asked post, with its vector intact"
        );
        assert!(
            read(&pool, EmbeddingKind::Image, "m1", &[first, second])
                .await
                .is_empty(),
            "no image vectors were stored"
        );
        assert!(
            read(&pool, EmbeddingKind::Text, "m2", &[first, second])
                .await
                .is_empty(),
            "another model's vectors are not answered"
        );
        assert!(
            read(&pool, EmbeddingKind::Text, "m1", &[]).await.is_empty(),
            "no ids, no vectors"
        );
    }

    /// A second write for the same post and kind replaces the row.
    #[tokio::test]
    async fn upserting_with_another_model_replaces_the_row() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = post(&pool, &alice).await;
        let first = stored(&pool, EmbeddingKind::Text, "m1", &[(id, vec![1.0])]).await;

        let again = stored(&pool, EmbeddingKind::Text, "m2", &[(id, vec![2.0])]).await;

        assert_eq!((first, again), (1, 1), "each write touches one row");
        assert!(
            read(&pool, EmbeddingKind::Text, "m1", &[id])
                .await
                .is_empty(),
            "the old model's vector is gone"
        );
        assert_eq!(
            read(&pool, EmbeddingKind::Text, "m2", &[id]).await,
            HashMap::from([(id, vec![2.0])]),
            "the new vector is there"
        );
    }

    /// A batch naming an unknown status stores none of its vectors.
    #[tokio::test]
    async fn a_failing_batch_stores_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = post(&pool, &alice).await;

        let outcome = upsert(
            &pool,
            EmbeddingKind::Text,
            "m1",
            &[(id, vec![1.0]), (Uuid::now_v7(), vec![2.0])],
        )
        .await;

        assert!(outcome.is_err(), "the unknown status is refused");
        assert!(
            read(&pool, EmbeddingKind::Text, "m1", &[id])
                .await
                .is_empty(),
            "the whole batch rolled back"
        );
    }

    /// Only other models' rows of the named kind are deleted.
    #[tokio::test]
    async fn delete_other_models_keeps_only_the_named_model() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let old = post(&pool, &alice).await;
        let new = post(&pool, &alice).await;
        let old_rows = stored(&pool, EmbeddingKind::Text, "m1", &[(old, vec![1.0])]).await;
        let new_rows = stored(&pool, EmbeddingKind::Text, "m2", &[(new, vec![2.0])]).await;
        let image_rows = stored(&pool, EmbeddingKind::Image, "m1", &[(old, vec![3.0])]).await;

        let deleted = delete_other_models(&pool, EmbeddingKind::Text, "m2")
            .await
            .expect("the delete runs");

        assert_eq!((old_rows, new_rows, image_rows), (1, 1, 1), "three rows");
        assert_eq!(deleted, 1, "only the old text row goes");
        assert!(
            read(&pool, EmbeddingKind::Text, "m1", &[old])
                .await
                .is_empty(),
            "the old model's text vector is gone"
        );
        assert_eq!(
            read(&pool, EmbeddingKind::Text, "m2", &[new]).await,
            HashMap::from([(new, vec![2.0])]),
            "the named model's stays"
        );
        assert_eq!(
            read(&pool, EmbeddingKind::Image, "m1", &[old]).await,
            HashMap::from([(old, vec![3.0])]),
            "the other kind is left alone"
        );
    }

    /// A hard delete of the post takes its vectors with it.
    #[tokio::test]
    async fn deleting_the_status_removes_its_rows() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = post(&pool, &alice).await;
        let text_rows = stored(&pool, EmbeddingKind::Text, "m1", &[(id, vec![1.0])]).await;
        let image_rows = stored(&pool, EmbeddingKind::Image, "m1", &[(id, vec![2.0])]).await;

        let erased = sqlx::query("DELETE FROM statuses WHERE id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .expect("the delete runs")
            .rows_affected();

        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM status_embeddings")
            .fetch_one(&pool)
            .await
            .expect("the rows count");
        assert_eq!((text_rows, image_rows, erased), (1, 1, 1), "rows and post");
        assert_eq!(remaining, 0, "the cascade left nothing");
    }
}
