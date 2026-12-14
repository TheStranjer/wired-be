//! Tests of the Connected prune's discovery rows.

use uuid::Uuid;

use super::*;
use crate::{test_fixtures::local_user, test_support::app_state};

/// A discovery older than thirty days is dropped, a younger one stays.
#[tokio::test]
async fn old_discoveries_go() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    for (followee, days) in [(&bob, 31_i32), (&carol, 29_i32)] {
        sqlx::query(
            "INSERT INTO connected_discoveries (follower_id, followee_id, followed_at)
             VALUES ($1, $2, now() - make_interval(days => $3))",
        )
        .bind(alice.id)
        .bind(followee.id)
        .bind(days)
        .execute(&pool)
        .await
        .map(drop)
        .expect("the discovery inserts");
    }

    let deleted = prune(&app_state(&pool)).await.expect("the prune runs");

    assert_eq!(deleted, 1, "one discovery is old");
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT followee_id FROM connected_discoveries")
        .fetch_all(&pool)
        .await
        .expect("the discoveries read");
    assert_eq!(left, [carol.id], "only the recent one stays");
}
