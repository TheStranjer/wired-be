//! How close each candidate is to what the viewer engages with.
//!
//! [`attach_text`] compares the post's stored vector with the viewer's
//! interest profile of the same model. Turning the similarity into a score is
//! [`score`](super::score)'s job.

use sqlx::PgPool;
use uuid::Uuid;

use super::score::Candidate;
use crate::{
    error::AppResult,
    models::{
        interest_profile,
        status_embedding::{self, EmbeddingKind},
    },
    services::embeddings::vector::dot,
};

/// Sets each candidate's text similarity to the viewer's interest profile, when both have vectors.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn attach_text(
    pool: &PgPool,
    viewer_id: Uuid,
    candidates: &mut [Candidate],
) -> AppResult<()> {
    let Some((model, profile)) =
        interest_profile::get_any(pool, viewer_id, EmbeddingKind::Text).await?
    else {
        return Ok(());
    };
    let ids: Vec<Uuid> = candidates.iter().map(|c| c.status_id).collect();
    let vectors = status_embedding::for_statuses(pool, EmbeddingKind::Text, &model, &ids).await?;
    for candidate in candidates {
        // Both are unit length, so the dot product is the cosine.
        candidate.text_similarity = vectors
            .get(&candidate.status_id)
            .and_then(|vector| dot(&profile, vector))
            .map(f64::from);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::{
        config::TEST_BASE_URL,
        models::{
            interest_profile::InterestProfile,
            status::{NewStatus, insert},
            user::User,
        },
        services::connected::score::Reach,
        test_fixtures::local_user,
    };

    /// The id of a new post by `author`.
    async fn post(pool: &PgPool, author: &User) -> Uuid {
        insert(pool, TEST_BASE_URL, &NewStatus::local(author, "a post"))
            .await
            .expect("the fixture status inserts")
            .id
    }

    /// Stores the text vector of `id` made by `model`.
    async fn embed(pool: &PgPool, model: &str, id: Uuid, vector: &[f32]) {
        let written =
            status_embedding::upsert(pool, EmbeddingKind::Text, model, &[(id, vector.to_vec())])
                .await
                .expect("the vector stores");
        assert_eq!(written, 1, "one vector");
    }

    /// Stores the viewer's text profile made by `model`.
    async fn profile(pool: &PgPool, viewer: &User, model: &str, vector: &[f32]) {
        let row = InterestProfile {
            user_id: viewer.id,
            kind: EmbeddingKind::Text,
            model,
            vector,
            samples: 5,
        };
        interest_profile::upsert(pool, &row)
            .await
            .expect("the profile stores");
    }

    /// A candidate for the post `status_id`, without any signal.
    fn candidate(status_id: Uuid) -> Candidate {
        Candidate {
            status_id,
            author_id: Uuid::from_u128(1),
            posted_at: Utc::now(),
            likes: 0,
            reactions: 0,
            boosts: 0,
            talk: 0,
            peer_boost: 0.0,
            peer_domain: None,
            reach: Reach::Outside,
            author_affinity: 0.0,
            social_proof: 0,
            tag_affinity: 0.0,
            best_tag: None,
            is_new_author: false,
            text_similarity: None,
        }
    }

    /// Whether `actual` is `expected` within the rounding of `f32` vectors.
    fn close(actual: Option<f64>, expected: f64) -> bool {
        actual.is_some_and(|value| (value - expected).abs() < 1e-6)
    }

    #[tokio::test]
    async fn vectors_of_the_profiles_model_give_cosines() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let near = post(&pool, &alice).await;
        let far = post(&pool, &alice).await;
        let bare = post(&pool, &alice).await;
        let other = post(&pool, &alice).await;
        profile(&pool, &alice, "m", &[0.6, 0.8]).await;
        embed(&pool, "m", near, &[0.6, 0.8]).await;
        embed(&pool, "m", far, &[1.0, 0.0]).await;
        embed(&pool, "old", other, &[0.6, 0.8]).await;
        let mut candidates = [near, far, bare, other].map(candidate);

        attach_text(&pool, alice.id, &mut candidates)
            .await
            .expect("the similarities attach");

        let [near_one, far_one, bare_one, other_one] = candidates.map(|c| c.text_similarity);
        assert!(close(near_one, 1.0), "the same direction: {near_one:?}");
        assert!(close(far_one, 0.6), "the cosine: {far_one:?}");
        assert_eq!(bare_one, None, "no vector");
        assert_eq!(other_one, None, "another model's vector is ignored");
    }

    #[tokio::test]
    async fn a_viewer_without_a_profile_changes_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = post(&pool, &alice).await;
        embed(&pool, "m", id, &[1.0, 0.0]).await;
        let mut candidates = [candidate(id)];
        let before = candidates.clone();

        attach_text(&pool, alice.id, &mut candidates)
            .await
            .expect("nothing to attach");

        assert_eq!(candidates, before, "untouched");
    }
}
