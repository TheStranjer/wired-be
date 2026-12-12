//! Tests of the Connected prune: what it drops, keeps and leaves alone.

use std::time::Duration;

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    jobs::{JobError, QUEUE_CONNECTED, QUEUE_DEFAULT, scheduler::periodic_jobs},
    models::{
        connected_show_less,
        favourite::favourite,
        job::{NewJob, enqueue},
        status::{self, NewStatus, Status},
        user::User,
    },
    test_fixtures::local_user,
    test_support::{app_state, broken_state},
    util::id::new_id,
};

/// A public post of `text` by the local account `author`.
async fn post(pool: &PgPool, author: &User, text: &str) -> Status {
    status::insert(pool, TEST_BASE_URL, &NewStatus::local(author, text))
        .await
        .expect("the fixture status inserts")
}

/// Ages the rank row of `status_id` by `hours`.
async fn age_rank(pool: &PgPool, status_id: Uuid, hours: i32) {
    let aged = sqlx::query(
        "UPDATE post_rank_base SET posted_at = now() - make_interval(hours => $2)
          WHERE status_id = $1",
    )
    .bind(status_id)
    .bind(hours)
    .execute(pool)
    .await
    .expect("the rank row back-dates")
    .rows_affected();
    assert_eq!(aged, 1, "the post has a rank row");
}

/// The statuses that have a rank row, oldest id first.
async fn ranked(pool: &PgPool) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT status_id FROM post_rank_base ORDER BY status_id")
        .fetch_all(pool)
        .await
        .expect("the rank rows read")
}

/// Whether the status `id` is still stored.
async fn status_exists(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM statuses WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("the status check reads")
}

/// Stores `count` posts of `author` whose rank rows are 49 hours old.
async fn old_posts(pool: &PgPool, author: &User, count: usize) -> Vec<Status> {
    let mut posts = Vec::with_capacity(count);
    for _ in 0..count {
        let status = post(pool, author, "old news").await;
        age_rank(pool, status.id, 49).await;
        posts.push(status);
    }
    posts
}

/// Runs the whole prune and answers the rows deleted.
async fn run(pool: &PgPool) -> u64 {
    prune(&app_state(pool)).await.expect("the prune runs")
}

/// A rank row past the window goes; the fresh one and both posts stay.
#[tokio::test]
async fn old_rank_rows_go_and_fresh_ones_stay() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let old = post(&pool, &alice, "yesterday's news").await;
    let fresh = post(&pool, &alice, "today's news").await;
    age_rank(&pool, old.id, 49).await;

    assert_eq!(run(&pool).await, 1, "one rank row is old");

    assert_eq!(ranked(&pool).await, [fresh.id], "only the fresh row stays");
    assert!(status_exists(&pool, old.id).await, "the old post stays");
    assert!(status_exists(&pool, fresh.id).await, "the fresh post stays");
}

/// A show-less row older than the rank window is dropped.
#[tokio::test]
async fn old_show_less_rows_go() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let old = post(&pool, &bob, "first").await;
    let fresh = post(&pool, &bob, "second").await;
    for status in [&old, &fresh] {
        connected_show_less::record(&pool, alice.id, status)
            .await
            .expect("the show-less records");
    }
    sqlx::query(
        "UPDATE connected_show_less SET created_at = now() - interval '49 hours'
          WHERE status_id = $1",
    )
    .bind(old.id)
    .execute(&pool)
    .await
    .map(drop)
    .expect("the row back-dates");

    assert_eq!(run(&pool).await, 1, "one show-less row is old");

    let left: Vec<Uuid> = sqlx::query_scalar("SELECT status_id FROM connected_show_less")
        .fetch_all(&pool)
        .await
        .expect("the show-less rows read");
    assert_eq!(left, [fresh.id], "only the fresh row stays");
}

/// A snapshot past its lifetime is dropped.
#[tokio::test]
async fn expired_snapshots_go() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let (expired, live) = (new_id(), new_id());
    for (token, minutes) in [(expired, 16_i32), (live, 14_i32)] {
        sqlx::query(
            "INSERT INTO connected_snapshots (token, user_id, status_ids, reasons, created_at)
             VALUES ($1, $2, '{}', '[]'::jsonb, now() - make_interval(mins => $3))",
        )
        .bind(token)
        .bind(alice.id)
        .bind(minutes)
        .execute(&pool)
        .await
        .map(drop)
        .expect("the snapshot inserts");
    }

    assert_eq!(run(&pool).await, 1, "one snapshot expired");

    let left: Vec<Uuid> = sqlx::query_scalar("SELECT token FROM connected_snapshots")
        .fetch_all(&pool)
        .await
        .expect("the snapshots read");
    assert_eq!(left, [live], "only the live snapshot stays");
}

/// Affinity days that no longer count are dropped from both tables.
#[tokio::test]
async fn affinity_days_past_90_go() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let _tagged: Status = post(&pool, &bob, "watching #lain").await;
    for age in [89_i32, 90, 91] {
        sqlx::query(
            "INSERT INTO viewer_author_affinity (viewer_id, author_id, day, points)
             VALUES ($1, $2, current_date - $3, 1)",
        )
        .bind(alice.id)
        .bind(bob.id)
        .bind(age)
        .execute(&pool)
        .await
        .map(drop)
        .expect("the author row inserts");
        sqlx::query(
            "INSERT INTO viewer_tag_affinity (viewer_id, hashtag_id, day, points)
             SELECT $1, id, current_date - $2, 1 FROM hashtags WHERE name = 'lain'",
        )
        .bind(alice.id)
        .bind(age)
        .execute(&pool)
        .await
        .map(drop)
        .expect("the tag row inserts");
    }

    assert_eq!(run(&pool).await, 4, "two days of each table are too old");

    for sql in [
        "SELECT current_date - day FROM viewer_author_affinity WHERE viewer_id = $1",
        "SELECT current_date - day FROM viewer_tag_affinity WHERE viewer_id = $1",
    ] {
        let ages: Vec<i32> = sqlx::query_scalar(sql)
            .bind(alice.id)
            .fetch_all(&pool)
            .await
            .expect("the ages read");
        assert_eq!(ages, [89], "only the day inside the window stays");
    }
}

/// A full batch is followed by another until one comes up short.
#[tokio::test]
async fn batches_repeat_until_done() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let _posts: Vec<Status> = old_posts(&pool, &alice, 3).await;

    let deleted = prune_in_batches(&app_state(&pool), 2)
        .await
        .expect("the prune runs");

    assert_eq!(deleted, 3, "two batches delete all three");
    assert!(ranked(&pool).await.is_empty(), "no old row is left");
}

/// A backlog on the other queues makes the prune yield before its first batch.
#[tokio::test]
async fn a_busy_server_prunes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let _posts: Vec<Status> = old_posts(&pool, &alice, 2).await;
    for _ in 0..100 {
        let queued = enqueue(
            &pool,
            NewJob {
                queue: QUEUE_DEFAULT,
                kind: "test",
                args: json!({}),
                run_at: None,
                max_attempts: None,
                unique_key: None,
            },
        )
        .await
        .expect("the job inserts");
        assert!(queued.is_some(), "every job is new");
    }

    assert_eq!(run(&pool).await, 0, "a busy server deletes nothing");

    assert_eq!(ranked(&pool).await.len(), 2, "the old rows remain");
}

/// However old its rows, a post somebody favourited is left alone.
#[tokio::test]
async fn prune_never_deletes_statuses() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let status = post(&pool, &bob, "watching #lain").await;
    let liked = favourite(&pool, TEST_BASE_URL, alice.id, status.id)
        .await
        .expect("the favourite stores");
    assert!(liked.is_some(), "the favourite is new");
    age_rank(&pool, status.id, 91 * 24).await;
    for sql in [
        "UPDATE statuses SET inserted_at = now() - interval '91 days'",
        "UPDATE viewer_author_affinity SET day = current_date - 91",
        "UPDATE viewer_tag_affinity SET day = current_date - 91",
    ] {
        sqlx::query(sql)
            .execute(&pool)
            .await
            .map(drop)
            .expect("the rows back-date");
    }

    assert!(run(&pool).await > 0, "the old rows go");

    assert!(ranked(&pool).await.is_empty(), "the rank row is gone");
    assert!(status_exists(&pool, status.id).await, "the post stays");
    let favourites: i64 =
        sqlx::query_scalar("SELECT count(*) FROM favourites WHERE user_id = $1 AND status_id = $2")
            .bind(alice.id)
            .bind(status.id)
            .fetch_one(&pool)
            .await
            .expect("the favourites count");
    assert_eq!(favourites, 1, "the favourite stays");
}

/// The handler prunes, and succeeds on a server it cannot read by yielding.
#[tokio::test]
async fn handle_prune_runs_and_yields_without_a_database() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let _posts: Vec<Status> = old_posts(&pool, &alice, 1).await;
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 3,
    };

    let ran: Result<(), JobError> = handle_prune(app_state(&pool), attempt, json!({})).await;
    assert_eq!(ran, Ok(()), "the prune succeeds");
    assert!(ranked(&pool).await.is_empty(), "and drops the old row");

    let broken = broken_state().await;
    let yielded = handle_prune(broken, attempt, json!({})).await;
    assert_eq!(yielded, Ok(()), "an unreadable load signal is a skip");
}

/// The job is scheduled hourly on the Connected queue.
#[test]
fn the_prune_is_scheduled_hourly_on_the_connected_queue() {
    let job = periodic_jobs()
        .into_iter()
        .find(|job| job.kind == KIND_PRUNE)
        .expect("the prune is periodic");

    assert_eq!(job.queue, QUEUE_CONNECTED, "the low-priority lane");
    assert_eq!(job.every, Duration::from_secs(3_600), "every hour");
}
