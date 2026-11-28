//! Two fetches of one actor racing (a search retried while its detached
//! lookup still runs, WBE-912): every upsert succeeds and they converge on
//! one mirror row.

use sqlx::PgPool;
use tokio::task::JoinSet;

use super::upsert_remote_user;
use crate::{
    federation::remote_actor::{
        parse_actor,
        test_support::{MASTODON, fixture},
    },
    models::user::User,
};

/// How many fetches of the one actor race each other.
const RACERS: usize = 6;

/// Stores the fixture actor once, from its own task.
async fn store_once(pool: PgPool) -> Result<User, String> {
    let new = parse_actor(&fixture(MASTODON)).map_err(|err| err.to_string())?;
    upsert_remote_user(&pool, new)
        .await
        .map_err(|err| err.to_string())
}

/// Racing upserts of one `ap_id` all succeed and share one row.
#[tokio::test]
async fn racing_upserts_of_one_actor_converge_on_one_row() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let mut racers = JoinSet::new();
    for _ in 0..RACERS {
        drop(racers.spawn(store_once(pool.clone())));
    }
    let mut ids = Vec::new();
    while let Some(joined) = racers.join_next().await {
        let stored = joined
            .expect("the racer did not panic")
            .expect("the racing upsert did not fail");
        ids.push(stored.id);
    }
    assert_eq!(ids.len(), RACERS, "every racer answered");
    assert!(
        ids.iter().all(|id| Some(id) == ids.first()),
        "every racer got the same row: {ids:?}"
    );
    let rows: (i64,) = sqlx::query_as("SELECT count(*) FROM users")
        .fetch_one(&pool)
        .await
        .expect("the row count reads");
    assert_eq!(rows.0, 1, "one mirror, however many fetches raced");
}
