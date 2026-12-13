//! Tests of the mode cleanup: what each lowering drops, and what it keeps.

use uuid::Uuid;

use super::*;
use crate::{
    config::{Config, TEST_BASE_URL},
    jobs::QUEUE_DEFAULT,
    models::{
        favourite::favourite,
        job::{Job, enqueue_batch},
        status::{self, NewStatus},
    },
    test_fixtures::{local_user, remote_user},
    test_support::{app_state, broken_state},
    util::id::new_id,
};

/// The six ranking tables and the served log, each with its row count query.
const RANKING_COUNTS: [&str; 7] = [
    "SELECT count(*) FROM connected_served",
    "SELECT count(*) FROM viewer_interest_profiles",
    "SELECT count(*) FROM post_rank_base",
    "SELECT count(*) FROM viewer_author_affinity",
    "SELECT count(*) FROM viewer_tag_affinity",
    "SELECT count(*) FROM connected_snapshots",
    "SELECT count(*) FROM connected_show_less",
];

/// A remote public post of a fresh author, with a tag.
async fn remote_post(pool: &PgPool) -> Uuid {
    let author = remote_user(pool, &new_id().simple().to_string()).await;
    let uri = format!("https://remote.example/objects/{}", new_id());
    status::insert(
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
    .expect("the remote status inserts")
    .id
}

/// A [`remote_post`] marked discovery-only, discovered one hour ago.
async fn discovery_post(pool: &PgPool) -> Uuid {
    let id = remote_post(pool).await;
    let marked = status::mark_discovery_only(pool, id)
        .await
        .expect("the mark runs");
    assert!(marked, "an untouched remote post is a discovery");
    let aged =
        sqlx::query("UPDATE statuses SET discovered_at = now() - interval '1 hour' WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await
            .expect("the discovery back-dates")
            .rows_affected();
    assert_eq!(aged, 1, "one post is back-dated");
    id
}

/// Puts a row in each table of [`RANKING_COUNTS`].
async fn seed_ranking(pool: &PgPool) {
    let viewer = local_user(pool, "viewer").await;
    let post = remote_post(pool).await;
    for sql in [
        "INSERT INTO viewer_author_affinity (viewer_id, author_id, day, points)
         SELECT $1, user_id, current_date, 1 FROM statuses WHERE id = $2",
        "INSERT INTO viewer_tag_affinity (viewer_id, hashtag_id, day, points)
         SELECT $1, hashtag_id, current_date, 1 FROM status_hashtags WHERE status_id = $2",
        "INSERT INTO connected_snapshots (token, user_id, status_ids, reasons)
         VALUES (gen_random_uuid(), $1, ARRAY[$2]::uuid[], '{}')",
        "INSERT INTO connected_show_less (viewer_id, status_id) VALUES ($1, $2)",
        "INSERT INTO viewer_interest_profiles (user_id, kind, model, vector, samples)
         SELECT $1, 'text', 'model', '{1}', 5 FROM statuses WHERE id = $2",
        "INSERT INTO connected_served
             (user_id, status_id, schema_version, features, score, exploration)
         VALUES ($1, $2, 1, '{0}', 0, false)",
    ] {
        let inserted = sqlx::query(sql)
            .bind(viewer.id)
            .bind(post)
            .execute(pool)
            .await
            .expect("the ranking row inserts")
            .rows_affected();
        assert_eq!(inserted, 1, "seeded: {sql}");
    }
    for sql in RANKING_COUNTS {
        assert!(count(pool, sql).await > 0, "a row to clear: {sql}");
    }
}

/// The number the one-column `sql` answers.
async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("the count reads")
}

/// Whether the status `id` is still stored.
async fn status_exists(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM statuses WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("the status reads")
}

/// The attempt every handler call claims to be.
const ATTEMPT: AttemptInfo = AttemptInfo {
    attempts: 1,
    max_attempts: MAX_ATTEMPTS,
};

/// Runs the handler for a change `from` → `to` and asserts it succeeds.
async fn run(pool: &PgPool, from: &str, to: &str) {
    let args = json!({"from": from, "to": to});
    let ran = handle_mode_cleanup(app_state(pool), ATTEMPT, args).await;
    assert_eq!(ran, Ok(()), "the cleanup from {from} to {to} succeeds");
}

/// Every queued cleanup job.
async fn cleanup_jobs(pool: &PgPool) -> Vec<Job> {
    sqlx::query_as::<_, Job>("SELECT * FROM jobs WHERE kind = $1")
        .bind(KIND_MODE_CLEANUP)
        .fetch_all(pool)
        .await
        .expect("the jobs read")
}

/// Leaving crawl drops a discovery however fresh, and nothing else.
#[tokio::test]
async fn leaving_crawl_deletes_fresh_untouched_discovery_posts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let own = status::insert(
        &pool,
        TEST_BASE_URL,
        &NewStatus {
            user_id: alice.id,
            local: true,
            ..NewStatus::default()
        },
    )
    .await
    .expect("the local status inserts")
    .id;
    let delivered = remote_post(&pool).await;
    let liked = discovery_post(&pool).await;
    let _favourite = favourite(&pool, TEST_BASE_URL, alice.id, liked)
        .await
        .expect("the favourite writes");
    let discovered = discovery_post(&pool).await;
    let ranked = count(&pool, "SELECT count(*) FROM viewer_author_affinity").await;

    run(&pool, "crawl", "passive").await;

    assert!(
        !status_exists(&pool, discovered).await,
        "the discovery goes"
    );
    for (id, what) in [(own, "local"), (delivered, "delivered"), (liked, "liked")] {
        assert!(status_exists(&pool, id).await, "the {what} post stays");
    }
    assert_eq!(
        count(&pool, "SELECT count(*) FROM viewer_author_affinity").await,
        ranked,
        "passive keeps the ranking tables"
    );
    assert!(cleanup_jobs(&pool).await.is_empty(), "nothing is re-queued");
}

/// Going off without having crawled empties the tables and keeps the posts.
#[tokio::test]
async fn going_off_clears_the_ranking_tables() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let discovered = discovery_post(&pool).await;
    seed_ranking(&pool).await;

    run(&pool, "passive", "off").await;

    for sql in RANKING_COUNTS {
        assert_eq!(count(&pool, sql).await, 0, "cleared: {sql}");
    }
    assert!(
        status_exists(&pool, discovered).await,
        "it never crawled, so the discovery stays"
    );
}

/// Crawl to off drops the discoveries and empties the tables.
#[tokio::test]
async fn crawl_to_off_does_both() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let discovered = discovery_post(&pool).await;
    seed_ranking(&pool).await;

    run(&pool, "crawl", "off").await;

    assert!(
        !status_exists(&pool, discovered).await,
        "the discovery goes"
    );
    for sql in RANKING_COUNTS {
        assert_eq!(count(&pool, sql).await, 0, "cleared: {sql}");
    }
}

/// A raised or unchanged mode deletes nothing.
#[tokio::test]
async fn raising_the_mode_does_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let discovered = discovery_post(&pool).await;
    seed_ranking(&pool).await;

    for (from, to) in [
        ("off", "crawl"),
        ("off", "passive"),
        ("passive", "crawl"),
        ("off", "off"),
        ("crawl", "crawl"),
    ] {
        run(&pool, from, to).await;
    }

    assert!(
        status_exists(&pool, discovered).await,
        "the discovery stays"
    );
    for sql in RANKING_COUNTS {
        assert!(count(&pool, sql).await > 0, "kept: {sql}");
    }
}

/// Arguments naming no mode, or missing one, are never retried.
#[tokio::test]
async fn unknown_mode_names_are_discarded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();

    for args in [
        json!({"from": "sometimes", "to": "off"}),
        json!({"from": "crawl", "to": "sometimes"}),
        json!({"from": "crawl"}),
    ] {
        let ran = handle_mode_cleanup(app_state(&pool), ATTEMPT, args.clone()).await;
        assert!(
            matches!(&ran, Err(JobError::Discard(detail)) if detail.contains(KIND_MODE_CLEANUP)),
            "{args} is discarded: {ran:?}"
        );
    }
}

/// A busy server deletes nothing yet and queues the same cleanup for later.
#[tokio::test]
async fn a_busy_server_queues_the_cleanup_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let discovered = discovery_post(&pool).await;
    seed_ranking(&pool).await;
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
    let queued = enqueue_batch(&pool, &backlog)
        .await
        .expect("the jobs insert");
    assert_eq!(queued, 100, "the backlog is there");
    let before = Utc::now();

    run(&pool, "crawl", "off").await;

    assert!(status_exists(&pool, discovered).await, "the post waits");
    for sql in RANKING_COUNTS {
        assert!(count(&pool, sql).await > 0, "not cleared yet: {sql}");
    }
    let jobs = cleanup_jobs(&pool).await;
    assert_eq!(jobs.len(), 1, "one job is queued");
    let job = jobs.first().expect("the queued job");
    assert_eq!(job.queue, QUEUE_CONNECTED, "the low-priority lane");
    assert_eq!(
        job.args,
        json!({"from": "crawl", "to": "off"}),
        "the same change"
    );
    assert_eq!(job.max_attempts, MAX_ATTEMPTS, "the same budget");
    assert!(
        job.run_at >= before + TimeDelta::minutes(4),
        "about five minutes out: {}",
        job.run_at
    );
    assert!(
        job.unique_key
            .as_deref()
            .is_some_and(|key| key.starts_with("connected.mode_cleanup:crawl:off:")),
        "the key carries a bucket: {:?}",
        job.unique_key
    );
}

/// The producer queues one job, due now, per change.
#[tokio::test]
async fn enqueue_mode_cleanup_queues_one_due_job() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();

    for _ in 0..2 {
        enqueue_mode_cleanup(&pool, ConnectedMode::Crawl, ConnectedMode::Passive)
            .await
            .expect("the enqueue succeeds");
    }

    let jobs = cleanup_jobs(&pool).await;
    assert_eq!(jobs.len(), 1, "the second is deduplicated");
    let job = jobs.first().expect("the queued job");
    assert_eq!(job.queue, QUEUE_CONNECTED, "the low-priority lane");
    assert_eq!(
        job.args,
        json!({"from": "crawl", "to": "passive"}),
        "both modes by name"
    );
    assert_eq!(job.max_attempts, MAX_ATTEMPTS, "three attempts");
    assert_eq!(
        job.unique_key.as_deref(),
        Some("connected.mode_cleanup:crawl:passive"),
        "keyed by the change"
    );
    assert!(job.run_at <= Utc::now(), "no delay");
}

/// A database failure retries the job and fails the producer.
#[tokio::test]
async fn a_database_failure_is_reported() {
    for from in ["crawl", "passive"] {
        let args = json!({"from": from, "to": "off"});
        let ran = handle_mode_cleanup(broken_state().await, ATTEMPT, args).await;
        assert!(
            matches!(&ran, Err(JobError::Retry(detail)) if detail.starts_with("connected mode")),
            "from {from} retries: {ran:?}"
        );
    }
    let state = broken_state().await;
    let queued = enqueue_mode_cleanup(&state.db, ConnectedMode::Crawl, ConnectedMode::Off).await;
    assert!(queued.is_err(), "the enqueue reports the failure");
}

/// The worker's registry knows the kind.
#[test]
fn the_cleanup_is_registered() {
    let registry = crate::job_registry(&Config::for_tests());

    assert!(
        registry.get(KIND_MODE_CLEANUP).is_some(),
        "the worker can run it"
    );
}
