//! Tests of the trend pull over one loopback mock peer.

mod support;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;

use self::support::{
    PEER, add_peer, configure, crawling_pool, exec, make_busy, mock_answering, mock_peer, peer_row,
    ranked, run, set_mode, statuses, test_state,
};
use super::*;
use crate::{
    federation::fetch_object::resolve_status,
    jobs::{JobError, QUEUE_CONNECTED, scheduler::periodic_jobs},
};

/// Whether `actual` is the float `expected`.
fn close(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() < 1e-9
}

/// The boost falls by a fortieth a place, down to the floor.
#[test]
fn boost_for_rank_decays_and_floors() {
    for (rank, expected) in [(0, 1.0), (20, 0.5), (39, 0.1), (100, 0.1)] {
        assert!(close(boost_for_rank(rank), expected), "rank {rank}");
    }
}

/// Listed posts are fetched, stored as discoveries and boosted by place.
#[tokio::test]
async fn pulled_posts_are_stored_boosted_and_discovery_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_peer(&pool).await;
    let mock = mock_peer().await;

    let boosted = run(&test_state(&pool), &mock).await;

    assert_eq!(boosted, 2, "both posts");
    assert_eq!(statuses(&pool).await, 2, "both are stored");
    let rows = ranked(&pool).await;
    let uris: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
    assert_eq!(uris, [mock.note("one"), mock.note("two")], "in list order");
    for ((_, boost, domain, discovery), expected) in rows.iter().zip([1.0, 0.975]) {
        assert!(close(*boost, expected), "boost {boost}, not {expected}");
        assert_eq!(domain.as_deref(), Some(PEER), "the peer is named");
        assert!(*discovery, "discovery only");
    }
    assert_eq!(
        mock.asked().first().map(String::as_str),
        Some("/api/v1/trends/statuses?limit=20"),
        "the limit is sent"
    );
    assert!(
        peer_row(&pool).await.trends_polled_at.is_some(),
        "the poll is stamped"
    );
}

/// Only the configured number of posts is taken off the list.
#[tokio::test]
async fn top_n_limits_the_posts_taken() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    configure(&pool, &json!({"trend_fetch_top_n": 1})).await;
    add_peer(&pool).await;
    let mock = mock_peer().await;

    let boosted = run(&test_state(&pool), &mock).await;

    assert_eq!(boosted, 1, "one post");
    assert_eq!(statuses(&pool).await, 1, "one status");
}

/// Entries that name no fetchable post are passed over.
#[tokio::test]
async fn unresolvable_entries_are_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_peer(&pool).await;
    let mock = mock_peer().await;
    mock.list(&[
        "urn:uuid:1234".to_owned(),
        mock.note("missing"),
        mock.note("broken"),
        mock.note("one"),
    ]);

    let boosted = run(&test_state(&pool), &mock).await;

    assert_eq!(boosted, 1, "only the fetchable one");
    let rows = ranked(&pool).await;
    assert!(
        rows.first().is_some_and(|row| close(row.1, 0.925)),
        "its place in the list is kept: {rows:?}"
    );
}

/// A peer not known to serve trends is left alone.
#[tokio::test]
async fn peers_without_trends_are_not_asked() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_peer(&pool).await;
    exec(&pool, "UPDATE crawl_peers SET has_trends = false").await;
    let mock = mock_peer().await;

    assert_eq!(run(&test_state(&pool), &mock).await, 0, "nothing pulled");
    assert!(mock.asked().is_empty(), "not asked");
}

/// Trends read within the hour are not read again.
#[tokio::test]
async fn fresh_trends_are_not_refetched() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_peer(&pool).await;
    exec(&pool, "UPDATE crawl_peers SET trends_polled_at = now()").await;
    let mock = mock_peer().await;

    assert_eq!(run(&test_state(&pool), &mock).await, 0, "nothing pulled");
    assert!(mock.asked().is_empty(), "not asked");
}

/// A peer with its trends switched off stops counting as trends-capable.
#[tokio::test]
async fn a_404_marks_the_peer_trendless() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_peer(&pool).await;
    let mock = mock_answering(StatusCode::NOT_FOUND).await;

    assert_eq!(run(&test_state(&pool), &mock).await, 0, "nothing pulled");

    let peer = peer_row(&pool).await;
    assert!(!peer.has_trends, "marked");
    assert_eq!(peer.failures, 0, "not a failure");
}

/// A failing trends request backs the peer off.
#[tokio::test]
async fn a_failing_peer_backs_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_peer(&pool).await;
    let mock = mock_answering(StatusCode::INTERNAL_SERVER_ERROR).await;

    assert_eq!(run(&test_state(&pool), &mock).await, 0, "nothing pulled");

    let peer = peer_row(&pool).await;
    assert_eq!(peer.failures, 1, "counted");
    assert!(peer.retry_at.is_some(), "backed off");
    assert!(peer.has_trends, "still trends-capable");
    assert_eq!(peer.trends_polled_at, None, "not stamped");
}

/// A barred peer and one asked a moment ago get no request.
#[tokio::test]
async fn barred_and_recently_asked_peers_are_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let state = test_state(&pool);
    add_peer(&pool).await;
    let mock = mock_peer().await;
    exec(&pool, "UPDATE crawl_peers SET last_request_at = now()").await;
    assert_eq!(run(&state, &mock).await, 0, "spaced");
    exec(&pool, "UPDATE crawl_peers SET last_request_at = NULL").await;
    exec(
        &pool,
        "INSERT INTO instance_policy_domains (domain, action) VALUES ('t.example', 'reject')",
    )
    .await;

    assert_eq!(run(&state, &mock).await, 0, "rejected");
    assert!(mock.asked().is_empty(), "never asked");
}

/// A post on a rejected host is neither fetched nor stored.
#[tokio::test]
async fn rejected_origins_are_not_resolved() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_peer(&pool).await;
    exec(
        &pool,
        "INSERT INTO instance_policy_domains (domain, action) VALUES ('127.0.0.1', 'reject')",
    )
    .await;
    let mock = mock_peer().await;

    assert_eq!(run(&test_state(&pool), &mock).await, 0, "nothing pulled");
    assert_eq!(statuses(&pool).await, 0, "nothing stored");
    assert_eq!(mock.asked().len(), 1, "only the trends list is read");
}

/// A post already stored as an ordinary one is boosted and stays ordinary.
#[tokio::test]
async fn a_known_post_keeps_its_flag() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let state = test_state(&pool);
    add_peer(&pool).await;
    let mock = mock_peer().await;
    mock.list(&[mock.note("one")]);
    let known = resolve_status(&state, &mock.note("one"))
        .await
        .expect("the note resolves");
    assert!(known.is_some(), "stored beforehand");

    assert_eq!(run(&state, &mock).await, 1, "boosted");

    let rows = ranked(&pool).await;
    assert!(
        matches!(rows.as_slice(), [(_, boost, _, false)] if close(*boost, 1.0)),
        "boosted and not discovery only: {rows:?}"
    );
}

/// Any mode but crawl, and a zero `trend_fetch_top_n`, stop every request.
#[tokio::test]
async fn outside_crawl_mode_nothing_is_pulled() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(&pool);
    add_peer(&pool).await;
    let mock = mock_peer().await;

    assert_eq!(run(&state, &mock).await, 0, "unset");
    for mode in ["off", "passive"] {
        set_mode(&pool, mode).await;
        assert_eq!(run(&state, &mock).await, 0, "{mode}");
    }
    set_mode(&pool, "crawl").await;
    configure(&pool, &json!({"trend_fetch_top_n": 0})).await;
    assert_eq!(run(&state, &mock).await, 0, "no posts wanted");
    assert!(mock.asked().is_empty(), "nothing sent");
}

/// A backlog on the other queues makes the pull stand aside.
#[tokio::test]
async fn a_busy_server_pulls_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    add_peer(&pool).await;
    make_busy(&pool).await;
    let mock = mock_peer().await;

    assert_eq!(run(&test_state(&pool), &mock).await, 0, "yielded");
    assert!(mock.asked().is_empty(), "nothing sent");
}

/// With no permit free the run stops.
#[tokio::test]
async fn saturated_permits_pull_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let state = test_state(&pool);
    add_peer(&pool).await;
    let mock = mock_peer().await;
    let _held = Arc::clone(&state.background_fetches)
        .try_acquire_many_owned(2)
        .expect("both permits are free");

    assert_eq!(run(&state, &mock).await, 0, "nothing pulled");
    assert!(mock.asked().is_empty(), "nothing sent");
    assert_eq!(peer_row(&pool).await.failures, 0, "no backoff");
}

/// A post step stops the run when permits run out or the server gets busy.
#[tokio::test]
async fn a_post_step_stops_without_a_permit_or_under_load() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let state = test_state(&pool);
    let mock = mock_peer().await;
    let mut step = Run {
        state: &state,
        base_override: None,
        top_n: 1,
        claimed: HashSet::new(),
        boosted: 0,
    };
    let held = Arc::clone(&state.background_fetches)
        .try_acquire_many_owned(2)
        .expect("both permits are free");

    let starved = step
        .take_post(PEER, &mock.note("one"), 0)
        .await
        .expect("the step runs");
    assert_eq!(starved, Flow::Stop, "no permit");

    drop(held);
    make_busy(&pool).await;
    let yielded = step
        .take_post(PEER, &mock.note("one"), 0)
        .await
        .expect("the step runs");

    assert_eq!(yielded, Flow::Stop, "busy");
    assert!(mock.asked().is_empty(), "nothing sent");
}

/// The handler runs a pull and reports a database failure as retryable.
#[tokio::test]
async fn handle_pull_runs_and_retries_on_failure() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 3,
    };

    let ran = handle_pull(test_state(&pool), attempt, json!({})).await;
    assert_eq!(ran, Ok(()), "no peers is fine");

    let broken = crate::test_support::broken_state().await;
    let failed = handle_pull(broken, attempt, json!({})).await;
    assert!(
        matches!(&failed, Err(JobError::Retry(detail))
            if detail.starts_with("connected trend pull")),
        "a database failure retries: {failed:?}"
    );
}

/// The job is scheduled every fifteen minutes on the Connected queue.
#[test]
fn the_pull_is_scheduled_on_the_connected_queue() {
    let job = periodic_jobs()
        .into_iter()
        .find(|job| job.kind == KIND_PULL)
        .expect("the pull is periodic");

    assert_eq!(job.queue, QUEUE_CONNECTED, "the low-priority lane");
    assert_eq!(job.every.as_secs(), 900, "every fifteen minutes");
}
