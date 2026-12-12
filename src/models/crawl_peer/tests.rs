//! Tests of the crawl frontier, the peer graph and the per-host request gate.

use super::*;
use crate::{
    models::{
        instance,
        user::{NewUser, insert},
    },
    test_db::{TestDb, test_db},
    test_fixtures::local_user,
};

/// A test database slot.
async fn database() -> TestDb {
    test_db().await.expect("test database slot")
}

/// `names` as owned hosts.
fn hosts(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// Puts `names` in the frontier under a cap none of the tests reach.
async fn know(pool: &PgPool, names: &[&str]) {
    add_to_frontier(pool, &hosts(names), 100)
        .await
        .map(drop)
        .expect("the hosts are added");
}

/// The stored row of a host the test knows is there.
async fn row(pool: &PgPool, host: &str) -> CrawlPeer {
    get(pool, host)
        .await
        .expect("the read works")
        .expect("the row exists")
}

/// How many rows the frontier holds.
async fn frontier_size(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM crawl_peers")
        .fetch_one(pool)
        .await
        .expect("the count works")
}

/// Inserts a mirror of a remote account on `domain`.
async fn remote_on(pool: &PgPool, domain: &str) {
    let account = NewUser {
        nickname: format!("bob@{domain}"),
        ap_id: format!("https://{domain}/users/bob"),
        domain: Some(domain.to_owned()),
        ..NewUser::default()
    };
    insert(pool, &account)
        .await
        .map(drop)
        .expect("the remote account inserts");
}

/// Runs a statement that back-dates or alters `host`'s row.
async fn alter(pool: &PgPool, sql: &'static str, host: &str) {
    sqlx::query(sql)
        .bind(host)
        .execute(pool)
        .await
        .map(drop)
        .expect("the row updates");
}

/// Claims `host`, expecting the database to answer.
async fn claim(pool: &PgPool, host: &str) -> bool {
    try_claim(pool, host).await.expect("the claim runs")
}

/// The seconds left of `host`'s backoff, on the database clock.
async fn backoff_left(pool: &PgPool, host: &str) -> f64 {
    sqlx::query_scalar::<_, f64>(
        "SELECT EXTRACT(EPOCH FROM retry_at - now())::float8 FROM crawl_peers WHERE host = $1",
    )
    .bind(host)
    .fetch_one(pool)
    .await
    .expect("the backoff reads")
}

/// Remote users' domains and `instances` hosts are seeded.
#[tokio::test]
async fn seed_takes_remote_user_domains_and_instances() {
    let db = database().await;
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    assert_eq!(alice.domain, None, "a local user has no domain");
    remote_on(&pool, "a.example").await;
    remote_on(&pool, "b.example").await;
    instance::touch(&pool, "c.example")
        .await
        .expect("the instance row writes");

    let added = seed(&pool, 100).await.expect("the seed runs");

    assert_eq!(added, 3, "two user domains and one instance");
    let stored = sqlx::query_scalar::<_, String>("SELECT host FROM crawl_peers ORDER BY host")
        .fetch_all(&pool)
        .await
        .expect("the hosts read");
    assert_eq!(
        stored,
        hosts(&["a.example", "b.example", "c.example"]),
        "local users add no host"
    );
}

/// The seed stops at the cap and later fills only the room left.
#[tokio::test]
async fn seed_respects_the_cap() {
    let db = database().await;
    let pool = db.pool().clone();
    for host in ["a.example", "b.example", "c.example"] {
        instance::touch(&pool, host)
            .await
            .expect("the instance row writes");
    }

    let first = seed(&pool, 2).await.expect("the seed runs");
    let full = seed(&pool, 2).await.expect("the seed runs");
    let raised = seed(&pool, 3).await.expect("the seed runs");

    assert_eq!(first, 2, "the cap bounds the first seed");
    assert_eq!(full, 0, "a full frontier takes nothing");
    assert_eq!(raised, 1, "known hosts take no room from the new one");
    assert_eq!(frontier_size(&pool).await, 3, "every host is in");
}

/// Known hosts are skipped and the cap bounds the new ones.
#[tokio::test]
async fn add_to_frontier_skips_known_hosts_and_respects_the_cap() {
    let db = database().await;
    let pool = db.pool().clone();
    know(&pool, &["a.example"]).await;

    let added = add_to_frontier(&pool, &hosts(&["a.example", "b.example", "c.example"]), 2)
        .await
        .expect("the add runs");
    let full = add_to_frontier(&pool, &hosts(&["d.example"]), 1)
        .await
        .expect("the add runs");

    assert_eq!(added, 1, "one new host fits under the cap");
    assert_eq!(full, 0, "a cap below the size adds nothing");
    assert_eq!(frontier_size(&pool).await, 2, "the cap holds");
}

/// In-degree follows the edges as a source's list changes.
#[tokio::test]
async fn replace_edges_counts_in_degree() {
    let db = database().await;
    let pool = db.pool().clone();
    know(&pool, &["x.example", "y.example", "z.example"]).await;

    for source in ["x.example", "y.example"] {
        replace_edges(&pool, source, &hosts(&["z.example"]))
            .await
            .expect("the edges store");
    }
    assert_eq!(row(&pool, "z.example").await.in_degree, 2, "both list z");

    replace_edges(&pool, "x.example", &hosts(&["y.example"]))
        .await
        .expect("the edges store");

    assert_eq!(row(&pool, "z.example").await.in_degree, 1, "only y lists z");
    assert_eq!(row(&pool, "y.example").await.in_degree, 1, "x lists y");
}

/// Neither a self edge nor one to an unknown host is kept.
#[tokio::test]
async fn edges_to_unknown_hosts_are_not_stored() {
    let db = database().await;
    let pool = db.pool().clone();
    know(&pool, &["x.example", "y.example"]).await;

    replace_edges(
        &pool,
        "x.example",
        &hosts(&["x.example", "y.example", "y.example", "unknown.example"]),
    )
    .await
    .expect("the edges store");

    let targets = sqlx::query_scalar::<_, String>("SELECT target_host FROM crawl_peer_edges")
        .fetch_all(&pool)
        .await
        .expect("the edges read");
    assert_eq!(targets, hosts(&["y.example"]), "no self or unknown edge");
    assert_eq!(row(&pool, "x.example").await.in_degree, 0, "x is unlisted");
    assert_eq!(frontier_size(&pool).await, 2, "no host is added");
}

/// A second claim waits out the spacing.
#[tokio::test]
async fn try_claim_spaces_requests() {
    let db = database().await;
    let pool = db.pool().clone();
    know(&pool, &["a.example"]).await;

    assert!(claim(&pool, "a.example").await, "the first claim wins");
    assert!(!claim(&pool, "a.example").await, "too soon to ask again");

    alter(
        &pool,
        "UPDATE crawl_peers SET last_request_at = now() - interval '11 seconds' WHERE host = $1",
        "a.example",
    )
    .await;

    assert!(claim(&pool, "a.example").await, "the spacing has passed");
}

/// No claim succeeds before `retry_at`.
#[tokio::test]
async fn try_claim_refuses_a_host_in_backoff() {
    let db = database().await;
    let pool = db.pool().clone();
    know(&pool, &["a.example"]).await;
    record_failure(&pool, "a.example")
        .await
        .expect("the failure records");

    assert!(!claim(&pool, "a.example").await, "the host is backed off");

    alter(
        &pool,
        "UPDATE crawl_peers SET retry_at = now() - interval '1 second' WHERE host = $1",
        "a.example",
    )
    .await;

    assert!(claim(&pool, "a.example").await, "the backoff is over");
}

/// Claiming an unknown host adds its row.
#[tokio::test]
async fn try_claim_inserts_an_unknown_host() {
    let db = database().await;
    let pool = db.pool().clone();

    assert!(claim(&pool, "new.example").await, "a new host is claimed");

    let stored = row(&pool, "new.example").await;
    assert!(stored.last_request_at.is_some(), "the claim is stamped");
    assert_eq!(stored.failures, 0, "the other columns take their defaults");
}

/// Each failure doubles the wait.
#[tokio::test]
async fn failures_back_off_exponentially() {
    let db = database().await;
    let pool = db.pool().clone();
    know(&pool, &["a.example"]).await;

    record_failure(&pool, "a.example")
        .await
        .expect("the failure records");
    let first = backoff_left(&pool, "a.example").await;
    record_failure(&pool, "a.example")
        .await
        .expect("the failure records");
    let second = backoff_left(&pool, "a.example").await;

    assert!((50.0..=60.0).contains(&first), "about a minute");
    assert!((110.0..=120.0).contains(&second), "about two minutes");
    assert_eq!(row(&pool, "a.example").await.failures, 2, "both count");
}

/// A success forgets the failures.
#[tokio::test]
async fn success_clears_the_backoff() {
    let db = database().await;
    let pool = db.pool().clone();
    know(&pool, &["a.example"]).await;
    record_failure(&pool, "a.example")
        .await
        .expect("the failure records");

    record_success(&pool, "a.example")
        .await
        .expect("the success records");

    let stored = row(&pool, "a.example").await;
    assert_eq!(stored.failures, 0, "the failures are forgotten");
    assert_eq!(stored.retry_at, None, "the backoff is gone");
}

/// An unknown host has no row.
#[tokio::test]
async fn get_answers_none_for_an_unknown_host() {
    let db = database().await;
    let pool = db.pool().clone();

    let stored = get(&pool, "nowhere.example").await.expect("the read works");

    assert_eq!(stored, None, "there is no row");
}
