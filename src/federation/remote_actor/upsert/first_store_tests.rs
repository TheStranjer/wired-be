//! The count refresh `upsert_remote_user` queues when it stores an actor for
//! the first time, and only then.

use serde_json::{Value, json};
use sqlx::PgPool;

use super::upsert_remote_user;
use crate::{
    federation::{
        remote_actor::{
            parse_actor,
            test_support::{MASTODON, fixture},
        },
        remote_counts::{KIND_REFRESH, unique_key},
    },
    models::user::{NewUser, User, insert},
};

/// The `(args, unique_key)` of every queued count refresh.
async fn queued_refreshes(pool: &PgPool) -> Vec<(Value, Option<String>)> {
    sqlx::query_as::<_, (Value, Option<String>)>(
        "SELECT args, unique_key FROM jobs WHERE kind = $1 ORDER BY inserted_at",
    )
    .bind(KIND_REFRESH)
    .fetch_all(pool)
    .await
    .expect("the job queue reads")
}

/// Stores the Mastodon fixture actor.
async fn store(pool: &PgPool) -> User {
    upsert_remote_user(pool, parse_actor(&fixture(MASTODON)).unwrap())
        .await
        .expect("the fixture actor is stored")
}

#[tokio::test]
async fn storing_a_new_actor_queues_one_count_refresh() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();

    let stored = store(&pool).await;

    assert_eq!(
        queued_refreshes(&pool).await,
        vec![(json!({"user_id": stored.id}), Some(unique_key(stored.id)))],
        "one refresh for the new account, keyed per account"
    );
}

#[tokio::test]
async fn storing_the_same_actor_again_queues_nothing_more() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let first = store(&pool).await;
    let cleared = sqlx::query("DELETE FROM jobs WHERE kind = $1")
        .bind(KIND_REFRESH)
        .execute(&pool)
        .await
        .expect("the queue clears")
        .rows_affected();
    assert_eq!(cleared, 1, "the first store queued its refresh");

    let second = store(&pool).await;

    assert_eq!(second.id, first.id, "the update hit the same row");
    assert!(
        queued_refreshes(&pool).await.is_empty(),
        "an update of a stored actor queues no refresh"
    );
}

#[tokio::test]
async fn a_refused_store_queues_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let _squatter = insert(
        &pool,
        &NewUser::local(
            "alice@mastodon.example",
            "https://other.example/users/alice",
        ),
    )
    .await
    .expect("the local holder inserts");

    let refused = upsert_remote_user(&pool, parse_actor(&fixture(MASTODON)).unwrap()).await;

    assert!(refused.is_err(), "a local holder keeps the handle");
    assert!(
        queued_refreshes(&pool).await.is_empty(),
        "nothing was stored, so nothing is queued"
    );
}
