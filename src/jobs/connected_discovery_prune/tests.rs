//! Tests of the discovery prune: what it drops, and that no touched post goes.

use std::time::Duration;

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    jobs::{
        JobError, QUEUE_CONNECTED, QUEUE_DEFAULT, connected_crawl, connected_prune,
        connected_refresh, scheduler::periodic_jobs,
    },
    models::{
        favourite::favourite,
        job::{NewJob, enqueue_batch},
        media_attachment::{self, NewMediaAttachment},
        status::{self, NewStatus, Status},
        user::{self, User},
    },
    services::{
        config_registry::{GROUP_WIRED, KEY_CONNECTED},
        runtime_config,
    },
    test_db::TestDb,
    test_fixtures::{local_user, remote_user},
    test_support::{app_state, broken_state},
    util::id::new_id,
};

mod touches;

/// The media proxy ledger's row limit in these tests.
const LEDGER_LIMIT: usize = 100;

/// Stores `mode` as the `:connected` mode.
async fn set_mode(pool: &PgPool, mode: &str) {
    runtime_config::write(pool, GROUP_WIRED, KEY_CONNECTED, &json!({"mode": mode}))
        .await
        .expect("the mode is stored");
}

/// The pool of `db`, with the instance in crawl mode.
async fn crawling_pool(db: &TestDb) -> PgPool {
    let pool = db.pool().clone();
    set_mode(&pool, "crawl").await;
    pool
}

/// A remote public post of a fresh author with media and a tag, not yet marked.
async fn remote_post(pool: &PgPool) -> Status {
    let author = remote_user(pool, &new_id().simple().to_string()).await;
    let uri = format!("https://remote.example/objects/{}", new_id());
    let row = status::insert(
        pool,
        TEST_BASE_URL,
        &NewStatus {
            uri: Some(uri),
            user_id: author.id,
            hashtags: vec!["lain".to_owned()],
            ..NewStatus::default()
        },
    )
    .await
    .expect("the remote status inserts");
    let url = format!("https://remote.example/media/{}.png", row.id);
    let preview = format!("https://remote.example/media/{}-small.png", row.id);
    let _media = media_attachment::insert(
        pool,
        &NewMediaAttachment {
            status_id: Some(row.id),
            remote_url: Some(url.clone()),
            url: url.clone(),
            preview_url: Some(preview.clone()),
            content_type: "image/png".to_owned(),
            ..NewMediaAttachment::default()
        },
    )
    .await
    .expect("the attachment inserts");
    for served in [url, preview] {
        media_proxy_cache::record(pool, &served, LEDGER_LIMIT)
            .await
            .expect("the ledger records");
    }
    row
}

/// Marks `id` discovery-only and back-dates its discovery by `age_hours`.
async fn discover(pool: &PgPool, id: Uuid, age_hours: i32) {
    let marked = status::mark_discovery_only(pool, id)
        .await
        .expect("the mark runs");
    assert!(marked, "an untouched remote post is a discovery");
    let aged = sqlx::query(
        "UPDATE statuses SET discovered_at = now() - make_interval(hours => $2) WHERE id = $1",
    )
    .bind(id)
    .bind(age_hours)
    .execute(pool)
    .await
    .expect("the discovery back-dates")
    .rows_affected();
    assert_eq!(aged, 1, "one post is back-dated");
}

/// A [`remote_post`] discovered `age_hours` ago.
async fn discovery_post(pool: &PgPool, age_hours: i32) -> Status {
    let row = remote_post(pool).await;
    discover(pool, row.id, age_hours).await;
    row
}

/// Runs the whole prune and answers the posts deleted.
async fn run(pool: &PgPool) -> u64 {
    prune_discovery(&app_state(pool))
        .await
        .expect("the prune runs")
}

/// The number the one-column `sql` answers for `id`.
async fn count_for(pool: &PgPool, sql: &'static str, id: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("the count reads")
}

/// Whether the status `id` is still stored.
async fn status_exists(pool: &PgPool, id: Uuid) -> bool {
    count_for(pool, "SELECT count(*) FROM statuses WHERE id = $1", id).await == 1
}

/// The stored account `id`.
async fn account(pool: &PgPool, id: Uuid) -> User {
    user::get_by_id(pool, id)
        .await
        .expect("the account reads")
        .expect("the account exists")
}

/// Runs the prune and asserts it leaves the status `id` alone.
async fn assert_survives(pool: &PgPool, id: Uuid) {
    assert_eq!(run(pool).await, 0, "nothing is due");
    assert!(status_exists(pool, id).await, "the post stays");
}

/// An expired discovery takes its dependent rows and ledger entries with it.
#[tokio::test]
async fn an_untouched_discovery_post_is_pruned_after_48_hours() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let post = discovery_post(&pool, 49).await;
    let dependents = [
        "SELECT count(*) FROM post_rank_base WHERE status_id = $1",
        "SELECT count(*) FROM media_attachments WHERE status_id = $1",
        "SELECT count(*) FROM status_hashtags WHERE status_id = $1",
    ];
    for sql in dependents {
        assert_eq!(count_for(&pool, sql, post.id).await, 1, "seeded: {sql}");
    }
    assert_eq!(
        account(&pool, post.user_id).await.statuses_count,
        1,
        "the post is counted"
    );

    assert_eq!(run(&pool).await, 1, "one post is due");

    assert!(!status_exists(&pool, post.id).await, "the status is gone");
    for sql in dependents {
        assert_eq!(count_for(&pool, sql, post.id).await, 0, "gone: {sql}");
    }
    assert_eq!(
        media_proxy_cache::count(&pool, None)
            .await
            .expect("the ledger counts"),
        0,
        "both URLs leave the ledger"
    );
    assert_eq!(
        account(&pool, post.user_id).await.statuses_count,
        0,
        "the count steps down"
    );
}

/// A pruned reply and quote step their surviving target's counters down.
#[tokio::test]
async fn a_pruned_post_steps_its_targets_counts_down() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let target = remote_post(&pool).await;
    let answer = status::insert(
        &pool,
        TEST_BASE_URL,
        &NewStatus {
            uri: Some("https://remote.example/objects/answer".to_owned()),
            user_id: target.user_id,
            in_reply_to_id: Some(target.id),
            quote_of_id: Some(target.id),
            ..NewStatus::default()
        },
    )
    .await
    .expect("the remote reply inserts");
    discover(&pool, answer.id, 49).await;
    let counts = "SELECT (replies_count + quotes_count)::bigint FROM statuses WHERE id = $1";
    assert_eq!(count_for(&pool, counts, target.id).await, 2, "counted");

    assert_eq!(run(&pool).await, 1, "only the answer is a discovery");

    assert_eq!(count_for(&pool, counts, target.id).await, 0, "stepped down");
}

/// A discovery inside the window is kept.
#[tokio::test]
async fn a_young_discovery_post_stays() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let post = discovery_post(&pool, 47).await;

    assert_survives(&pool, post.id).await;
}

/// A post that was never a discovery stays, however old.
#[tokio::test]
async fn an_ordinary_remote_post_is_never_pruned() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let post = remote_post(&pool).await;
    sqlx::query("UPDATE statuses SET inserted_at = now() - interval '100 days'")
        .execute(&pool)
        .await
        .map(drop)
        .expect("the post back-dates");

    assert_survives(&pool, post.id).await;
}

/// A remote reply outlives the post it answered, without its link.
#[tokio::test]
async fn a_remote_reply_to_a_pruned_post_keeps_existing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let post = discovery_post(&pool, 49).await;
    let erin = remote_user(&pool, "erin").await;
    let reply = status::insert(
        &pool,
        TEST_BASE_URL,
        &NewStatus {
            uri: Some("https://remote.example/objects/remote-answer".to_owned()),
            user_id: erin.id,
            in_reply_to_id: Some(post.id),
            ..NewStatus::default()
        },
    )
    .await
    .expect("the remote reply inserts");

    assert_eq!(run(&pool).await, 1, "the parent is due");

    let parent: Option<Uuid> =
        sqlx::query_scalar("SELECT in_reply_to_id FROM statuses WHERE id = $1")
            .bind(reply.id)
            .fetch_one(&pool)
            .await
            .expect("the reply stays");
    assert_eq!(parent, None, "the link is dropped");
}

/// A backlog on the other queues makes the prune yield before its first batch.
#[tokio::test]
async fn a_busy_server_prunes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let post = discovery_post(&pool, 49).await;
    let jobs: Vec<NewJob<'_>> = std::iter::repeat_with(|| NewJob {
        queue: QUEUE_DEFAULT,
        kind: "test",
        args: json!({}),
        run_at: None,
        max_attempts: None,
        unique_key: None,
    })
    .take(100)
    .collect();
    let queued = enqueue_batch(&pool, &jobs).await.expect("the jobs insert");
    assert_eq!(queued, 100, "the backlog is there");

    assert_survives(&pool, post.id).await;
}

/// Outside crawl mode, the unset default included, nothing is deleted.
#[tokio::test]
async fn outside_crawl_mode_nothing_is_pruned() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let post = discovery_post(&pool, 49).await;

    assert_survives(&pool, post.id).await;
    for mode in ["off", "passive"] {
        set_mode(&pool, mode).await;
        assert_survives(&pool, post.id).await;
    }
}

/// A full batch is followed by another until one comes up short.
#[tokio::test]
async fn batches_repeat_until_done() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    for _ in 0..5 {
        let _post = discovery_post(&pool, 49).await;
    }

    let deleted = prune_discovery_in_batches(&app_state(&pool), 2)
        .await
        .expect("the prune runs");

    assert_eq!(deleted, 5, "three batches delete all five");
}

/// A prune is a local removal: no activity leaves the instance.
#[tokio::test]
async fn nothing_is_federated() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let _post = discovery_post(&pool, 49).await;

    assert_eq!(run(&pool).await, 1, "one post is due");

    let outbound: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE kind IN ('federator.publish', 'federator.deliver')",
    )
    .fetch_one(&pool)
    .await
    .expect("the jobs count");
    assert_eq!(outbound, 0, "nothing is published or delivered");
}

/// However old its rows, an interacted post survives every Connected job.
#[tokio::test]
async fn an_interacted_post_outlives_every_connected_job() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let post = discovery_post(&pool, 0).await;
    let _liked = favourite(&pool, TEST_BASE_URL, alice.id, post.id)
        .await
        .expect("the favourite writes");
    for sql in [
        "UPDATE statuses SET inserted_at = now() - interval '91 days',
                             discovered_at = now() - interval '91 days'",
        "UPDATE post_rank_base SET posted_at = now() - interval '91 days'",
        "UPDATE viewer_author_affinity SET day = current_date - 91",
        "UPDATE viewer_tag_affinity SET day = current_date - 91",
    ] {
        sqlx::query(sql)
            .execute(&pool)
            .await
            .map(drop)
            .expect("the rows back-date");
    }
    let state = app_state(&pool);

    let pruned = connected_prune::prune(&state)
        .await
        .expect("the row prune runs");
    assert!(pruned > 0, "the old rows go");
    assert_eq!(run(&pool).await, 0, "no post is due");
    let _refreshed = connected_refresh::refresh(&state)
        .await
        .expect("the refresh runs");
    let _crawled = connected_crawl::crawl(&state, None)
        .await
        .expect("the crawl runs");

    assert!(status_exists(&pool, post.id).await, "the post stays");
    let favourites = "SELECT count(*) FROM favourites WHERE status_id = $1";
    assert_eq!(
        count_for(&pool, favourites, post.id).await,
        1,
        "the favourite stays"
    );
}

/// The handler prunes, and retries when the database fails.
#[tokio::test]
async fn handle_discovery_prune_runs_and_retries() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let post = discovery_post(&pool, 49).await;
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 3,
    };

    let ran = handle_discovery_prune(app_state(&pool), attempt, json!({})).await;
    assert_eq!(ran, Ok(()), "the prune succeeds");
    assert!(!status_exists(&pool, post.id).await, "and drops the post");

    let failed = handle_discovery_prune(broken_state().await, attempt, json!({})).await;
    assert!(
        matches!(&failed, Err(JobError::Retry(detail)) if detail.starts_with("connected discovery")),
        "a database failure retries: {failed:?}"
    );
}

/// The job is scheduled hourly on the Connected queue.
#[test]
fn the_discovery_prune_is_scheduled_hourly_on_the_connected_queue() {
    let job = periodic_jobs()
        .into_iter()
        .find(|job| job.kind == KIND_DISCOVERY_PRUNE)
        .expect("the discovery prune is periodic");

    assert_eq!(job.queue, QUEUE_CONNECTED, "the low-priority lane");
    assert_eq!(job.every, Duration::from_secs(3_600), "every hour");
}
