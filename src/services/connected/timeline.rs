//! The stored ranking a Connected feed is paged from.
//!
//! Ranking moves every few seconds, so paging a live ranking would repeat and
//! skip posts. [`build`] ranks once and stores the ordered ids and their
//! reasons under a token; [`load`] reads them back for
//! [`SNAPSHOT_TTL_MINUTES`].

use chrono::Utc;
use sqlx::PgPool;
use tracing::debug;
use uuid::Uuid;

use super::{
    candidates,
    score::{self, Ranked},
};
use crate::{
    entities::status::Reason,
    error::{AppError, AppResult},
    models::{connected_weights, user::User},
    state::AppState,
    util::id::new_id,
};

/// Most posts one snapshot ranks.
pub const SNAPSHOT_SIZE: usize = 200;
/// How long a snapshot stays readable, in minutes.
pub const SNAPSHOT_TTL_MINUTES: i64 = 15;

/// Stores one ranking.
const INSERT_SQL: &str = "INSERT INTO connected_snapshots (token, user_id, status_ids, reasons) \
     VALUES ($1, $2, $3, $4)";

/// Reads a ranking its owner `$2` made less than `$3` minutes ago.
const SELECT_SQL: &str = "SELECT status_ids, reasons FROM connected_snapshots \
     WHERE token = $1 AND user_id = $2 AND created_at > now() - make_interval(mins => $3::int)";

/// One stored ranking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// The name the pages of this ranking are asked for by.
    pub token: Uuid,
    /// The posts in feed order, each with its reasons.
    pub ranked: Vec<Ranked>,
}

/// Ranks `viewer`'s feed now and stores it under a new token.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`], reasons that do not
/// encode as [`AppError::Internal`].
pub async fn build(state: &AppState, viewer: &User) -> AppResult<Snapshot> {
    let weights = connected_weights::get(&state.db, viewer.id).await?;
    let gathered = candidates::load(&state.db, viewer).await?;
    let ranked = score::rank(&gathered, &weights, Utc::now(), SNAPSHOT_SIZE);
    let token = new_id();
    let status_ids: Vec<Uuid> = ranked.iter().map(|post| post.status_id).collect();
    let reasons: Vec<&[Reason]> = ranked.iter().map(|post| post.reasons.as_slice()).collect();
    let encoded =
        serde_json::to_value(reasons).map_err(|err| AppError::Internal(err.to_string()))?;
    sqlx::query(INSERT_SQL)
        .bind(token)
        .bind(viewer.id)
        .bind(&status_ids)
        .bind(encoded)
        .execute(&state.db)
        .await
        .map(drop)?;
    debug!(
        viewer = %viewer.id,
        candidates = gathered.len(),
        placed = ranked.len(),
        "snapshot built"
    );
    Ok(Snapshot { token, ranked })
}

/// The live snapshot `token` of `viewer`, or `None` when unknown, foreign or expired.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`], stored reasons that
/// do not decode as [`AppError::Internal`].
pub async fn load(pool: &PgPool, viewer_id: Uuid, token: Uuid) -> AppResult<Option<Snapshot>> {
    let row: Option<(Vec<Uuid>, serde_json::Value)> = sqlx::query_as(SELECT_SQL)
        .bind(token)
        .bind(viewer_id)
        .bind(SNAPSHOT_TTL_MINUTES)
        .fetch_optional(pool)
        .await?;
    let Some((status_ids, encoded)) = row else {
        debug!(viewer = %viewer_id, "snapshot expired");
        return Ok(None);
    };
    let decoded: Vec<Vec<Reason>> = serde_json::from_value(encoded)
        .map_err(|err| AppError::Internal(format!("snapshot reasons do not decode: {err}")))?;
    let ranked = status_ids
        .into_iter()
        .zip(decoded)
        .map(|(status_id, reasons)| Ranked { status_id, reasons })
        .collect();
    Ok(Some(Snapshot { token, ranked }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::TEST_BASE_URL,
        models::{
            favourite::favourite,
            follow::follow,
            status::{NewStatus, insert},
        },
        test_fixtures::local_user,
        test_support::app_state,
    };

    /// A public post of `text` by `author`, answering its id.
    async fn post(pool: &PgPool, author: &User, text: &str) -> Uuid {
        insert(pool, TEST_BASE_URL, &NewStatus::local(author, text))
            .await
            .expect("the fixture status inserts")
            .id
    }

    /// The stored ranking reads back in order, each post with its reasons.
    #[tokio::test]
    async fn build_stores_ids_and_reasons_in_order() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let carol = local_user(&pool, "carol").await;
        follow(&pool, TEST_BASE_URL, &alice, &bob)
            .await
            .map(drop)
            .expect("the follow stores");
        let followed = post(&pool, &bob, "from bob").await;
        let stranger = post(&pool, &carol, "from carol").await;
        favourite(&pool, TEST_BASE_URL, carol.id, followed)
            .await
            .map(drop)
            .expect("the favourite stores");

        let built = build(&app_state(&pool), &alice)
            .await
            .expect("the snapshot builds");

        let order: Vec<Uuid> = built.ranked.iter().map(|placed| placed.status_id).collect();
        assert_eq!(order, vec![followed, stranger], "the engaged post leads");
        assert_eq!(
            built
                .ranked
                .first()
                .and_then(|placed| placed.reasons.first()),
            Some(&Reason::Followed),
            "the followed author's post says so first"
        );
        let loaded = load(&pool, alice.id, built.token)
            .await
            .expect("the snapshot loads");
        assert_eq!(loaded, Some(built), "the row holds what was ranked");
    }

    /// What `viewer` reads under `token`.
    async fn read(pool: &PgPool, viewer: &User, token: Uuid) -> Option<Snapshot> {
        load(pool, viewer.id, token)
            .await
            .expect("the snapshot reads")
    }

    /// An old, foreign or unknown token names no snapshot.
    #[tokio::test]
    async fn load_answers_none_when_expired() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let built = build(&app_state(&pool), &alice)
            .await
            .expect("the snapshot builds");

        assert!(
            read(&pool, &alice, built.token).await.is_some(),
            "while fresh"
        );
        assert_eq!(read(&pool, &bob, built.token).await, None, "another user");
        assert_eq!(
            read(&pool, &alice, new_id()).await,
            None,
            "an unknown token"
        );

        sqlx::query("UPDATE connected_snapshots SET created_at = now() - interval '16 minutes'")
            .execute(&pool)
            .await
            .map(drop)
            .expect("the row back-dates");
        assert_eq!(
            read(&pool, &alice, built.token).await,
            None,
            "after the TTL"
        );
    }

    /// Stored reasons of another shape are a server error, not an empty feed.
    #[tokio::test]
    async fn load_fails_on_undecodable_reasons() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let built = build(&app_state(&pool), &alice)
            .await
            .expect("the snapshot builds");
        sqlx::query("UPDATE connected_snapshots SET reasons = '{}'::jsonb")
            .execute(&pool)
            .await
            .map(drop)
            .expect("the row changes");

        let outcome = load(&pool, alice.id, built.token).await;

        assert!(
            matches!(outcome, Err(AppError::Internal(_))),
            "an internal error"
        );
    }
}
