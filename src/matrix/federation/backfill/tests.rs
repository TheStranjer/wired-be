//! Tests of the outbound backfill against mock servers, over the remote room of the rig.

use std::{sync::Arc, time::Duration};

use futures::poll;
use serde_json::json;
use tokio::time::timeout;
use url::form_urlencoded;

use super::{
    Outcome, backfill_room,
    rig::{World, json_of, world},
};
use crate::models::{
    matrix_destination::{self, Failure},
    matrix_event::{self, MatrixEvent},
    matrix_state_group::{self, StateAt},
};

/// The real-time ceiling on a wait: a failsafe, never a delay.
const FAILSAFE: Duration = Duration::from_secs(30);

/// A room whose oldest events this server has never held, over `servers` mock servers.
async fn forgotten(servers: usize) -> World {
    let world = world(servers).await;
    world.forget(world.oldest()).await;
    world
}

/// `text` percent-encoded the way a query value is.
fn encoded(text: &str) -> String {
    form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

/// The stored row of the event `event_id`.
async fn row(world: &World, event_id: &str) -> Option<MatrixEvent> {
    matrix_event::get(world.db.pool(), event_id)
        .await
        .expect("the event reads")
}

/// How many events of the room are stored.
async fn stored_count(world: &World) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_events WHERE room_id = $1")
        .bind(&world.room_id)
        .fetch_one(world.db.pool())
        .await
        .expect("the events count")
}

/// Runs the backfill of the room on the local server.
async fn run(world: &World) -> Outcome {
    backfill_room(&world.local, &world.room_id, i64::MAX)
        .await
        .expect("the backfill runs")
}

/// What persisting the forgotten events as a whole gives.
fn all_forgotten(world: &World) -> Outcome {
    Outcome {
        fetched: world.history.len(),
        persisted: world.oldest().len(),
        waited: false,
    }
}

/// The oldest events come back as backfilled events, and the room's present is untouched.
#[tokio::test]
async fn the_start_of_a_joined_room_is_backfilled() {
    let world = forgotten(1).await;
    world.serve_backfill(0, &world.history_newest_first());
    let pool = world.db.pool();
    let extremities = matrix_event::forward_extremities(pool, &world.room_id)
        .await
        .expect("the extremities read");

    let outcome = run(&world).await;

    assert_eq!(outcome, all_forgotten(&world), "every old event is stored");
    for pdu in world.oldest() {
        let stored = row(&world, &pdu.event_id)
            .await
            .expect("the event is stored again");
        assert!(stored.stream_ordering < 0, "a backfilled position");
        assert_eq!(stored.topological_ordering, pdu.depth, "ordered by depth");
        assert!(
            !stored.outlier && !stored.soft_failed && stored.rejected_reason.is_none(),
            "{} is a regular, accepted event",
            pdu.event_id
        );
    }
    assert_eq!(
        matrix_event::forward_extremities(pool, &world.room_id)
            .await
            .expect("the extremities read"),
        extremities,
        "backfill does not move the room's present"
    );
    let seen = world.mock_of(0).seen();
    assert_eq!(seen.len(), 1, "one request: {seen:?}");
    let request = seen.first().expect("a request");
    assert!(
        request.contains("/_matrix/federation/v1/backfill/"),
        "the backfill endpoint: {request}"
    );
    assert!(
        request.contains(&format!("v={}", encoded(&world.local_join.event_id))),
        "asked from the oldest event held, whose prev is missing: {request}"
    );
    assert!(request.contains("limit=100"), "a hundred events: {request}");
}

/// Backfilling again finds nothing to fetch.
#[tokio::test]
async fn a_complete_history_is_not_asked_for() {
    let world = forgotten(1).await;
    world.serve_backfill(0, &world.history_newest_first());
    let first = run(&world).await;
    assert_eq!(first.persisted, world.oldest().len(), "the first fills it");

    let second = run(&world).await;

    assert_eq!(second, Outcome::default(), "nothing is left to fill");
    assert_eq!(world.mock_of(0).hits(), 1, "no second request was made");
}

/// A room that was never missing events asks nobody.
#[tokio::test]
async fn a_room_with_no_gap_asks_nobody() {
    let world = world(1).await;

    let outcome = run(&world).await;

    assert_eq!(outcome, Outcome::default(), "nothing was done");
    assert_eq!(world.mock_of(0).hits(), 0, "no request");
}

/// With federation off nothing is sent.
#[tokio::test]
async fn nothing_is_sent_when_federation_is_off() {
    let world = forgotten(1).await;
    world.serve_backfill(0, &world.history_newest_first());
    let mut config = (*world.local.config).clone();
    config.matrix.federation = false.into();
    let mut off = world.local.clone();
    off.config = Arc::new(config);

    let outcome = backfill_room(&off, &world.room_id, i64::MAX)
        .await
        .expect("the backfill runs");

    assert_eq!(outcome, Outcome::default(), "nothing was done");
    assert_eq!(world.mock_of(0).hits(), 0, "no request");
}

/// A server that cannot give the history is logged, and the room stays as it was.
#[tokio::test]
async fn a_server_with_no_answer_changes_nothing() {
    let world = forgotten(1).await;
    let before = stored_count(&world).await;

    let outcome = run(&world).await;

    assert_eq!(outcome, Outcome::default(), "nothing was fetched");
    assert_eq!(world.mock_of(0).hits(), 1, "the server was asked");
    assert_eq!(stored_count(&world).await, before, "nothing was stored");
}

/// The next server is asked when the first gives nothing.
#[tokio::test]
async fn the_next_server_is_asked_when_the_first_fails() {
    let world = forgotten(2).await;
    world.serve_backfill(1, &world.history_newest_first());

    let outcome = run(&world).await;

    assert_eq!(
        outcome,
        all_forgotten(&world),
        "the second server filled it"
    );
    assert_eq!(
        world.mock_of(0).hits(),
        1,
        "the oldest member was asked first"
    );
    assert_eq!(world.mock_of(1).hits(), 1, "and the next one second");
}

/// A server that is backing off is not asked at all.
#[tokio::test]
async fn servers_that_are_backing_off_are_skipped() {
    let world = forgotten(2).await;
    world.serve_backfill(0, &world.history_newest_first());
    world.serve_backfill(1, &world.history_newest_first());
    let failure = Failure {
        at_ms: chrono::Utc::now().timestamp_millis(),
        retry_interval_ms: 3_600_000,
    };
    matrix_destination::record_failure(world.db.pool(), world.name_of(0), failure)
        .await
        .expect("the failure is recorded");

    let outcome = run(&world).await;

    assert_eq!(outcome, all_forgotten(&world), "the other server filled it");
    assert_eq!(world.mock_of(0).hits(), 0, "the first was skipped");
    assert_eq!(world.mock_of(1).hits(), 1, "the second was asked");
}

/// Events that do not verify are dropped, and the others are stored.
#[tokio::test]
async fn events_that_fail_verification_are_dropped() {
    let world = forgotten(1).await;
    let mut pdus = world.history_newest_first();
    let mut forged = json_of(world.history.get(5).expect("a message"));
    forged["origin_server_ts"] = json!(5);
    pdus.insert(0, forged);
    world.serve_backfill(0, &pdus);
    let before = stored_count(&world).await;

    let outcome = run(&world).await;

    assert_eq!(
        outcome,
        all_forgotten(&world),
        "the forged copy is not counted as fetched"
    );
    assert_eq!(
        stored_count(&world).await,
        before + i64::try_from(world.oldest().len()).expect("a small count"),
        "only the genuine events were stored"
    );
}

/// An event whose prevs have no state is stored with the state its server gives for it.
#[tokio::test]
async fn the_oldest_event_gets_its_state_from_the_server() {
    let world = forgotten(1).await;
    let older = world.history.get(5).expect("the second message");
    let newer = world.history.get(6).expect("the third message");
    world.serve_backfill(0, &[json_of(newer), json_of(older)]);
    let state: Vec<_> = world.history.iter().take(4).map(json_of).collect();
    world.serve_state(0, &state);

    let outcome = run(&world).await;

    assert_eq!(
        outcome,
        Outcome {
            fetched: 2,
            persisted: 2,
            waited: false,
        },
        "both messages are stored"
    );
    let stored = row(&world, &older.event_id).await.expect("stored");
    assert!(
        stored.stream_ordering < 0 && !stored.outlier && stored.rejected_reason.is_none(),
        "the older message is an accepted backfilled event"
    );
    let create = world.history.first().expect("the create event");
    let held = row(&world, &create.event_id)
        .await
        .expect("the state is held");
    assert!(held.outlier, "the state events are kept as outliers");
    let mut conn = world.db.pool().acquire().await.expect("a connection");
    let after = matrix_state_group::state_for_event(&mut conn, &older.event_id, StateAt::After)
        .await
        .expect("the state reads")
        .expect("the state is recorded");
    assert_eq!(after.len(), 4, "the room's four state events");
    let requests = world.mock_of(0).seen();
    assert_eq!(
        requests.len(),
        2,
        "the history, then the state: {requests:?}"
    );
    let state_request = requests.get(1).expect("a second request");
    assert!(
        state_request.contains("/state/")
            && state_request.contains(&format!("event_id={}", encoded(&older.event_id))),
        "the state at the oldest event was asked for: {state_request}"
    );
}

/// A second backfill of a room waits for the one running instead of fetching again.
#[tokio::test]
async fn a_running_backfill_is_waited_for() {
    let world = forgotten(1).await;
    world.serve_backfill(0, &world.history_newest_first());
    let claim = world.matrix().backfills.try_claim(&world.room_id);
    assert!(claim.is_some(), "the room is claimed");
    let mut waiting = Box::pin(backfill_room(&world.local, &world.room_id, i64::MAX));
    assert!(
        poll!(waiting.as_mut()).is_pending(),
        "the second backfill waits while the room is claimed"
    );

    drop(claim);

    let outcome = timeout(FAILSAFE, waiting)
        .await
        .expect("the waiter is woken")
        .expect("the backfill runs");
    assert_eq!(
        outcome,
        Outcome {
            waited: true,
            ..Outcome::default()
        },
        "it only waited"
    );
    assert_eq!(world.mock_of(0).hits(), 0, "it fetched nothing itself");
    assert_eq!(run(&world).await, all_forgotten(&world), "a free room runs");
}

/// Two backfills at once make one fetch.
#[tokio::test]
async fn two_backfills_at_once_fetch_once() {
    let world = forgotten(1).await;
    world.serve_backfill(0, &world.history_newest_first());

    let (first, second) = tokio::join!(
        backfill_room(&world.local, &world.room_id, i64::MAX),
        backfill_room(&world.local, &world.room_id, i64::MAX)
    );

    let (first, second) = (
        first.expect("the first runs"),
        second.expect("the second runs"),
    );
    assert_eq!(
        first.persisted + second.persisted,
        world.oldest().len(),
        "the events were stored once"
    );
    assert_eq!(
        usize::from(first.waited) + usize::from(second.waited),
        1,
        "one of them waited for the other"
    );
    assert_eq!(world.mock_of(0).hits(), 1, "one request in all");
}
