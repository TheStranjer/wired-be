//! `timestamp_to_event` asks the room's other servers when the local answer may be wrong.
//!
//! The room is the rig's remote one, of which this server lacks the oldest
//! events. The events it does hold are moved to a later time, so the ones it
//! lacks are older than all of them.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::support::{assert_error, caller, encoded, get};
use crate::matrix::federation::backfill::rig::{LOCAL_NICKNAME, World, json_of, world};

/// The instant the rig stamps every event with.
const WHEN: i64 = 1_700_000_000_123;

/// How much later than [`WHEN`] the events this server holds are stamped.
const LATER: i64 = 100_000;

/// A time between the remote events and the ones held here.
const HALFWAY: i64 = 50_000;

/// The number of the older message the remote server names.
const NAMED: usize = 5;

/// A room whose oldest events this server lacks, and the access token of its local member.
async fn forgotten() -> (World, String) {
    let world = world(1).await;
    world.forget(world.oldest()).await;
    sqlx::query(
        "UPDATE matrix_events SET origin_server_ts = origin_server_ts + $1 WHERE room_id = $2",
    )
    .bind(LATER)
    .bind(&world.room_id)
    .execute(world.db.pool())
    .await
    .map(drop)
    .expect("the timestamps move");
    let member = caller(world.db.pool(), &world.local, LOCAL_NICKNAME).await;
    (world, member.token)
}

/// Makes the remote server name the room's event number `index` and serve it and its state.
fn name_event(world: &World, index: usize) {
    let named = world.history.get(index).expect("the room has that event");
    let mock = world.mock_of(0);
    mock.serve(
        "/timestamp_to_event/",
        json!({"event_id": named.event_id, "origin_server_ts": WHEN}),
    );
    mock.serve(
        "/event/",
        json!({
            "origin": world.name_of(0),
            "origin_server_ts": WHEN,
            "pdus": [json_of(named)],
        }),
    );
    let state: Vec<_> = world.history.iter().take(4).map(json_of).collect();
    world.serve_state(0, &state);
}

/// `GET /v1/rooms/{room}/timestamp_to_event?{query}` as the local member.
async fn jump(world: &World, token: &str, query: &str) -> (StatusCode, Value) {
    let path = format!(
        "/v1/rooms/{}/timestamp_to_event?{query}",
        encoded(&world.room_id)
    );
    get(&world.local, &path, Some(token)).await
}

/// The event ID of the room's event number `index`.
fn id_of(world: &World, index: usize) -> &str {
    &world
        .history
        .get(index)
        .expect("the room has that event")
        .event_id
}

/// Looking back from before everything held, the remote server names an older event.
#[tokio::test]
async fn looking_backwards_finds_an_event_sent_before_the_join() {
    let (world, token) = forgotten().await;
    name_event(&world, NAMED);

    let answer = jump(&world, &token, &format!("dir=b&ts={}", WHEN + HALFWAY)).await;

    assert_eq!(answer.0, StatusCode::OK, "answered {}", answer.1);
    assert_eq!(
        answer.1,
        json!({"event_id": id_of(&world, NAMED), "origin_server_ts": WHEN}),
        "the event the remote server named"
    );
    let seen = world.mock_of(0).seen();
    assert!(
        seen.iter()
            .any(|request| request.contains("timestamp_to_event") && request.contains("dir=b")),
        "the remote server was asked to look backwards: {seen:?}"
    );
}

/// Looking forward from before the room as held, the older event beats the local one.
#[tokio::test]
async fn looking_forwards_prefers_the_older_remote_event_next_to_the_gap() {
    let (world, token) = forgotten().await;
    name_event(&world, NAMED);

    let answer = jump(&world, &token, &format!("dir=f&ts={}", WHEN - 1_000)).await;

    assert_eq!(answer.0, StatusCode::OK, "answered {}", answer.1);
    assert_eq!(
        answer.1["event_id"],
        id_of(&world, NAMED),
        "the remote event, which is nearer than the join"
    );
}

/// The named event is stored in the timeline, so it can be read like any other.
#[tokio::test]
async fn the_named_event_can_then_be_read() {
    let (world, token) = forgotten().await;
    name_event(&world, NAMED);
    let _answer = jump(&world, &token, &format!("dir=b&ts={}", WHEN + 1)).await;
    let path = format!(
        "/v3/rooms/{}/event/{}",
        encoded(&world.room_id),
        encoded(id_of(&world, NAMED))
    );

    let read = get(&world.local, &path, Some(&token)).await;

    assert_eq!(read.0, StatusCode::OK, "answered {}", read.1);
    assert_eq!(
        read.1["event_id"],
        id_of(&world, NAMED),
        "the event is in the timeline now"
    );
}

/// When the other servers know nothing, a local answer next to the gap is still given.
#[tokio::test]
async fn a_failed_remote_lookup_keeps_the_local_answer() {
    let (world, token) = forgotten().await;

    let answer = jump(&world, &token, &format!("dir=f&ts={}", WHEN - 1_000)).await;

    assert_eq!(answer.0, StatusCode::OK, "answered {}", answer.1);
    assert_eq!(
        answer.1["event_id"], world.local_join.event_id,
        "the oldest event this server holds"
    );
    assert_eq!(world.mock_of(0).hits(), 1, "the server was asked");
}

/// With no local answer and nothing remote, the answer is a 404.
#[tokio::test]
async fn nothing_local_or_remote_is_not_found() {
    let (world, token) = forgotten().await;

    let answer = jump(&world, &token, &format!("dir=b&ts={}", WHEN + 1)).await;

    assert_error(&answer, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(world.mock_of(0).hits(), 1, "the server was asked");
}

/// A local answer with no gap on the far side of it asks nobody.
#[tokio::test]
async fn an_answer_with_no_gap_beyond_it_asks_nobody() {
    let (world, token) = forgotten().await;
    sqlx::query(
        "UPDATE matrix_events SET origin_server_ts = origin_server_ts + 1000 WHERE event_id = $1",
    )
    .bind(id_of(&world, world.history.len() - 1))
    .execute(world.db.pool())
    .await
    .map(drop)
    .expect("the newest event moves");
    let after_the_join = WHEN + LATER + 500;

    let forwards = jump(&world, &token, &format!("dir=f&ts={after_the_join}")).await;
    let backwards = jump(
        &world,
        &token,
        &format!("dir=b&ts={}", after_the_join + 2_000),
    )
    .await;

    assert_eq!(
        forwards.1["event_id"],
        id_of(&world, world.history.len() - 1),
        "the newest event"
    );
    assert_eq!(
        backwards.1["event_id"],
        id_of(&world, world.history.len() - 1),
        "found going back, too"
    );
    assert_eq!(world.mock_of(0).hits(), 0, "nobody was asked");
}
