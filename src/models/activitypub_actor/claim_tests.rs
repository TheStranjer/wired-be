//! Tests of the outbox backfill claim.

use super::*;
use crate::test_fixtures::{remote_user, write_actor};

/// The outbox the claim fixtures store.
const OUTBOX: &str = "https://remote.example/users/far/outbox";

/// A remote account whose row names `outbox`.
async fn account_with_outbox(pool: &sqlx::PgPool, outbox: Option<&str>) -> Uuid {
    let user = remote_user(pool, "far").await;
    let write = ActivityPubActorWrite {
        outbox: outbox.map(str::to_owned),
        ..ActivityPubActorWrite::bare(user.id)
    };
    let _row = write_actor(pool, &write).await;
    user.id
}

#[tokio::test]
async fn the_claim_returns_the_outbox_once_per_cooldown() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let user_id = account_with_outbox(&pool, Some(OUTBOX)).await;
    let now = Utc::now();

    let first = claim_outbox_backfill(&pool, user_id, now, OUTBOX_BACKFILL_COOLDOWN)
        .await
        .expect("the claim runs");
    assert_eq!(first.as_deref(), Some(OUTBOX), "the first claim wins");

    let within = claim_outbox_backfill(
        &pool,
        user_id,
        now + Duration::hours(23),
        OUTBOX_BACKFILL_COOLDOWN,
    )
    .await
    .expect("the claim runs");
    assert_eq!(within, None, "a claim inside the cooldown is refused");

    let after = claim_outbox_backfill(
        &pool,
        user_id,
        now + Duration::hours(25),
        OUTBOX_BACKFILL_COOLDOWN,
    )
    .await
    .expect("the claim runs");
    assert_eq!(
        after.as_deref(),
        Some(OUTBOX),
        "past the cooldown it wins again"
    );
}

#[tokio::test]
async fn an_account_without_an_outbox_or_a_row_is_never_claimed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let no_outbox = account_with_outbox(&pool, None).await;
    let no_row = Uuid::now_v7();

    for user_id in [no_outbox, no_row] {
        let claimed = claim_outbox_backfill(&pool, user_id, Utc::now(), OUTBOX_BACKFILL_COOLDOWN)
            .await
            .expect("the claim runs");
        assert_eq!(claimed, None, "nothing to claim for {user_id}");
    }
}

#[tokio::test]
async fn an_upsert_keeps_the_claim_stamp() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let user_id = account_with_outbox(&pool, Some(OUTBOX)).await;
    let now = Utc::now();
    let _first = claim_outbox_backfill(&pool, user_id, now, OUTBOX_BACKFILL_COOLDOWN)
        .await
        .expect("the claim runs");
    let write = ActivityPubActorWrite {
        outbox: Some(OUTBOX.to_owned()),
        ..ActivityPubActorWrite::bare(user_id)
    };
    let _row = upsert(&pool, &write)
        .await
        .expect("the actor refresh writes");

    let again = claim_outbox_backfill(&pool, user_id, now, OUTBOX_BACKFILL_COOLDOWN)
        .await
        .expect("the claim runs");

    assert_eq!(again, None, "an actor refresh does not reset the cooldown");
}
