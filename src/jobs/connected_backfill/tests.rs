//! Tests of the backfill: what it ranks, where it resumes and how it yields.

use sqlx::PgPool;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    jobs::{JobError, QUEUE_DEFAULT},
    models::{
        connected_mode::store_mode,
        job::enqueue_batch,
        status::{self, NewStatus, Visibility},
        user::User,
    },
    test_fixtures::local_user,
    test_support::{app_state, broken_state},
};

/// Stores `new` and back-dates it by `age_hours`.
async fn aged(pool: &PgPool, new: &NewStatus, age_hours: i32) -> Uuid {
    let row = status::insert(pool, TEST_BASE_URL, new)
        .await
        .expect("the fixture status inserts");
    let changed = sqlx::query(
        "UPDATE statuses SET inserted_at = now() - make_interval(hours => $2) WHERE id = $1",
    )
    .bind(row.id)
    .bind(age_hours)
    .execute(pool)
    .await
    .expect("the status back-dates")
    .rows_affected();
    assert_eq!(changed, 1, "one status is back-dated");
    row.id
}

/// A public original post by `author`, `age_hours` old.
async fn post(pool: &PgPool, author: &User, age_hours: i32) -> Uuid {
    aged(pool, &NewStatus::local(author, "rank me"), age_hours).await
}

/// Empties the rank table, as the off-mode cleanup does.
async fn clear_ranks(pool: &PgPool) {
    sqlx::query("DELETE FROM post_rank_base")
        .execute(pool)
        .await
        .map(drop)
        .expect("the ranks clear");
}

/// Whether each of `ids` has a rank row.
async fn ranked(pool: &PgPool, ids: &[Uuid]) -> Vec<bool> {
    let mut found = Vec::new();
    for &id in ids {
        let row = post_rank::get(pool, id).await.expect("the row reads");
        found.push(row.is_some());
    }
    found
}

/// Runs the registered handler with `args`.
async fn run(pool: &PgPool, args: Value) {
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: BACKFILL_MAX_ATTEMPTS,
    };
    handle_backfill(app_state(pool), attempt, args)
        .await
        .expect("the backfill runs");
}

/// The key and arguments of every stored backfill job, in key order.
async fn jobs(pool: &PgPool) -> Vec<(String, Value)> {
    sqlx::query_as("SELECT unique_key, args FROM jobs WHERE kind = $1 ORDER BY unique_key")
        .bind(KIND_BACKFILL)
        .fetch_all(pool)
        .await
        .expect("the jobs read")
}

/// Queues enough due jobs elsewhere that Connected work yields.
async fn make_busy(pool: &PgPool) {
    let backlog: Vec<NewJob<'_>> = std::iter::repeat_with(|| NewJob {
        queue: QUEUE_DEFAULT,
        kind: "test",
        args: json!({}),
        run_at: None,
        max_attempts: None,
        unique_key: None,
    })
    .take(100)
    .collect();
    let queued = enqueue_batch(pool, &backlog)
        .await
        .expect("the backlog inserts");
    assert_eq!(queued, 100, "every job inserts");
}

/// The window constant and the literal in the batch read must not drift apart.
#[test]
fn the_statement_uses_the_rank_window() {
    let window = post_rank::RANK_WINDOW_HOURS;
    assert!(
        BATCH_SQL.contains(&format!("interval '{window} hours'")),
        "the SQL window is RANK_WINDOW_HOURS"
    );
}

/// Only posts inside the window are ranked.
#[tokio::test]
async fn backfill_ranks_the_last_two_days() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let ids = [
        post(&pool, &alice, 1).await,
        post(&pool, &alice, 30).await,
        post(&pool, &alice, 60).await,
    ];
    clear_ranks(&pool).await;

    run(&pool, json!({})).await;

    assert_eq!(ranked(&pool, &ids).await, [true, true, false]);
    assert!(jobs(&pool).await.is_empty(), "nothing is left to resume");
}

/// Replies and non-public posts stay unranked.
#[tokio::test]
async fn backfill_skips_what_refresh_refuses() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let root = post(&pool, &alice, 3).await;
    let reply = NewStatus {
        in_reply_to_id: Some(root),
        ..NewStatus::local(&alice, "an answer")
    };
    let direct = NewStatus {
        visibility: Visibility::Direct,
        ..NewStatus::local(&alice, "just us")
    };
    let ids = [
        root,
        aged(&pool, &reply, 2).await,
        aged(&pool, &direct, 1).await,
    ];
    clear_ranks(&pool).await;

    run(&pool, json!({})).await;

    assert_eq!(ranked(&pool, &ids).await, [true, false, false]);
}

/// An admin who turned the mode off again gets no ranks.
#[tokio::test]
async fn backfill_does_nothing_while_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let ids = [post(&pool, &alice, 1).await];
    clear_ranks(&pool).await;
    store_mode(&pool, "off").await;

    run(&pool, json!({})).await;

    assert_eq!(ranked(&pool, &ids).await, [false]);
}

/// A resumed run ranks only what follows the given id.
#[tokio::test]
async fn backfill_resumes_after_the_given_id() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let ids = [
        post(&pool, &alice, 3).await,
        post(&pool, &alice, 2).await,
        post(&pool, &alice, 1).await,
    ];
    let [_, second, _] = ids;
    clear_ranks(&pool).await;

    run(
        &pool,
        json!(BackfillArgs {
            after: Some(second)
        }),
    )
    .await;

    assert_eq!(ranked(&pool, &ids).await, [false, false, true]);
}

/// An idle server runs every batch in the one job, a full last one included.
#[tokio::test]
async fn an_idle_server_ranks_every_batch_at_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let ids = [post(&pool, &alice, 2).await, post(&pool, &alice, 1).await];
    clear_ranks(&pool).await;

    backfill_in_batches(&app_state(&pool), None, 1)
        .await
        .expect("the backfill runs");

    assert_eq!(ranked(&pool, &ids).await, [true, true]);
    assert!(jobs(&pool).await.is_empty(), "no continuation");
}

/// A busy server stops after a batch and queues the rest for later.
#[tokio::test]
async fn a_busy_server_gets_a_delayed_continuation() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let ids = [
        post(&pool, &alice, 3).await,
        post(&pool, &alice, 2).await,
        post(&pool, &alice, 1).await,
    ];
    let [_, second, _] = ids;
    clear_ranks(&pool).await;
    make_busy(&pool).await;

    backfill_in_batches(&app_state(&pool), None, 2)
        .await
        .expect("the backfill yields");

    assert_eq!(ranked(&pool, &ids).await, [true, true, false]);
    assert_eq!(
        jobs(&pool).await,
        [(
            format!("{KIND_BACKFILL}:{second}"),
            json!({"after": second})
        )]
    );
    let delayed: bool = sqlx::query_scalar(
        "SELECT run_at > now() + interval '1 minute' AND run_at < now() + interval '3 minutes'
           FROM jobs WHERE kind = $1",
    )
    .bind(KIND_BACKFILL)
    .fetch_one(&pool)
    .await
    .expect("the run time reads");
    assert!(delayed, "the continuation waits about two minutes");
}

/// Two quick toggles leave one job, with empty arguments.
#[tokio::test]
async fn enqueue_backfill_is_idempotent() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();

    for _ in 0..2 {
        enqueue_backfill(&pool).await.expect("the backfill queues");
    }

    assert_eq!(jobs(&pool).await, [(KIND_BACKFILL.to_owned(), json!({}))]);
    let stored: (String, i32, bool) =
        sqlx::query_as("SELECT queue, max_attempts, run_at <= now() FROM jobs WHERE kind = $1")
            .bind(KIND_BACKFILL)
            .fetch_one(&pool)
            .await
            .expect("the job reads");
    assert_eq!(
        stored,
        (QUEUE_CONNECTED.to_owned(), BACKFILL_MAX_ATTEMPTS, true)
    );
}

/// Unusable arguments are discarded; a database failure is retried.
#[tokio::test]
async fn the_handler_sorts_its_failures() {
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: BACKFILL_MAX_ATTEMPTS,
    };

    let unusable = handle_backfill(broken_state().await, attempt, json!({"after": 1})).await;
    let failed = handle_backfill(broken_state().await, attempt, json!({})).await;

    assert!(
        matches!(unusable, Err(JobError::Discard(_))),
        "{unusable:?}"
    );
    assert!(matches!(failed, Err(JobError::Retry(_))), "{failed:?}");
}
