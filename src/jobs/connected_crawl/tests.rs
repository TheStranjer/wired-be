//! Tests of the crawl and seed jobs over one loopback mock peer that every
//! host maps to.

mod support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;

use self::support::{
    DISCOVERY, PEERS, add_hosts, configure, crawling_pool, exec, find, frontier, mock_peer,
    mock_with, report, row, run, set_mode, test_state,
};
use super::*;
use crate::{
    jobs::{JobError, QUEUE_CONNECTED, QUEUE_DEFAULT, scheduler::periodic_jobs},
    models::{
        instance,
        job::{NewJob, enqueue_batch},
        user::{NewUser, insert},
    },
    test_fixtures::local_user,
};

/// One visit stores the facts, the new hosts and the edges.
#[tokio::test]
async fn a_visit_learns_nodeinfo_and_grows_the_frontier() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_hosts(&pool, &["a.example"]).await;
    let mock = mock_peer(&["b.example", "c.example"]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, report(1, 2), "one visit, two discoveries");
    assert_eq!(
        frontier(&pool).await,
        ["a.example", "b.example", "c.example"],
        "both peers are added"
    );
    let edges = sqlx::query_as::<_, (String, String)>(
        "SELECT source_host, target_host FROM crawl_peer_edges ORDER BY target_host",
    )
    .fetch_all(&pool)
    .await
    .expect("the edges read");
    assert_eq!(
        edges,
        [
            ("a.example".to_owned(), "b.example".to_owned()),
            ("a.example".to_owned(), "c.example".to_owned()),
        ],
        "a lists b and c"
    );
    assert_eq!(
        row(&pool, "b.example").await.in_degree,
        1,
        "b is listed once"
    );
    assert_eq!(
        row(&pool, "c.example").await.in_degree,
        1,
        "c is listed once"
    );
    let visited = row(&pool, "a.example").await;
    assert_eq!(visited.software.as_deref(), Some("mastodon"), "software");
    assert_eq!(visited.active_month, Some(45), "active users");
    assert_eq!(visited.local_posts, Some(7), "local posts");
    assert!(visited.has_trends, "mastodon serves trends");
    assert!(visited.nodeinfo_at.is_some(), "the read is stamped");
    assert_eq!(visited.polls, 1, "one poll");
    assert!(visited.priority > 0.0, "scored");
    assert!(
        visited.next_poll_at.is_some_and(|at| at > Utc::now()),
        "the next poll is in the future"
    );
}

/// Hosts found by one run are walked by the next.
#[tokio::test]
async fn the_walk_is_transitive() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let state = test_state(&pool);
    add_hosts(&pool, &["a.example"]).await;
    let mock = mock_peer(&["b.example"]).await;
    assert_eq!(run(&state, &mock).await, report(1, 1), "a yields b");

    mock.set_peers(&["d.example"]);
    let second = run(&state, &mock).await;

    assert_eq!(second, report(1, 1), "b yields d");
    assert_eq!(row(&pool, "b.example").await.polls, 1, "b was visited");
    assert!(find(&pool, "d.example").await.is_some(), "d is known");
}

/// The frontier never passes its cap.
#[tokio::test]
async fn the_frontier_cap_is_respected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    configure(&pool, &json!({"frontier_cap": 3})).await;
    add_hosts(&pool, &["a.example"]).await;
    let mock = mock_peer(&["b.example", "c.example", "d.example"]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, report(1, 2), "only two fit");
    assert_eq!(frontier(&pool).await.len(), 3, "the cap holds");
}

/// Rejected domains are dropped from lists and forgotten without a request.
#[tokio::test]
async fn rejected_domains_are_never_crawled_or_added() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let state = test_state(&pool);
    exec(
        &pool,
        "INSERT INTO instance_policy_domains (domain, action)
         VALUES ('c.example', 'reject'), ('r.example', 'reject')",
    )
    .await;
    runtime_config::write(
        &pool,
        ":pleroma",
        ":mrf",
        &json!({"policies": ["simple"], "simple": {"reject": ["m.example"]}}),
    )
    .await
    .expect("the MRF entry is stored");
    add_hosts(&pool, &["r.example"]).await;
    let mock = mock_peer(&["b.example", "c.example", "m.example"]).await;

    assert_eq!(run(&state, &mock).await, report(0, 0), "r is skipped");
    assert_eq!(mock.hits(), 0, "nothing is asked of a rejected host");
    assert!(find(&pool, "r.example").await.is_none(), "r is forgotten");

    add_hosts(&pool, &["a.example"]).await;
    assert_eq!(run(&state, &mock).await, report(1, 1), "only b is new");
    assert_eq!(
        frontier(&pool).await,
        ["a.example", "b.example"],
        "neither rejected domain is added"
    );
}

/// A host failing deliveries past the grace is put off for a day.
#[tokio::test]
async fn an_unreachable_host_is_put_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_hosts(&pool, &["a.example"]).await;
    let since = Utc::now() - TimeDelta::days(400);
    instance::set_unreachable(&pool, "a.example", since)
        .await
        .expect("the mark is stored");
    let mock = mock_peer(&[]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, report(0, 0), "skipped");
    assert_eq!(mock.hits(), 0, "not asked");
    let next = row(&pool, "a.example").await.next_poll_at;
    assert!(
        next.is_some_and(|at| at > Utc::now() + TimeDelta::hours(23)),
        "due again in a day"
    );
}

/// A host asked a moment ago keeps its spacing.
#[tokio::test]
async fn a_recently_asked_host_is_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_hosts(&pool, &["a.example"]).await;
    exec(&pool, "UPDATE crawl_peers SET last_request_at = now()").await;
    let mock = mock_peer(&[]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, report(0, 0), "skipped");
    assert_eq!(mock.hits(), 0, "not asked");
}

/// Only crawl mode sends requests; the unset default is passive.
#[tokio::test]
async fn outside_crawl_mode_nothing_is_crawled() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(&pool);
    add_hosts(&pool, &["a.example"]).await;
    let mock = mock_peer(&[]).await;

    assert_eq!(run(&state, &mock).await, CrawlReport::default(), "unset");
    for mode in ["off", "passive"] {
        set_mode(&pool, mode).await;
        assert_eq!(run(&state, &mock).await, CrawlReport::default(), "{mode}");
    }
    assert_eq!(mock.hits(), 0, "nothing sent");
}

/// A budget below one visit per run visits nobody.
#[tokio::test]
async fn a_budget_under_one_per_run_does_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    configure(&pool, &json!({"hourly_budget": 11})).await;
    add_hosts(&pool, &["a.example"]).await;
    let mock = mock_peer(&[]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, CrawlReport::default(), "nothing done");
    assert_eq!(mock.hits(), 0, "nothing sent");
}

/// A run takes a twelfth of the hourly budget.
#[tokio::test]
async fn the_hourly_budget_splits_into_runs() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    configure(&pool, &json!({"hourly_budget": 24})).await;
    add_hosts(
        &pool,
        &[
            "a.example",
            "b.example",
            "c.example",
            "d.example",
            "e.example",
        ],
    )
    .await;
    let mock = mock_peer(&[]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, report(2, 0), "two of the five");
    assert_eq!(mock.hits_of(PEERS), 2, "two peer lists were read");
}

/// Unpolled hosts get their share however the priorities stand.
#[tokio::test]
async fn exploration_takes_its_share_by_in_degree() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    configure(&pool, &json!({"hourly_budget": 120})).await;
    exec(
        &pool,
        "INSERT INTO crawl_peers (host, polls, local_engagement, priority)
         SELECT 'busy' || n || '.example', 1, 1, 0.9 FROM generate_series(1, 10) AS n",
    )
    .await;
    exec(
        &pool,
        "INSERT INTO crawl_peers (host, in_degree)
         VALUES ('new1.example', 5), ('new2.example', 4), ('new3.example', 3)",
    )
    .await;
    let mock = mock_peer(&[]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, report(10, 0), "a full run");
    for host in ["new1.example", "new2.example", "new3.example"] {
        assert_eq!(row(&pool, host).await.polls, 1, "{host} was explored");
    }
}

/// A failed request lengthens the backoff, which sets the next poll.
#[tokio::test]
async fn a_failure_backs_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_hosts(&pool, &["a.example"]).await;
    let mock = mock_with("mastodon", StatusCode::INTERNAL_SERVER_ERROR, &[]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(
        done,
        CrawlReport {
            visited: 0,
            failed: 1,
            discovered: 0
        },
        "one failure"
    );
    let failed = row(&pool, "a.example").await;
    assert_eq!(failed.failures, 1, "counted");
    assert!(failed.retry_at.is_some(), "backed off");
    assert_eq!(failed.next_poll_at, failed.retry_at, "due when it ends");
}

/// A peers list that fails backs off too.
#[tokio::test]
async fn a_failing_peers_list_backs_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_hosts(&pool, &["a.example"]).await;
    exec(&pool, "UPDATE crawl_peers SET nodeinfo_at = now()").await;
    let mock = mock_with("mastodon", StatusCode::INTERNAL_SERVER_ERROR, &[]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done.failed, 1, "one failure");
    assert_eq!(row(&pool, "a.example").await.failures, 1, "counted");
}

/// A week-old `NodeInfo` is read again, a fresh one is not.
#[tokio::test]
async fn fresh_nodeinfo_is_not_refetched() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_hosts(&pool, &["a.example"]).await;
    exec(&pool, "UPDATE crawl_peers SET nodeinfo_at = now()").await;
    add_hosts(&pool, &["b.example"]).await;
    exec(
        &pool,
        "UPDATE crawl_peers SET nodeinfo_at = now() - interval '8 days'
          WHERE host = 'b.example'",
    )
    .await;
    let mock = mock_peer(&[]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, report(2, 0), "both visited");
    assert_eq!(mock.hits_of(DISCOVERY), 1, "only the stale one is read");
    assert_eq!(mock.hits_of(PEERS), 2, "both peer lists are read");
}

/// `Pleroma` is crawled for peers but has no trends.
#[tokio::test]
async fn pleroma_peers_are_crawled_but_not_trend_capable() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_hosts(&pool, &["a.example"]).await;
    let mock = mock_with("pleroma", StatusCode::OK, &["b.example"]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, report(1, 1), "crawled");
    let visited = row(&pool, "a.example").await;
    assert_eq!(visited.software.as_deref(), Some("pleroma"), "software");
    assert!(!visited.has_trends, "no trends API");
}

/// A backlog on the other queues makes the crawl stand aside.
#[tokio::test]
async fn a_busy_server_visits_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_hosts(&pool, &["a.example"]).await;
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
    let mock = mock_peer(&[]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, CrawlReport::default(), "yielded");
    assert_eq!(mock.hits(), 0, "nothing sent");
}

/// With no permit free the run stops.
#[tokio::test]
async fn saturated_permits_stop_the_run() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let state = test_state(&pool);
    add_hosts(&pool, &["a.example", "b.example"]).await;
    let mock = mock_peer(&[]).await;
    let _held = Arc::clone(&state.background_fetches)
        .try_acquire_many_owned(2)
        .expect("both permits are free");

    let done = run(&state, &mock).await;

    assert_eq!(done, CrawlReport::default(), "nothing done or failed");
    assert_eq!(mock.hits(), 0, "nothing sent");
    assert_eq!(row(&pool, "a.example").await.failures, 0, "no backoff");
}

/// Accepted follows and affinity points of local users add up.
#[tokio::test]
async fn local_engagement_counts_follows_and_affinity() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let author = insert(
        &pool,
        &NewUser {
            nickname: "x@a.example".to_owned(),
            ap_id: "https://a.example/users/x".to_owned(),
            domain: Some("a.example".to_owned()),
            ..NewUser::default()
        },
    )
    .await
    .expect("the remote author inserts");
    let followed = sqlx::query(
        "INSERT INTO follows (id, follower_id, followee_id, state)
         VALUES ($1, $2, $3, 'accepted')",
    )
    .bind(crate::util::id::new_id())
    .bind(alice.id)
    .bind(author.id)
    .execute(&pool)
    .await
    .expect("the follow inserts");
    assert_eq!(followed.rows_affected(), 1, "followed");
    let liked = sqlx::query(
        "INSERT INTO viewer_author_affinity (viewer_id, author_id, day, points)
         VALUES ($1, $2, current_date, 3)",
    )
    .bind(alice.id)
    .bind(author.id)
    .execute(&pool)
    .await
    .expect("the affinity inserts");
    assert_eq!(liked.rows_affected(), 1, "engaged");
    add_hosts(&pool, &["a.example"]).await;
    let mock = mock_peer(&[]).await;

    let done = run(&test_state(&pool), &mock).await;

    assert_eq!(done, report(1, 0), "visited");
    assert_eq!(
        row(&pool, "a.example").await.local_engagement,
        4,
        "one follow and three points"
    );
}

/// The handler runs a crawl and reports a database failure as retryable.
#[tokio::test]
async fn handle_crawl_runs_and_retries_on_failure() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 3,
    };

    let ran = handle_crawl(test_state(&pool), attempt, json!({})).await;
    assert_eq!(ran, Ok(()), "an empty frontier is fine");

    let broken = crate::test_support::broken_state().await;
    let failed = handle_crawl(broken, attempt, json!({})).await;
    assert!(
        matches!(&failed, Err(JobError::Retry(detail)) if detail.starts_with("connected crawl")),
        "a database failure retries: {failed:?}"
    );
}

/// The daily seed adds the hosts of known users, in crawl mode only.
#[tokio::test]
async fn seed_runs_daily_from_known_domains() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let inserted = insert(
        &pool,
        &NewUser {
            nickname: "zed@z.example".to_owned(),
            ap_id: "https://z.example/users/zed".to_owned(),
            domain: Some("z.example".to_owned()),
            ..NewUser::default()
        },
    )
    .await
    .expect("the remote user inserts");
    assert_eq!(inserted.domain.as_deref(), Some("z.example"), "remote");
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 3,
    };

    set_mode(&pool, "passive").await;
    let idle = handle_seed(test_state(&pool), attempt, json!({})).await;
    assert_eq!(idle, Ok(()), "a passive seed succeeds");
    assert!(frontier(&pool).await.is_empty(), "and adds nothing");

    set_mode(&pool, "crawl").await;
    let seeded = handle_seed(test_state(&pool), attempt, json!({})).await;

    assert_eq!(seeded, Ok(()), "the seed succeeds");
    assert_eq!(frontier(&pool).await, ["z.example"], "the domain is known");
    let scheduled: Vec<(&str, &str, u64)> = periodic_jobs()
        .into_iter()
        .filter(|job| job.kind == KIND_CRAWL || job.kind == KIND_SEED)
        .map(|job| (job.kind, job.queue, job.every.as_secs()))
        .collect();
    assert_eq!(
        scheduled,
        [
            (KIND_CRAWL, QUEUE_CONNECTED, 300),
            (KIND_SEED, QUEUE_CONNECTED, 86_400)
        ],
        "the crawl runs every five minutes, the seed daily"
    );
}

/// A second on-demand seed adds nothing while the first is still live.
#[tokio::test]
async fn enqueue_seed_twice_leaves_one_live_job() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();

    enqueue_seed(&pool).await.expect("the first enqueue");
    enqueue_seed(&pool).await.expect("the second enqueue");

    let jobs =
        sqlx::query_as::<_, (String, String, i32)>("SELECT queue, kind, max_attempts FROM jobs")
            .fetch_all(&pool)
            .await
            .expect("the jobs read");
    assert_eq!(
        jobs,
        [(QUEUE_CONNECTED.to_owned(), KIND_SEED.to_owned(), 1)],
        "one seed waits"
    );
}
