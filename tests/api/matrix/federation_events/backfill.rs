//! `GET /v1/backfill/{roomId}`: ordering, limits, visibility and who may ask.

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::matrix::room_version::SupportedRoomVersion;

use super::{ALICE, BOB, World, fed, last, nth, pdu_json, stored_room, world};
use crate::common::{
    matrix::assert_errcode,
    matrix_federation::{FakeRoom, FakeServer, store_room},
};

/// `GET /v1/backfill/{roomId}?{query}` for `room`, as `fake`.
async fn backfill(
    world: &World,
    fake: &FakeServer,
    room: &FakeRoom,
    query: &str,
) -> (StatusCode, Value) {
    let path = fed(&format!("/v1/backfill/{}?{query}", room.room_id));
    fake.request(&world.fed.app, "GET", &path, None).await
}

/// The `pdus` of an answer that must be a success.
fn pdus_of(answer: &(StatusCode, Value)) -> Vec<Value> {
    assert_eq!(answer.0, StatusCode::OK, "answered {}", answer.1);
    answer.1["pdus"].as_array().expect("an array").clone()
}

/// The JSON of the room's events `from..to`, newest first.
fn newest_first(room: &FakeRoom, from: usize, to: usize) -> Vec<Value> {
    room.events
        .get(from..to)
        .expect("the room has those events")
        .iter()
        .rev()
        .map(pdu_json)
        .collect()
}

/// The events come back newest first, the given one included, with the origin and a timestamp.
#[tokio::test]
async fn events_come_back_newest_first_from_the_given_one() {
    let world = world().await;
    let room = stored_room(&world, 5).await;
    let query = format!("v={}&limit=100", last(&room).event_id);

    let answer = backfill(&world, &world.remote, &room, &query).await;

    assert_eq!(
        pdus_of(&answer),
        newest_first(&room, 0, room.events.len()),
        "the whole room, from the given event back to the create event"
    );
    assert_eq!(
        answer.1["origin"],
        json!(world.fed.signing_key().server_name),
        "the answer names this server"
    );
    assert!(
        answer.1["origin_server_ts"]
            .as_i64()
            .is_some_and(|ts| ts > 0),
        "the answer is stamped: {}",
        answer.1
    );
}

/// The walk starts at the given event, not at the end of the room.
#[tokio::test]
async fn the_walk_starts_at_the_given_event() {
    let world = world().await;
    let room = stored_room(&world, 5).await;
    let from = room.events.len() - 3;
    let query = format!("v={}&limit=100", nth(&room, from).event_id);

    let answer = backfill(&world, &world.remote, &room, &query).await;

    assert_eq!(
        pdus_of(&answer),
        newest_first(&room, 0, from + 1),
        "later events are not part of the answer"
    );
}

/// The limit counts the given event, and a limit of zero gives nothing.
#[tokio::test]
async fn the_limit_counts_the_given_event() {
    let world = world().await;
    let room = stored_room(&world, 8).await;
    let end = room.events.len();
    let id = &last(&room).event_id;

    let three = backfill(&world, &world.remote, &room, &format!("v={id}&limit=3")).await;
    assert_eq!(
        pdus_of(&three),
        newest_first(&room, end - 3, end),
        "the given event and the two before it"
    );

    let none = backfill(&world, &world.remote, &room, &format!("v={id}&limit=0")).await;
    assert!(pdus_of(&none).is_empty(), "a limit of none");
}

/// No answer holds more than one hundred events, whatever the limit.
#[tokio::test]
async fn the_limit_is_capped_at_one_hundred() {
    let world = world().await;
    let room = stored_room(&world, 105).await;
    let end = room.events.len();
    let query = format!("v={}&limit=500", last(&room).event_id);

    let answer = backfill(&world, &world.remote, &room, &query).await;

    assert_eq!(
        pdus_of(&answer),
        newest_first(&room, end - 100, end),
        "the newest hundred"
    );
}

/// Several `v` events are all walked, once each; unknown ones are skipped.
#[tokio::test]
async fn several_starting_events_are_merged() {
    let world = world().await;
    let room = stored_room(&world, 4).await;
    let end = room.events.len();
    let both = format!(
        "v={}&v={}&limit=100",
        nth(&room, 2).event_id,
        last(&room).event_id
    );

    let merged = backfill(&world, &world.remote, &room, &both).await;
    assert_eq!(
        pdus_of(&merged),
        newest_first(&room, 0, end),
        "every event once, newest first"
    );

    let partly = format!("v=$unknown&v={}&limit=100", nth(&room, 1).event_id);
    let skipped = backfill(&world, &world.remote, &room, &partly).await;
    assert_eq!(
        pdus_of(&skipped),
        newest_first(&room, 0, 2),
        "the unknown event gives nothing and the known one is walked"
    );
}

/// An event of another room is not followed.
#[tokio::test]
async fn events_of_another_room_are_not_served() {
    let world = world().await;
    let room = stored_room(&world, 2).await;
    let other = stored_room(&world, 2).await;
    let query = format!("v={}&limit=100", last(&other).event_id);

    let answer = backfill(&world, &world.remote, &room, &query).await;

    assert!(
        pdus_of(&answer).is_empty(),
        "the other room's events are not this room's history"
    );
}

/// A server with no member in the room is refused.
#[tokio::test]
async fn a_server_with_no_members_is_refused() {
    let world = world().await;
    let room = stored_room(&world, 2).await;
    let query = format!("v={}&limit=100", last(&room).event_id);

    let answer = backfill(&world, &world.stranger, &room, &query).await;

    assert_errcode(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// Events the asking server may not see are redacted, not dropped.
#[tokio::test]
async fn hidden_events_are_redacted() {
    let world = world().await;
    let mut room = world.remote.make_room(SupportedRoomVersion::V10, ALICE);
    let _setting = room.send(
        ALICE,
        "m.room.history_visibility",
        Some(""),
        &json!({"history_visibility": "joined"}),
    );
    let _secret = room.message(ALICE, "secret");
    let _join = room.join(BOB);
    let _public = room.message(ALICE, "public");
    store_room(&world.fed.app.pool, &room).await;
    let query = format!("v={}&limit=100", last(&room).event_id);

    let answer = backfill(&world, &world.other, &room, &query).await;

    let pdus = pdus_of(&answer);
    assert_eq!(pdus.len(), room.events.len(), "nothing is dropped");
    let secret = pdus
        .iter()
        .find(|event| event["type"] == "m.room.message" && event["content"] == json!({}))
        .expect("the message sent before the join is returned, redacted");
    assert!(
        secret.get("sender").is_some(),
        "the redacted event keeps what links the graph"
    );
    assert!(
        pdus.iter()
            .any(|event| event["content"]["body"] == json!("public")),
        "what the server could see is intact"
    );
}

/// A request without `v`, without a limit or with a bad limit is refused.
#[tokio::test]
async fn bad_queries_are_refused() {
    let world = world().await;
    let room = stored_room(&world, 1).await;
    let id = &last(&room).event_id;

    let no_event = backfill(&world, &world.remote, &room, "limit=10").await;
    assert_errcode(&no_event, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");

    let no_limit = backfill(&world, &world.remote, &room, &format!("v={id}")).await;
    assert_errcode(&no_limit, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");

    let bad_limit = backfill(&world, &world.remote, &room, &format!("v={id}&limit=lots")).await;
    assert_errcode(&bad_limit, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}
