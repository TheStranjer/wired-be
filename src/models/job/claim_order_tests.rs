//! Tests of the order [`claim_next`] hands jobs out in.

use chrono::TimeDelta;

use super::*;

/// Inserts a job on `queue` with a chosen `id` and `run_at`.
async fn insert_with_id(pool: &PgPool, id: Uuid, queue: &str, run_at: DateTime<Utc>) {
    let inserted = sqlx::query(INSERT_JOB_SQL)
        .bind(id)
        .bind(queue)
        .bind("ordered")
        .bind(serde_json::json!({}))
        .bind(Some(run_at))
        .bind(None::<i32>)
        .bind(None::<&str>)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(inserted.rows_affected(), 1, "the job row is there");
}

/// Jobs due at the same instant are claimed in id order, whichever was
/// inserted first.
#[tokio::test]
async fn jobs_sharing_a_run_at_are_claimed_in_id_order() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let at = Utc::now() - TimeDelta::minutes(1);
    let low = Uuid::from_u128(1);
    let high = Uuid::from_u128(2);
    insert_with_id(&pool, high, "tie", at).await;
    insert_with_id(&pool, low, "tie", at).await;

    let first = claim_next(&pool, &["tie"])
        .await
        .unwrap()
        .expect("a due job is claimable");
    let second = claim_next(&pool, &["tie"])
        .await
        .unwrap()
        .expect("the other job is claimable");

    assert_eq!(first.id, low, "the lower id goes first on a tie");
    assert_eq!(second.id, high, "and the higher id second");
}

/// `run_at` still outranks the id: an earlier job with a higher id goes
/// first.
#[tokio::test]
async fn an_earlier_run_at_beats_a_lower_id() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let now = Utc::now();
    let early = Uuid::from_u128(9);
    let late = Uuid::from_u128(1);
    insert_with_id(&pool, late, "run_at", now - TimeDelta::minutes(1)).await;
    insert_with_id(&pool, early, "run_at", now - TimeDelta::minutes(2)).await;

    let first = claim_next(&pool, &["run_at"])
        .await
        .unwrap()
        .expect("a due job is claimable");

    assert_eq!(first.id, early, "run_at is the primary order");
}
