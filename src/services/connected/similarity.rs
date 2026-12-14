//! How close each candidate is to what the viewer engages with.
//!
//! [`attach`] compares the post's stored vector of one kind with the viewer's
//! interest profile of the same kind and model. Turning the similarity into a
//! score is [`score`](super::score)'s job.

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

/// Sets each candidate's similarity of `kind` to the viewer's profile, when both have vectors.
///
/// Only the candidate field of `kind` is written.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn attach(
    pool: &PgPool,
    viewer_id: Uuid,
    kind: EmbeddingKind,
    candidates: &mut [Candidate],
) -> AppResult<()> {
    let Some((model, profile)) = interest_profile::get_any(pool, viewer_id, kind).await? else {
        return Ok(());
    };
    let ids: Vec<Uuid> = candidates.iter().map(|c| c.status_id).collect();
    let vectors = status_embedding::for_statuses(pool, kind, &model, &ids).await?;
    for candidate in candidates {
        // Both are unit length, so the dot product is the cosine.
        let similarity = vectors
            .get(&candidate.status_id)
            .and_then(|vector| dot(&profile, vector))
            .map(f64::from);
        *slot(candidate, kind) = similarity;
    }
    Ok(())
}

/// The field of `candidate` that holds its similarity of `kind`.
const fn slot(candidate: &mut Candidate, kind: EmbeddingKind) -> &mut Option<f64> {
    match kind {
        EmbeddingKind::Text => &mut candidate.text_similarity,
        EmbeddingKind::Image => &mut candidate.image_similarity,
    }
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

    /// Stores the vector of `kind` of `id` made by `model`.
    async fn embed(pool: &PgPool, kind: EmbeddingKind, model: &str, id: Uuid, vector: &[f32]) {
        let written = status_embedding::upsert(pool, kind, model, &[(id, vector.to_vec())])
            .await
            .expect("the vector stores");
        assert_eq!(written, 1, "one vector");
    }

    /// Stores the viewer's profile of `kind` made by `model`.
    async fn profile(
        pool: &PgPool,
        viewer: &User,
        kind: EmbeddingKind,
        model: &str,
        vector: &[f32],
    ) {
        let row = InterestProfile {
            user_id: viewer.id,
            kind,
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
            is_seen: false,
            text_similarity: None,
            image_similarity: None,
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
        let text = EmbeddingKind::Text;
        profile(&pool, &alice, text, "m", &[0.6, 0.8]).await;
        embed(&pool, text, "m", near, &[0.6, 0.8]).await;
        embed(&pool, text, "m", far, &[1.0, 0.0]).await;
        embed(&pool, text, "old", other, &[0.6, 0.8]).await;
        let mut candidates = [near, far, bare, other].map(candidate);

        attach(&pool, alice.id, text, &mut candidates)
            .await
            .expect("the similarities attach");

        let [near_one, far_one, bare_one, other_one] = candidates.map(|c| c.text_similarity);
        assert!(close(near_one, 1.0), "the same direction: {near_one:?}");
        assert!(close(far_one, 0.6), "the cosine: {far_one:?}");
        assert_eq!(bare_one, None, "no vector");
        assert_eq!(other_one, None, "another model's vector is ignored");
    }

    #[tokio::test]
    async fn image_vectors_fill_the_image_similarity_only() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = post(&pool, &alice).await;
        let image = EmbeddingKind::Image;
        profile(&pool, &alice, image, "m", &[0.6, 0.8]).await;
        embed(&pool, image, "m", id, &[1.0, 0.0]).await;
        let mut candidates = [candidate(id)];

        attach(&pool, alice.id, image, &mut candidates)
            .await
            .expect("the similarities attach");

        let [only] = candidates;
        assert!(
            close(only.image_similarity, 0.6),
            "the cosine: {:?}",
            only.image_similarity
        );
        assert_eq!(only.text_similarity, None, "the text field is untouched");
    }

    #[tokio::test]
    async fn a_viewer_without_a_profile_changes_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = post(&pool, &alice).await;
        embed(&pool, EmbeddingKind::Text, "m", id, &[1.0, 0.0]).await;
        let mut candidates = [candidate(id)];
        let before = candidates.clone();

        attach(&pool, alice.id, EmbeddingKind::Text, &mut candidates)
            .await
            .expect("nothing to attach");

        assert_eq!(candidates, before, "untouched");
    }
}
