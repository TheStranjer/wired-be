//! The `viewer_interest_profiles` table: one taste vector per reader and kind.
//!
//! A row is the unit-length weighted mean of the vectors of posts the reader
//! engaged with, built by the
//! [`connected.profiles`](crate::jobs::connected_profiles) job. It names the
//! model its vectors came from, and every read asks for one model.

use sqlx::PgPool;
use uuid::Uuid;

use crate::{error::AppResult, models::status_embedding::EmbeddingKind};

/// [`upsert`]: one row per reader and kind, rewritten in place.
const UPSERT_SQL: &str = "INSERT INTO viewer_interest_profiles
       (user_id, kind, model, vector, samples)
     VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (user_id, kind) DO UPDATE
        SET model = EXCLUDED.model, vector = EXCLUDED.vector,
            samples = EXCLUDED.samples, updated_at = now()";

/// The read behind [`get`].
const GET_SQL: &str = "SELECT vector FROM viewer_interest_profiles
     WHERE user_id = $1 AND kind = $2 AND model = $3";

/// The read behind [`get_any`].
const GET_ANY_SQL: &str = "SELECT model, vector FROM viewer_interest_profiles
     WHERE user_id = $1 AND kind = $2";

/// The write behind [`delete`].
const DELETE_SQL: &str = "DELETE FROM viewer_interest_profiles WHERE user_id = $1 AND kind = $2";

/// The write behind [`delete_for_user`].
const DELETE_FOR_USER_SQL: &str = "DELETE FROM viewer_interest_profiles WHERE user_id = $1";

/// One reader's profile of one kind, as [`upsert`] stores it.
#[derive(Clone, Copy, Debug)]
pub struct InterestProfile<'a> {
    /// The reader.
    pub user_id: Uuid,
    /// The kind of the vectors it was built from.
    pub kind: EmbeddingKind,
    /// The model that made those vectors.
    pub model: &'a str,
    /// The unit-length taste vector.
    pub vector: &'a [f32],
    /// How many engaged posts went into the vector.
    pub samples: i32,
}

/// Stores `profile`, replacing the reader's earlier one of its kind.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError), including for a `user_id`
/// that names no user.
pub async fn upsert(pool: &PgPool, profile: &InterestProfile<'_>) -> AppResult<()> {
    sqlx::query(UPSERT_SQL)
        .bind(profile.user_id)
        .bind(profile.kind.name())
        .bind(profile.model)
        .bind(profile.vector)
        .bind(profile.samples)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// The reader's profile vector of `kind` by `model`.
///
/// `None` when there is none; one made by another model counts as missing.
///
/// # Errors
///
/// Any database failure (connection, decoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn get(
    pool: &PgPool,
    user_id: Uuid,
    kind: EmbeddingKind,
    model: &str,
) -> AppResult<Option<Vec<f32>>> {
    Ok(sqlx::query_scalar::<_, Vec<f32>>(GET_SQL)
        .bind(user_id)
        .bind(kind.name())
        .bind(model)
        .fetch_optional(pool)
        .await?)
}

/// The reader's profile of `kind` by whichever model made it, as (model, vector).
///
/// # Errors
///
/// Any database failure (connection, decoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn get_any(
    pool: &PgPool,
    user_id: Uuid,
    kind: EmbeddingKind,
) -> AppResult<Option<(String, Vec<f32>)>> {
    Ok(sqlx::query_as::<_, (String, Vec<f32>)>(GET_ANY_SQL)
        .bind(user_id)
        .bind(kind.name())
        .fetch_optional(pool)
        .await?)
}

/// Deletes the reader's profile of `kind`, if there is one.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn delete(pool: &PgPool, user_id: Uuid, kind: EmbeddingKind) -> AppResult<()> {
    sqlx::query(DELETE_SQL)
        .bind(user_id)
        .bind(kind.name())
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// Deletes every profile of the reader.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn delete_for_user(pool: &PgPool, user_id: Uuid) -> AppResult<()> {
    sqlx::query(DELETE_FOR_USER_SQL)
        .bind(user_id)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::local_user;

    /// Stores a one-component profile of `kind` for `user_id`, made by `model`.
    async fn store(pool: &PgPool, user_id: Uuid, kind: EmbeddingKind, model: &str) {
        let profile = InterestProfile {
            user_id,
            kind,
            model,
            vector: &[1.0],
            samples: 5,
        };
        upsert(pool, &profile).await.expect("the profile stores");
    }

    /// Whether the reader has a profile of `kind` by `model`.
    async fn has(pool: &PgPool, user_id: Uuid, kind: EmbeddingKind, model: &str) -> bool {
        get(pool, user_id, kind, model)
            .await
            .expect("the profile reads")
            .is_some()
    }

    #[tokio::test]
    async fn a_profile_reads_back_for_its_model_only() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        store(&pool, alice.id, EmbeddingKind::Text, "old").await;
        store(&pool, alice.id, EmbeddingKind::Text, "new").await;

        let read = get(&pool, alice.id, EmbeddingKind::Text, "new")
            .await
            .expect("the profile reads");

        assert_eq!(read, Some(vec![1.0]), "the stored vector");
        assert!(
            !has(&pool, alice.id, EmbeddingKind::Text, "old").await,
            "the upsert replaced the old model's row"
        );
        assert!(
            !has(&pool, alice.id, EmbeddingKind::Image, "new").await,
            "the other kind has none"
        );
    }

    #[tokio::test]
    async fn any_model_reads_back_with_its_name() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        store(&pool, alice.id, EmbeddingKind::Text, "m").await;

        let text = get_any(&pool, alice.id, EmbeddingKind::Text)
            .await
            .expect("the profile reads");
        let image = get_any(&pool, alice.id, EmbeddingKind::Image)
            .await
            .expect("the profile reads");

        assert_eq!(text, Some(("m".to_owned(), vec![1.0])), "model and vector");
        assert_eq!(image, None, "the other kind has none");
    }

    #[tokio::test]
    async fn deletes_take_one_kind_or_every_kind() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        store(&pool, alice.id, EmbeddingKind::Text, "m").await;
        store(&pool, alice.id, EmbeddingKind::Image, "m").await;

        delete(&pool, alice.id, EmbeddingKind::Text)
            .await
            .expect("the text profile goes");

        assert!(
            !has(&pool, alice.id, EmbeddingKind::Text, "m").await,
            "gone"
        );
        assert!(
            has(&pool, alice.id, EmbeddingKind::Image, "m").await,
            "the image profile stays"
        );

        store(&pool, alice.id, EmbeddingKind::Text, "m").await;
        delete_for_user(&pool, alice.id)
            .await
            .expect("the profiles go");

        assert!(
            !has(&pool, alice.id, EmbeddingKind::Text, "m").await,
            "gone"
        );
        assert!(
            !has(&pool, alice.id, EmbeddingKind::Image, "m").await,
            "gone too"
        );
    }
}
