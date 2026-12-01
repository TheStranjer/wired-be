//! Tests of asking other servers for the event nearest a timestamp, over the rig's remote room.

use std::sync::Arc;

use serde_json::json;

use super::{
    pull_event_for_timestamp,
    rig::{World, json_of, world},
};
use crate::{
    matrix::timestamp_query::Lookup,
    models::matrix_event::{self, Direction, MatrixEvent},
};

/// The instant the rig stamps every event with.
const WHEN: i64 = 1_700_000_000_123;

/// The number of the message the remote server names.
const NAMED: usize = 5;

/// A room whose oldest events this server has never held, over `servers` mock servers.
async fn forgotten(servers: usize) -> World {
    let world = world(servers).await;
    world.forget(world.oldest()).await;
    world
}

/// A lookup of the first event after the timestamp 0.
const fn first_event() -> Lookup {
    Lookup {
        ts: 0,
        direction: Direction::Forwards,
    }
}

/// Makes server number `server` name the room's event number `index`, and serve it and its state.
fn name_event(world: &World, server: usize, index: usize) {
    let named = world.history.get(index).expect("the room has that event");
    let answer = json!({"event_id": named.event_id, "origin_server_ts": WHEN});
    world.mock_of(server).serve("/timestamp_to_event/", answer);
    let transaction = json!({
        "origin": world.name_of(server),
        "origin_server_ts": WHEN,
        "pdus": [json_of(named)],
    });
    world.mock_of(server).serve("/event/", transaction);
    let state: Vec<_> = world.history.iter().take(4).map(json_of).collect();
    world.serve_state(server, &state);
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

/// The event the server names is fetched, verified and stored as a backfilled event.
#[tokio::test]
async fn the_named_event_is_fetched_and_stored() {
    let world = forgotten(1).await;
    name_event(&world, 0, NAMED);
    let named = world.history.get(NAMED).expect("the named event");
    assert!(row(&world, &named.event_id).await.is_none(), "not held yet");

    let stored = pull_event_for_timestamp(&world.local, &world.room_id, first_event())
        .await
        .expect("the lookup runs");

    assert!(stored, "an event was stored");
    let held = row(&world, &named.event_id).await.expect("it is stored");
    assert!(
        held.stream_ordering < 0 && !held.outlier && held.rejected_reason.is_none(),
        "an accepted, backfilled event"
    );
    let seen = world.mock_of(0).seen();
    let asked = seen.first().expect("a request");
    assert!(
        asked.contains("/_matrix/federation/v1/timestamp_to_event/")
            && asked.contains("ts=0")
            && asked.contains("dir=f"),
        "the timestamp endpoint was asked first: {asked}"
    );
    assert!(
        seen.iter().any(|request| request.contains("/v1/event/")),
        "the event was fetched: {seen:?}"
    );
}

/// An event this server already holds is not fetched again.
#[tokio::test]
async fn an_event_already_held_is_left_alone() {
    let world = world(1).await;
    name_event(&world, 0, NAMED);
    let before = stored_count(&world).await;

    let stored = pull_event_for_timestamp(&world.local, &world.room_id, first_event())
        .await
        .expect("the lookup runs");

    assert!(!stored, "nothing new was stored");
    assert_eq!(stored_count(&world).await, before, "the room is as it was");
    assert_eq!(world.mock_of(0).hits(), 1, "only the lookup was asked");
}

/// A server that names nothing leaves the room as it was.
#[tokio::test]
async fn a_server_with_no_answer_stores_nothing() {
    let world = forgotten(1).await;
    let before = stored_count(&world).await;

    let stored = pull_event_for_timestamp(&world.local, &world.room_id, first_event())
        .await
        .expect("the lookup runs");

    assert!(!stored, "nothing was stored");
    assert_eq!(world.mock_of(0).hits(), 1, "the server was asked");
    assert_eq!(stored_count(&world).await, before, "nothing was stored");
}

/// The next server is asked when the first names nothing.
#[tokio::test]
async fn the_next_server_is_asked_when_the_first_fails() {
    let world = forgotten(2).await;
    name_event(&world, 1, NAMED);

    let stored = pull_event_for_timestamp(&world.local, &world.room_id, first_event())
        .await
        .expect("the lookup runs");

    assert!(stored, "the second server's event was stored");
    assert_eq!(world.mock_of(0).hits(), 1, "the first was asked and failed");
    let named = world.history.get(NAMED).expect("the named event");
    assert!(row(&world, &named.event_id).await.is_some(), "stored");
}

/// With federation off nobody is asked.
#[tokio::test]
async fn nobody_is_asked_when_federation_is_off() {
    let world = forgotten(1).await;
    name_event(&world, 0, NAMED);
    let mut config = (*world.local.config).clone();
    config.matrix.federation = false.into();
    let mut off = world.local.clone();
    off.config = Arc::new(config);

    let stored = pull_event_for_timestamp(&off, &world.room_id, first_event())
        .await
        .expect("the lookup runs");

    assert!(!stored, "nothing was stored");
    assert_eq!(world.mock_of(0).hits(), 0, "no request");
}

/// A room this server does not know asks nobody.
#[tokio::test]
async fn an_unknown_room_asks_nobody() {
    let world = forgotten(1).await;

    let stored = pull_event_for_timestamp(&world.local, "!nowhere:example.test", first_event())
        .await
        .expect("the lookup runs");

    assert!(!stored, "nothing was stored");
    assert_eq!(world.mock_of(0).hits(), 0, "no request");
}
