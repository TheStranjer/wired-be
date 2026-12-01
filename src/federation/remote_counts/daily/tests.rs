//! Tests of the daily count refresh sweep: which accounts it queues, the
//! paging, the job handler and its place in the schedule.

use std::time::Duration;

use chrono::{TimeDelta, Utc};

use super::*;
use crate::{
    config::Config,
    federation::remote_counts::{KIND_REFRESH, unique_key},
    jobs::{QUEUE_BACKGROUND, scheduler::periodic_jobs},
    models::{
        instance,
        user::{NewUser, User, insert},
    },
    test_fixtures::local_user,
};

/// The attempt a handler test runs as.
const FIRST_ATTEMPT: AttemptInfo = AttemptInfo {
    attempts: 1,
    max_attempts: 3,
};

/// The host the remote fixtures live on.
const HOST: &str = "far.example";

/// Test state over `pool`.
fn state(pool: &PgPool) -> AppState {
    AppState::for_tests(pool.clone(), Config::for_tests())
}

/// Inserts the remote account `nickname` on `host`.
async fn remote_on(pool: &PgPool, nickname: &str, host: &str) -> User {
    insert(
        pool,
        &NewUser {
            nickname: format!("{nickname}@{host}"),
            ap_id: format!("https://{host}/users/{nickname}"),
            domain: Some(host.to_owned()),
            ..NewUser::default()
        },
    )
    .await
    .expect("the remote fixture inserts")
}

/// Inserts the remote account `nickname` on [`HOST`].
async fn remote(pool: &PgPool, nickname: &str) -> User {
    remote_on(pool, nickname, HOST).await
}

/// Writes a follow of `target` by `source` in `state`.
async fn follow_in(pool: &PgPool, source: &User, target: &User, state: &str) {
    let inserted = sqlx::query(
        "INSERT INTO follows (id, follower_id, followee_id, state) VALUES ($1, $2, $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind(source.id)
    .bind(target.id)
    .bind(state)
    .execute(pool)
    .await
    .expect("the follow inserts")
    .rows_affected();
    assert_eq!(inserted, 1, "one follow row");
}

/// Stamps the counts of `user` as read `hours` hours ago.
async fn read_hours_ago(pool: &PgPool, user: &User, hours: i32) {
    let stamped = sqlx::query(
        "UPDATE users SET remote_counts_fetched_at = now() - make_interval(hours => $2)
         WHERE id = $1",
    )
    .bind(user.id)
    .bind(hours)
    .execute(pool)
    .await
    .expect("the stamp writes")
    .rows_affected();
    assert_eq!(stamped, 1, "the account row exists");
}

/// The accounts with a queued count refresh, ids sorted.
async fn queued(pool: &PgPool) -> Vec<Uuid> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT (args->>'user_id')::uuid FROM jobs WHERE kind = $1 ORDER BY 1",
    )
    .bind(KIND_REFRESH)
    .fetch_all(pool)
    .await
    .expect("the queue reads")
}

/// `ids` sorted, as [`queued`] answers.
fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort();
    ids
}

#[tokio::test]
async fn a_followed_account_with_stale_counts_is_queued_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = remote(&pool, "bob").await;
    follow_in(&pool, &alice, &bob, "accepted").await;
    read_hours_ago(&pool, &bob, 48).await;

    let walked = sweep(&state(&pool)).await.expect("the sweep runs");
    let again = sweep(&state(&pool)).await.expect("a second sweep runs");

    assert_eq!((walked, again), (1, 1), "the account is walked each time");
    assert_eq!(
        queued(&pool).await,
        vec![bob.id],
        "one live job per account, however often it is swept"
    );
}

#[tokio::test]
async fn the_queued_job_is_the_refresh_job_of_the_account() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = remote(&pool, "bob").await;
    follow_in(&pool, &alice, &bob, "accepted").await;

    let walked = sweep(&state(&pool)).await.expect("the sweep runs");
    assert_eq!(walked, 1, "the accounts the sweep walks");

    let row = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT queue, args->>'user_id', unique_key FROM jobs WHERE kind = $1",
    )
    .bind(KIND_REFRESH)
    .fetch_one(&pool)
    .await
    .expect("the one job reads");
    assert_eq!(row.0, QUEUE_BACKGROUND, "it runs in the background");
    assert_eq!(row.1, bob.id.to_string(), "it names the account");
    assert_eq!(
        row.2,
        Some(unique_key(bob.id)),
        "it carries the account's dedupe key"
    );
}

#[tokio::test]
async fn an_account_that_follows_a_local_one_is_queued_too() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let carol = remote(&pool, "carol").await;
    follow_in(&pool, &carol, &alice, "accepted").await;

    let walked = sweep(&state(&pool)).await.expect("the sweep runs");
    assert_eq!(walked, 1, "the accounts the sweep walks");

    assert_eq!(
        queued(&pool).await,
        vec![carol.id],
        "a remote follower with no counts yet"
    );
}

#[tokio::test]
async fn counts_read_within_a_day_are_left_alone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = remote(&pool, "bob").await;
    follow_in(&pool, &alice, &bob, "accepted").await;
    read_hours_ago(&pool, &bob, 1).await;

    let walked = sweep(&state(&pool)).await.expect("the sweep runs");

    assert_eq!(walked, 0, "nothing is stale");
    assert!(queued(&pool).await.is_empty(), "so nothing is queued");
}

#[tokio::test]
async fn accounts_without_an_accepted_local_follow_are_left_alone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let stranger = remote(&pool, "stranger").await;
    let asked = remote(&pool, "asked").await;
    let refused = remote(&pool, "refused").await;
    let remote_pair = remote(&pool, "pair").await;
    follow_in(&pool, &alice, &asked, "pending").await;
    follow_in(&pool, &alice, &refused, "rejected").await;
    follow_in(&pool, &remote_pair, &stranger, "accepted").await;

    let walked = sweep(&state(&pool)).await.expect("the sweep runs");
    assert_eq!(walked, 0, "the accounts the sweep walks");

    assert!(
        queued(&pool).await.is_empty(),
        "no relationship, a pending or rejected follow, and a follow between two remote accounts all queue nothing"
    );
}

#[tokio::test]
async fn local_accounts_are_never_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bea = local_user(&pool, "bea").await;
    follow_in(&pool, &alice, &bea, "accepted").await;

    let walked = sweep(&state(&pool)).await.expect("the sweep runs");

    assert_eq!(walked, 0, "a local account has no remote counts");
    assert!(queued(&pool).await.is_empty(), "so nothing is queued");
}

#[tokio::test]
async fn a_deactivated_account_is_not_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = remote(&pool, "bob").await;
    follow_in(&pool, &alice, &bob, "accepted").await;
    let deactivated = sqlx::query("UPDATE users SET is_active = false WHERE id = $1")
        .bind(bob.id)
        .execute(&pool)
        .await
        .expect("the deactivation writes")
        .rows_affected();
    assert_eq!(deactivated, 1, "the account row exists");

    let walked = sweep(&state(&pool)).await.expect("the sweep runs");
    assert_eq!(walked, 0, "the accounts the sweep walks");

    assert!(queued(&pool).await.is_empty(), "no refresh would read it");
}

#[tokio::test]
async fn an_account_on_an_unreachable_host_is_not_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let down = remote_on(&pool, "down", "down.example").await;
    let up = remote(&pool, "up").await;
    follow_in(&pool, &alice, &down, "accepted").await;
    follow_in(&pool, &alice, &up, "accepted").await;
    instance::set_unreachable(&pool, "down.example", Utc::now() - TimeDelta::hours(1))
        .await
        .expect("the host is marked");

    let walked = sweep(&state(&pool)).await.expect("the sweep runs");
    assert_eq!(walked, 1, "the accounts the sweep walks");

    assert_eq!(
        queued(&pool).await,
        vec![up.id],
        "only the reachable host's account is queued"
    );
}

#[tokio::test]
async fn every_eligible_account_is_queued_once_across_pages() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let mut eligible = Vec::new();
    for index in 0..5 {
        let account = remote(&pool, &format!("acct{index}")).await;
        follow_in(&pool, &alice, &account, "accepted").await;
        eligible.push(account.id);
    }
    let fresh = remote(&pool, "fresh").await;
    follow_in(&pool, &alice, &fresh, "accepted").await;
    read_hours_ago(&pool, &fresh, 1).await;

    let walked = sweep_in_pages(&state(&pool), 2)
        .await
        .expect("the paged sweep runs");

    assert_eq!(walked, 5, "five accounts over three pages of two");
    assert_eq!(
        queued(&pool).await,
        sorted(eligible),
        "each eligible account once, the fresh one not at all"
    );
}

#[tokio::test]
async fn a_page_that_fills_exactly_is_followed_by_an_empty_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let mut eligible = Vec::new();
    for index in 0..4 {
        let account = remote(&pool, &format!("acct{index}")).await;
        follow_in(&pool, &alice, &account, "accepted").await;
        eligible.push(account.id);
    }

    let walked = sweep_in_pages(&state(&pool), 2)
        .await
        .expect("the paged sweep runs");

    assert_eq!(walked, 4, "two full pages, then an empty one");
    assert_eq!(queued(&pool).await, sorted(eligible), "all of them");
}

#[tokio::test]
async fn the_job_handler_runs_the_sweep() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = remote(&pool, "bob").await;
    follow_in(&pool, &alice, &bob, "accepted").await;

    let outcome = handle_sweep(state(&pool), FIRST_ATTEMPT, serde_json::json!({})).await;

    assert_eq!(outcome, Ok(()), "the sweep completes");
    assert_eq!(queued(&pool).await, vec![bob.id], "and queued the account");
}

#[tokio::test]
async fn a_sweep_the_database_cannot_serve_is_retried() {
    let outcome = handle_sweep(
        crate::test_support::broken_state().await,
        FIRST_ATTEMPT,
        serde_json::json!({}),
    )
    .await;

    assert!(
        matches!(outcome, Err(crate::jobs::JobError::Retry(_))),
        "a failed sweep asks for a retry: {outcome:?}"
    );
}

#[test]
fn the_sweep_is_registered_and_scheduled_daily_in_the_background() {
    assert_eq!(KIND_SWEEP, "actors.refresh_counts_sweep", "the job kind");
    let registry = crate::job_registry(&Config::for_tests());
    assert!(registry.get(KIND_SWEEP).is_some(), "it has a handler");
    let job = periodic_jobs()
        .into_iter()
        .find(|job| job.kind == KIND_SWEEP)
        .expect("the sweep is a periodic job");
    assert_eq!(job.queue, QUEUE_BACKGROUND, "slow housekeeping");
    assert_eq!(job.every, Duration::from_hours(24), "daily");
}
