//! Tests of the count refresh: what it stores, what it leaves alone, the
//! job that runs it and the inline refresh a single-account read makes.

mod hidden;

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use sqlx::PgPool;
use tokio::task::JoinHandle;

use super::{collection::count_of, *};
use crate::{
    config::Config,
    federation::fetch_actor::ACTOR_ACCEPT,
    http_client::HttpClient,
    jobs::JobError,
    models::{
        activitypub_actor::ActivityPubActorWrite,
        user::{Flag, NewUser, get_by_id, insert, set_activation, set_remote_counts},
    },
    test_fixtures::write_actor,
    test_server::{Refused, bind, origin, refused, spawn},
};

/// What a mock collection answers: its status and its JSON body.
type Reply = (StatusCode, Value);

/// The attempt a handler test runs as.
const FIRST_ATTEMPT: AttemptInfo = AttemptInfo {
    attempts: 1,
    max_attempts: 3,
};

/// The mock origin's collections and what it saw of the requests.
#[derive(Clone)]
struct Peer {
    /// The answer per collection name (`followers`, `following`, `outbox`),
    /// or per `name?page=1` for the first page of a collection; a request
    /// with no entry answers 404. `{origin}` in a body stands for the
    /// origin the request came to.
    replies: Arc<HashMap<&'static str, Reply>>,
    /// Requests answered.
    hits: Arc<AtomicUsize>,
    /// Requests that carried a `Signature` header.
    signed: Arc<AtomicUsize>,
    /// Requests that asked with exactly [`ACTOR_ACCEPT`].
    accepting: Arc<AtomicUsize>,
}

impl Peer {
    /// A peer answering `replies`.
    fn new(replies: Vec<(&'static str, Reply)>) -> Self {
        Self {
            replies: Arc::new(replies.into_iter().collect()),
            hits: Arc::default(),
            signed: Arc::default(),
            accepting: Arc::default(),
        }
    }

    /// How many requests the peer has answered.
    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

/// A 200 answer for a collection holding `total` items.
fn total(total: u64) -> Reply {
    (
        StatusCode::OK,
        json!({"type": "OrderedCollection", "totalItems": total}),
    )
}

/// The three collections of the account the issue reports: 357 followers,
/// 329 followed, 30993 posts.
fn busy_account() -> Vec<(&'static str, Reply)> {
    vec![
        ("followers", total(357)),
        ("following", total(329)),
        ("outbox", total(30993)),
    ]
}

/// Serves the collection named by the path.
async fn collection(
    State(peer): State<Peer>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let _hits = peer.hits.fetch_add(1, Ordering::SeqCst);
    if headers.contains_key("signature") {
        let _signed = peer.signed.fetch_add(1, Ordering::SeqCst);
    }
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok());
    if accept == Some(ACTOR_ACCEPT) {
        let _accepting = peer.accepting.fetch_add(1, Ordering::SeqCst);
    }
    let key = match query.get("page") {
        Some(page) => format!("{name}?page={page}"),
        None => name,
    };
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    match peer.replies.get(key.as_str()) {
        Some((status, body)) => (
            *status,
            [(header::CONTENT_TYPE, "application/activity+json")],
            body.to_string()
                .replace("{origin}", &format!("http://{host}")),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The state under test: a client that may reach the loopback mock.
fn state(pool: PgPool) -> AppState {
    AppState {
        http_client: HttpClient::new_for_tests("Wired (https://test.example)"),
        ..AppState::for_tests(pool, Config::for_tests())
    }
}

/// A remote account `bob` whose collections are under `base`.
async fn remote_bob(pool: &PgPool, base: &str) -> User {
    let ap_id = format!("{base}/users/bob");
    let authority = base.trim_start_matches("http://").to_owned();
    let user = insert(
        pool,
        &NewUser {
            nickname: format!("bob@{authority}"),
            ap_id: ap_id.clone(),
            domain: Some(authority),
            ..NewUser::default()
        },
    )
    .await
    .expect("the remote fixture inserts");
    let _row = write_actor(
        pool,
        &ActivityPubActorWrite {
            followers_url: Some(format!("{ap_id}/followers")),
            following_url: Some(format!("{ap_id}/following")),
            outbox: Some(format!("{ap_id}/outbox")),
            ..ActivityPubActorWrite::bare(user.id)
        },
    )
    .await;
    user
}

/// A running mock, the state talking to it and the account it hosts.
struct Fixture {
    /// The state under test.
    state: AppState,
    /// The mirror of the mock's `bob`.
    user: User,
    /// The mock's counters.
    peer: Peer,
    /// The task serving the mock.
    server: JoinHandle<()>,
    /// The port an unreachable `bob` lives on, held so no other test's mock
    /// can answer there.
    _refused: Option<Refused>,
}

impl Fixture {
    /// Starts a mock answering `replies` and mirrors its `bob`.
    async fn start(pool: &PgPool, replies: Vec<(&'static str, Reply)>) -> Self {
        let listener = bind().await;
        let base = origin(&listener);
        let peer = Peer::new(replies);
        let server = spawn(
            listener,
            Router::new()
                .route("/users/bob/{collection}", get(collection))
                .with_state(peer.clone()),
        );
        let user = remote_bob(pool, &base).await;
        Self {
            state: state(pool.clone()),
            user,
            peer,
            server,
            _refused: None,
        }
    }

    /// A mirror of `bob` whose host refuses connections: its port is held
    /// bound with nothing listening for as long as the fixture lives.
    async fn unreachable(pool: &PgPool) -> Self {
        let dead = refused();
        let user = remote_bob(pool, &dead.origin()).await;
        Self {
            state: state(pool.clone()),
            user,
            peer: Peer::new(Vec::new()),
            server: tokio::spawn(async {}),
            _refused: Some(dead),
        }
    }

    /// The mirror as stored now.
    async fn stored(&self) -> User {
        get_by_id(&self.state.db, self.user.id)
            .await
            .expect("the user reads")
            .expect("the user is stored")
    }

    /// Runs `statement` binding the account's id, expecting one row changed.
    async fn change(&self, statement: &'static str) {
        let changed = sqlx::query(statement)
            .bind(self.user.id)
            .execute(&self.state.db)
            .await
            .expect("the change applies")
            .rows_affected();
        assert_eq!(changed, 1, "the change hit the one account row");
    }

    /// Stops the mock.
    fn finish(self) -> Peer {
        self.server.abort();
        self.peer
    }
}

/// The ids of the refresh jobs queued, by their `user_id` argument.
async fn queued_refreshes(pool: &PgPool) -> Vec<(String, Value, Option<String>)> {
    sqlx::query_as::<_, (String, Value, Option<String>)>(
        "SELECT queue, args, unique_key FROM jobs WHERE kind = $1 ORDER BY inserted_at",
    )
    .bind(KIND_REFRESH)
    .fetch_all(pool)
    .await
    .expect("the job queue reads")
}

#[tokio::test]
async fn the_totals_of_the_three_collections_are_stored_with_the_read_time() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(db.pool(), busy_account()).await;

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");

    let stored = fixture.stored().await;
    let peer = fixture.finish();
    assert_eq!(stored.remote_followers_count, Some(357), "followers");
    assert_eq!(stored.remote_following_count, Some(329), "following");
    assert_eq!(stored.remote_statuses_count, Some(30993), "posts");
    assert!(
        stored.remote_counts_fetched_at.is_some(),
        "the read time is stamped"
    );
    assert_eq!(
        (
            stored.followers_count,
            stored.following_count,
            stored.statuses_count
        ),
        (0, 0, 0),
        "what this instance has seen is left alone"
    );
    assert_eq!(peer.hit_count(), 3, "one request per collection");
    assert_eq!(peer.signed.load(Ordering::SeqCst), 3, "each one signed");
    assert_eq!(
        peer.accepting.load(Ordering::SeqCst),
        3,
        "each one asking for ActivityPub JSON"
    );
}

#[tokio::test]
async fn a_refused_or_unreadable_collection_is_null_and_the_others_are_kept() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(
        db.pool(),
        vec![
            (
                "followers",
                (StatusCode::FORBIDDEN, json!({"error": "hidden"})),
            ),
            ("following", total(329)),
            (
                "outbox",
                (StatusCode::OK, json!({"type": "OrderedCollection"})),
            ),
        ],
    )
    .await;

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");

    let stored = fixture.stored().await;
    let _peer = fixture.finish();
    assert_eq!(stored.remote_followers_count, None, "a 403 is unknown");
    assert_eq!(stored.remote_following_count, Some(329), "the readable one");
    assert_eq!(
        stored.remote_statuses_count, None,
        "no totalItems is unknown"
    );
    assert!(stored.remote_counts_fetched_at.is_some(), "still stamped");
}

#[tokio::test]
async fn an_absent_collection_clears_the_count_it_had() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let fixture = Fixture::start(&pool, vec![("outbox", total(5))]).await;
    let earlier = RemoteCounts {
        followers: Some(10),
        following: Some(20),
        statuses: Some(30),
        ..RemoteCounts::default()
    };
    set_remote_counts(&pool, fixture.user.id, earlier)
        .await
        .expect("the earlier counts store");
    fixture
        .change("UPDATE activitypub_actors SET following_url = NULL WHERE user_id = $1")
        .await;

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");

    let stored = fixture.stored().await;
    let peer = fixture.finish();
    assert_eq!(stored.remote_followers_count, None, "a 404 clears it");
    assert_eq!(stored.remote_following_count, None, "no url clears it");
    assert_eq!(stored.remote_statuses_count, Some(5), "the new total");
    assert_eq!(peer.hit_count(), 2, "the absent url was not requested");
}

#[tokio::test]
async fn a_collection_on_another_origin_is_not_read() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(db.pool(), busy_account()).await;
    fixture
        .change(
            "UPDATE activitypub_actors SET followers_url = 'https://elsewhere.example/f' \
             WHERE user_id = $1",
        )
        .await;

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");

    let stored = fixture.stored().await;
    let peer = fixture.finish();
    assert_eq!(
        stored.remote_followers_count, None,
        "not the actor's to say"
    );
    assert_eq!(stored.remote_following_count, Some(329), "the rest is read");
    assert_eq!(peer.hit_count(), 2, "nothing was sent to the other origin");
}

#[test]
fn only_a_non_negative_integer_that_fits_is_a_count() {
    for (document, expected) in [
        (json!({"totalItems": 0}), Some(0)),
        (json!({"totalItems": 357}), Some(357)),
        (json!({"totalItems": 2_147_483_647_u64}), Some(i32::MAX)),
        (json!({"totalItems": 2_147_483_648_u64}), None),
        (json!({"totalItems": -1}), None),
        (json!({"totalItems": 3.5}), None),
        (json!({"totalItems": "12"}), None),
        (json!({"totalItems": null}), None),
        (json!({"type": "OrderedCollection"}), None),
    ] {
        assert_eq!(count_of(&document), expected, "{document}");
    }
}

#[tokio::test]
async fn a_local_account_is_neither_fetched_nor_written() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(db.pool(), busy_account()).await;
    fixture
        .change("UPDATE users SET local = true WHERE id = $1")
        .await;

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");

    let stored = fixture.stored().await;
    let peer = fixture.finish();
    assert_eq!(peer.hit_count(), 0, "nothing was fetched");
    assert!(
        stored.remote_followers_count.is_none(),
        "nothing was stored"
    );
    assert!(stored.remote_counts_fetched_at.is_none(), "nor stamped");
}

#[tokio::test]
async fn a_deactivated_account_is_neither_fetched_nor_written() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let fixture = Fixture::start(&pool, busy_account()).await;
    set_activation(&pool, fixture.user.id, false)
        .await
        .expect("the account deactivates");

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");

    let stored = fixture.stored().await;
    let peer = fixture.finish();
    assert_eq!(peer.hit_count(), 0, "nothing was fetched");
    assert!(
        stored.remote_counts_fetched_at.is_none(),
        "nothing was stored"
    );
}

#[tokio::test]
async fn an_unreachable_host_is_not_asked() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let fixture = Fixture::start(&pool, busy_account()).await;
    instance::set_unreachable(&pool, "127.0.0.1", Utc::now() - TimeDelta::minutes(1))
        .await
        .expect("the host is marked");

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("the refresh runs");

    let stored = fixture.stored().await;
    let peer = fixture.finish();
    assert_eq!(peer.hit_count(), 0, "nothing was fetched");
    assert!(
        stored.remote_counts_fetched_at.is_none(),
        "nothing was stored"
    );
}

#[tokio::test]
async fn an_account_that_is_not_stored_or_has_no_actor_row_is_left_alone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let fixture = Fixture::start(&pool, busy_account()).await;
    refresh(&fixture.state, Uuid::now_v7())
        .await
        .expect("an unknown id is not an error");
    fixture
        .change("DELETE FROM activitypub_actors WHERE user_id = $1")
        .await;

    refresh(&fixture.state, fixture.user.id)
        .await
        .expect("an account without an actor row is not an error");

    let stored = fixture.stored().await;
    let peer = fixture.finish();
    assert_eq!(peer.hit_count(), 0, "nothing was fetched");
    assert!(
        stored.remote_counts_fetched_at.is_none(),
        "nothing was stored"
    );
}

/// The stored counts and stamp a failed refresh must leave as they were.
async fn assert_kept(fixture: &Fixture, earlier: &User) {
    let stored = fixture.stored().await;
    assert_eq!(
        (
            stored.remote_followers_count,
            stored.remote_following_count,
            stored.remote_statuses_count,
            stored.remote_counts_fetched_at
        ),
        (
            Some(10),
            Some(20),
            Some(30),
            earlier.remote_counts_fetched_at
        ),
        "the counts and the stamp are as they were"
    );
}

/// Stores counts 10 / 20 / 30 and returns the account as it then is.
async fn with_earlier_counts(fixture: &Fixture) -> User {
    let earlier = RemoteCounts {
        followers: Some(10),
        following: Some(20),
        statuses: Some(30),
        ..RemoteCounts::default()
    };
    set_remote_counts(&fixture.state.db, fixture.user.id, earlier)
        .await
        .expect("the earlier counts store");
    fixture.stored().await
}

#[tokio::test]
async fn a_peer_that_cannot_be_reached_keeps_the_counts_and_fails_the_refresh() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::unreachable(db.pool()).await;
    let earlier = with_earlier_counts(&fixture).await;

    let outcome = refresh(&fixture.state, fixture.user.id).await;

    assert!(
        matches!(&outcome, Err(AppError::BadGateway(_))),
        "a transport failure is an error: {outcome:?}"
    );
    assert_kept(&fixture, &earlier).await;
}

#[tokio::test]
async fn a_server_error_keeps_the_counts_and_fails_the_refresh() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(
        db.pool(),
        vec![
            ("followers", total(1)),
            ("following", (StatusCode::INTERNAL_SERVER_ERROR, json!({}))),
            ("outbox", total(3)),
        ],
    )
    .await;
    let earlier = with_earlier_counts(&fixture).await;

    let outcome = refresh(&fixture.state, fixture.user.id).await;

    assert!(
        matches!(&outcome, Err(AppError::BadGateway(_))),
        "a 500 is an error: {outcome:?}"
    );
    assert_kept(&fixture, &earlier).await;
    let _peer = fixture.finish();
}

#[tokio::test]
async fn needs_refresh_is_for_remote_accounts_with_missing_or_old_counts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(db.pool(), Vec::new()).await;
    let now = Utc::now();
    let mut user = fixture.user.clone();
    let _peer = fixture.finish();

    assert!(needs_refresh(&user, now), "never read");
    user.remote_counts_fetched_at = Some(now - TimeDelta::hours(25));
    assert!(needs_refresh(&user, now), "read more than a day ago");
    user.remote_counts_fetched_at = Some(now - TimeDelta::hours(23));
    assert!(!needs_refresh(&user, now), "read within the day");
    user.remote_counts_fetched_at = None;
    user.local = Flag::new(true);
    assert!(
        !needs_refresh(&user, now),
        "a local account never needs one"
    );
    user.local = Flag::new(false);
    user.is_active = Flag::new(false);
    assert!(!needs_refresh(&user, now), "nor a deactivated one");
}

#[tokio::test]
async fn the_job_refreshes_the_account_it_names() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(db.pool(), busy_account()).await;

    handle(
        fixture.state.clone(),
        FIRST_ATTEMPT,
        json!({"user_id": fixture.user.id}),
    )
    .await
    .expect("the job runs");

    let stored = fixture.stored().await;
    let _peer = fixture.finish();
    assert_eq!(
        stored.remote_followers_count,
        Some(357),
        "the counts landed"
    );
}

#[tokio::test]
async fn the_job_discards_bad_arguments_and_retries_a_failed_refresh() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::unreachable(db.pool()).await;

    for args in [json!({}), json!({"user_id": "not-a-uuid"})] {
        let outcome = handle(fixture.state.clone(), FIRST_ATTEMPT, args).await;
        assert!(
            matches!(&outcome, Err(JobError::Discard(_))),
            "unusable arguments are discarded: {outcome:?}"
        );
    }
    let failed = handle(
        fixture.state.clone(),
        FIRST_ATTEMPT,
        json!({"user_id": fixture.user.id}),
    )
    .await;
    assert!(
        matches!(&failed, Err(JobError::Retry(_))),
        "a refresh that fails is retried: {failed:?}"
    );
}

#[tokio::test]
async fn a_burst_of_requests_queues_one_background_job() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state(db.pool().clone());
    let user_id = Uuid::now_v7();

    enqueue_refresh(&state, user_id).await;
    enqueue_refresh(&state, user_id).await;

    let queued = queued_refreshes(&state.db).await;
    assert_eq!(
        queued,
        vec![(
            QUEUE_BACKGROUND.to_owned(),
            json!({"user_id": user_id}),
            Some(format!("refresh_counts:{user_id}")),
        )],
        "one job on the background queue under the account's key"
    );
}

#[tokio::test]
async fn a_stale_read_refreshes_inline_and_returns_the_new_counts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(db.pool(), busy_account()).await;
    set_remote_counts(&fixture.state.db, fixture.user.id, RemoteCounts::default())
        .await
        .expect("the old read stores");
    fixture
        .change(
            "UPDATE users SET remote_counts_fetched_at = now() - interval '2 days' WHERE id = $1",
        )
        .await;
    let found = fixture.stored().await;

    let shown = refreshed_for_read(&fixture.state, found).await;

    let peer = fixture.finish();
    assert_eq!(shown.remote_followers_count, Some(357), "the new counts");
    assert_eq!(peer.hit_count(), 3, "the collections were read");
}

#[tokio::test]
async fn a_fresh_read_fetches_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(db.pool(), busy_account()).await;
    let _earlier = with_earlier_counts(&fixture).await;
    fixture
        .change(
            "UPDATE users SET remote_counts_fetched_at = now() - interval '1 hour' WHERE id = $1",
        )
        .await;
    let found = fixture.stored().await;

    let shown = refreshed_for_read(&fixture.state, found).await;

    let peer = fixture.finish();
    assert_eq!(shown.remote_followers_count, Some(10), "the stored counts");
    assert_eq!(peer.hit_count(), 0, "nothing was fetched");
    assert!(
        queued_refreshes(db.pool()).await.is_empty(),
        "and nothing was queued"
    );
}

#[tokio::test]
async fn a_failed_inline_refresh_answers_with_the_stored_counts_and_queues_the_job() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::unreachable(db.pool()).await;
    let earlier = with_earlier_counts(&fixture).await;
    fixture
        .change(
            "UPDATE users SET remote_counts_fetched_at = now() - interval '2 days' WHERE id = $1",
        )
        .await;
    let found = fixture.stored().await;
    assert_ne!(
        found.remote_counts_fetched_at, earlier.remote_counts_fetched_at,
        "the account is stale now"
    );

    let shown = refreshed_for_read(&fixture.state, found.clone()).await;
    let again = refreshed_for_read(&fixture.state, found).await;

    assert_eq!(shown.remote_followers_count, Some(10), "what is stored");
    assert_eq!(again.remote_followers_count, Some(10), "every time");
    let queued = queued_refreshes(&fixture.state.db).await;
    assert_eq!(queued.len(), 1, "one job, however many reads asked");
    assert_eq!(
        queued.first().map(|row| row.1.clone()),
        Some(json!({"user_id": fixture.user.id})),
        "for this account"
    );
}

#[tokio::test]
async fn a_local_account_is_never_refreshed_for_a_read() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let fixture = Fixture::start(db.pool(), busy_account()).await;
    fixture
        .change("UPDATE users SET local = true WHERE id = $1")
        .await;
    let found = fixture.stored().await;

    let shown = refreshed_for_read(&fixture.state, found).await;

    let peer = fixture.finish();
    assert!(shown.remote_followers_count.is_none(), "untouched");
    assert_eq!(peer.hit_count(), 0, "nothing was fetched");
}
