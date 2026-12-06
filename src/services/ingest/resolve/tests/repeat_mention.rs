//! Repeated mentions of an unknown actor that never answers: the first note
//! pays the lookup, the notes after it inside the window skip it, and an href
//! over the per-note cap is never stamped.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use sqlx::PgPool;
use tokio::sync::{mpsc, oneshot};

use super::resolve_mentions_within;
use crate::{
    http_client::HttpClient,
    services::ingest::{MAX_MENTION_LOOKUPS, test_support::app_state},
    state::AppState,
    test_server::{bind, origin, spawn},
};

/// The injected lookup timeout, small enough that no test waits on it.
const TEST_TIMEOUT: Duration = Duration::from_millis(40);

/// A wait long enough for a fast mock to answer, for the tests that need the
/// lookups to finish.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// The failsafe on waiting for the mock to see a request.
const ARRIVAL_FAILSAFE: Duration = Duration::from_secs(20);

/// The test state with a client whose SSRF guard is off, so it reaches the
/// loopback mock.
fn loopback_state(pool: &PgPool) -> AppState {
    AppState {
        http_client: HttpClient::new_for_tests("Wired (https://test.example)"),
        ..app_state(pool)
    }
}

/// The stalling peer's state.
#[derive(Clone)]
struct Stall {
    /// How many requests the actor arm has received.
    hits: Arc<AtomicUsize>,
    /// Signalled on every request, so a test can await the arrival.
    arrived: mpsc::UnboundedSender<usize>,
    /// The receiver the actor arm waits on; taken by the first request.
    gate: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
}

/// The actor arm: counts the request, then waits on the gate the test holds
/// shut, so it never answers in time.
async fn gone_actor(State(stall): State<Stall>) -> StatusCode {
    let earlier = stall.hits.fetch_add(1, Ordering::SeqCst);
    let _unheard: bool = stall.arrived.send(earlier).is_err();
    let gate = stall.gate.lock().await.take();
    if let Some(receiver) = gate {
        let _released: bool = receiver.await.is_err();
    }
    StatusCode::NOT_FOUND
}

#[tokio::test]
async fn a_repeat_mention_of_a_silent_actor_is_fetched_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = loopback_state(&pool);
    let (arrived, mut arrivals) = mpsc::unbounded_channel::<usize>();
    let (release, gate) = oneshot::channel::<()>();
    let stall = Stall {
        hits: Arc::new(AtomicUsize::new(0)),
        arrived,
        gate: Arc::new(tokio::sync::Mutex::new(Some(gate))),
    };
    let hits = Arc::clone(&stall.hits);
    let listener = bind().await;
    let base = origin(&listener);
    let server = spawn(
        listener,
        Router::new()
            .route("/users/gone", get(gone_actor))
            .with_state(stall),
    );
    let href = format!("{base}/users/gone");

    let first = resolve_mentions_within(&state, std::slice::from_ref(&href), TEST_TIMEOUT)
        .await
        .expect("a silent mention is no ingestion failure");
    let second = resolve_mentions_within(&state, std::slice::from_ref(&href), TEST_TIMEOUT)
        .await
        .expect("a repeated silent mention is no ingestion failure");

    assert!(first.is_empty(), "the first mention dropped: {first:?}");
    assert!(second.is_empty(), "the second mention dropped: {second:?}");
    let arrival = tokio::time::timeout(ARRIVAL_FAILSAFE, arrivals.recv())
        .await
        .expect("the first lookup reached the peer");
    assert_eq!(arrival, Some(0), "the peer saw the first request");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the second note did not fetch the actor again"
    );
    drop(release);
    server.abort();
}

/// The cap-edge peer's state: the requests each actor path received.
#[derive(Clone, Default)]
struct Counting {
    /// Requests seen per actor name.
    seen: Arc<Mutex<BTreeMap<String, usize>>>,
}

impl Counting {
    /// How many requests `name` has received.
    fn hits(&self, name: &str) -> usize {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .copied()
            .unwrap_or(0)
    }

    /// Counts one request for `name`.
    fn record(&self, name: String) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = seen.entry(name).or_insert(0);
        *entry = entry.saturating_add(1);
        drop(seen);
    }
}

/// The actor arm: counts the request per name and answers `404` at once.
async fn counted_actor(State(counting): State<Counting>, Path(name): Path<String>) -> StatusCode {
    counting.record(name);
    StatusCode::NOT_FOUND
}

#[tokio::test]
async fn an_href_over_the_cap_is_not_stamped_and_fetches_later() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = loopback_state(&pool);
    let counting = Counting::default();
    let listener = bind().await;
    let base = origin(&listener);
    let server = spawn(
        listener,
        Router::new()
            .route("/users/{name}", get(counted_actor))
            .with_state(counting.clone()),
    );
    let names: Vec<String> = (0..=MAX_MENTION_LOOKUPS)
        .map(|index| format!("capped{index}"))
        .collect();
    let hrefs: Vec<String> = names
        .iter()
        .map(|name| format!("{base}/users/{name}"))
        .collect();
    let last_name = names.last().expect("the note has mentions");
    let last_href = hrefs.last().expect("the note has mentions");

    let first = resolve_mentions_within(&state, &hrefs, ANSWER_TIMEOUT)
        .await
        .expect("unresolved mentions are no ingestion failure");
    assert!(first.is_empty(), "no mention resolved: {first:?}");
    assert!(
        names
            .iter()
            .take(MAX_MENTION_LOOKUPS)
            .all(|name| counting.hits(name) >= 1),
        "the first {MAX_MENTION_LOOKUPS} hrefs were fetched"
    );
    assert_eq!(
        counting.hits(last_name),
        0,
        "the href over the cap was not fetched"
    );

    let second = resolve_mentions_within(&state, std::slice::from_ref(last_href), ANSWER_TIMEOUT)
        .await
        .expect("an unresolved mention is no ingestion failure");
    assert!(second.is_empty(), "the mention stays text: {second:?}");
    assert_eq!(
        counting.hits(last_name),
        1,
        "the href over the cap was never stamped, so a later note fetches it"
    );
    server.abort();
}
