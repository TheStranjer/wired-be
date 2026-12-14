//! The sweep's Connected half: what Connected learned about the account.
//!
//! The user row outlives a deletion, so no cascade removes these rows.

use uuid::Uuid;

use super::super::PASS_JOB;
use crate::{
    jobs::{JobError, retry},
    models::{connected_discovery, connected_served, interest_profile},
    state::AppState,
};

/// Deletes `user_id`'s Connected interest profiles, discoveries and served log.
///
/// # Errors
///
/// [`JobError::Retry`] on any database failure.
pub(super) async fn clear(state: &AppState, user_id: Uuid) -> Result<(), JobError> {
    interest_profile::delete_for_user(&state.db, user_id)
        .await
        .map_err(|err| retry(PASS_JOB, &err))?;
    connected_discovery::delete_for_user(&state.db, user_id)
        .await
        .map(drop)
        .map_err(|err| retry(PASS_JOB, &err))?;
    connected_served::delete_for_user(&state.db, user_id)
        .await
        .map(drop)
        .map_err(|err| retry(PASS_JOB, &err))
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{count_where, local_user, post, run};
    use crate::test_support::app_state;

    /// The sweep drops the account's Connected interest profiles.
    #[tokio::test]
    async fn the_handler_deletes_the_interest_profile() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let profiled = sqlx::query(
            "INSERT INTO viewer_interest_profiles (user_id, kind, model, vector, samples)
             VALUES ($1, 'text', 'model', ARRAY[1]::real[], 5)",
        )
        .bind(alice.id)
        .execute(&pool)
        .await
        .expect("the profile stores")
        .rows_affected();
        assert_eq!(profiled, 1, "alice has a profile");

        run(&app_state(&pool), alice.id)
            .await
            .expect("the delete job runs");

        let left = count_where(&pool, "viewer_interest_profiles", "user_id", alice.id).await;
        assert_eq!(left, 0, "the profile is gone");
    }

    /// The sweep drops the discoveries naming the account on either side.
    #[tokio::test]
    async fn the_handler_deletes_the_discoveries() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        for (from, to) in [(&alice, &bob), (&bob, &alice)] {
            let stored = sqlx::query(
                "INSERT INTO connected_discoveries (follower_id, followee_id) VALUES ($1, $2)",
            )
            .bind(from.id)
            .bind(to.id)
            .execute(&pool)
            .await
            .expect("the row stores")
            .rows_affected();
            assert_eq!(stored, 1, "one row each way");
        }

        run(&app_state(&pool), alice.id)
            .await
            .expect("the delete job runs");

        let alices = count_where(&pool, "connected_discoveries", "follower_id", alice.id).await;
        let bobs = count_where(&pool, "connected_discoveries", "follower_id", bob.id).await;
        assert_eq!((alices, bobs), (0, 0), "both rows name alice");
    }

    /// The sweep drops what was logged as served to the account, and only that.
    #[tokio::test]
    async fn the_handler_deletes_the_served_log() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let shown = post(&pool, &bob, "bob posts").await;
        for reader in [&alice, &bob] {
            let logged = sqlx::query(
                "INSERT INTO connected_served
                     (user_id, status_id, schema_version, features, score, exploration)
                 VALUES ($1, $2, 1, '{0}', 0, false)",
            )
            .bind(reader.id)
            .bind(shown.id)
            .execute(&pool)
            .await
            .expect("the row stores")
            .rows_affected();
            assert_eq!(logged, 1, "one row each");
        }

        run(&app_state(&pool), alice.id)
            .await
            .expect("the delete job runs");

        let alices = count_where(&pool, "connected_served", "user_id", alice.id).await;
        let bobs = count_where(&pool, "connected_served", "user_id", bob.id).await;
        assert_eq!((alices, bobs), (0, 1), "only alice's rows go");
    }
}
