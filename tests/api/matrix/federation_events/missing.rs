//! `POST /v1/get_missing_events/{roomId}`: limits, ordering, stopping points and redaction.

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::matrix::room_version::SupportedRoomVersion;

use super::{ALICE, BOB, World, fed, last, nth, pdu_json, stored_room, world};
use crate::common::{
    matrix::assert_errcode,
    matrix_federation::{FakeRoom, store_room},
};

/// How many messages the long room holds after its four starting events.
const MESSAGES: usize = 25;

/// `get_missing_events` for `room` as its owner, with `body`.
async fn missing(world: &World, room: &FakeRoom, body: &Value) -> (StatusCode, Value) {
    let path = fed(&format!("/v1/get_missing_events/{}", room.room_id));
    world
        .remote
        .request(&world.fed.app, "POST", &path, Some(body))
        .await
}

/// The JSON of the events `from..to` of the room, oldest first.
fn slice(room: &FakeRoom, from: usize, to: usize) -> Vec<Value> {
    room.events
        .get(from..to)
        .expect("the room has those events")
        .iter()
        .map(pdu_json)
        .collect()
}

/// The `events` of an answer.
fn events_of(answer: &(StatusCode, Value)) -> Vec<Value> {
    assert_eq!(answer.0, StatusCode::OK, "answered {}", answer.1);
    answer.1["events"].as_array().expect("an array").clone()
}

/// The request for the events before the room's last one.
fn before_last(room: &FakeRoom, extra: &Value) -> Value {
    let mut body = json!({
        "earliest_events": [],
        "latest_events": [last(room).event_id],
    });
    if let (Some(object), Some(more)) = (body.as_object_mut(), extra.as_object()) {
        object.extend(more.clone());
    }
    body
}

/// The long room, and the index of its last event.
async fn long_room(world: &World) -> (FakeRoom, usize) {
    let room = stored_room(world, MESSAGES).await;
    let end = room.events.len() - 1;
    (room, end)
}

/// The events just before `latest_events`, oldest first, up to `limit`.
#[tokio::test]
async fn the_nearest_events_come_back_oldest_first() {
    let world = world().await;
    let (room, end) = long_room(&world).await;

    let answer = missing(&world, &room, &before_last(&room, &json!({"limit": 5}))).await;

    assert_eq!(
        events_of(&answer),
        slice(&room, end - 5, end),
        "the five events before the latest one, which is not repeated"
    );
}

/// The limit defaults to 10 and is capped at 20.
#[tokio::test]
async fn the_limit_defaults_to_ten_and_is_capped_at_twenty() {
    let world = world().await;
    let (room, end) = long_room(&world).await;

    let default = missing(&world, &room, &before_last(&room, &json!({}))).await;
    assert_eq!(events_of(&default), slice(&room, end - 10, end), "ten");

    let greedy = missing(&world, &room, &before_last(&room, &json!({"limit": 100}))).await;
    assert_eq!(events_of(&greedy), slice(&room, end - 20, end), "twenty");

    let none = missing(&world, &room, &before_last(&room, &json!({"limit": 0}))).await;
    assert!(events_of(&none).is_empty(), "a limit of none");
}

/// The walk stops at `earliest_events`, which are not returned.
#[tokio::test]
async fn the_walk_stops_at_the_earliest_events() {
    let world = world().await;
    let (room, end) = long_room(&world).await;
    let body = before_last(
        &room,
        &json!({"earliest_events": [nth(&room, end - 3).event_id], "limit": 20}),
    );

    let answer = missing(&world, &room, &body).await;

    assert_eq!(
        events_of(&answer),
        slice(&room, end - 2, end),
        "only what lies between"
    );
}

/// Events below `min_depth` are not returned.
#[tokio::test]
async fn the_walk_stops_below_min_depth() {
    let world = world().await;
    let (room, end) = long_room(&world).await;
    let floor = nth(&room, end - 4).depth;

    let answer = missing(
        &world,
        &room,
        &before_last(&room, &json!({"min_depth": floor, "limit": 20})),
    )
    .await;

    assert_eq!(
        events_of(&answer),
        slice(&room, end - 4, end),
        "the event at the floor is the oldest"
    );
}

/// Events the server does not hold give an empty answer.
#[tokio::test]
async fn unknown_latest_events_give_nothing() {
    let world = world().await;
    let (room, _end) = long_room(&world).await;
    let body = json!({"earliest_events": [], "latest_events": ["$unknown"]});

    let answer = missing(&world, &room, &body).await;

    assert!(events_of(&answer).is_empty(), "nothing to walk from");
}

/// A body without the required lists is refused.
#[tokio::test]
async fn a_body_without_latest_events_is_refused() {
    let world = world().await;
    let (room, _end) = long_room(&world).await;

    let answer = missing(&world, &room, &json!({"earliest_events": []})).await;

    assert_errcode(&answer, StatusCode::BAD_REQUEST, "M_BAD_JSON");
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
    let before = room.message(ALICE, "secret").clone();
    let _join = room.join(BOB);
    let _after = room.message(ALICE, "public");
    let _tail = room.message(ALICE, "tail");
    store_room(&world.fed.app.pool, &room).await;
    let path = fed(&format!("/v1/get_missing_events/{}", room.room_id));
    let body = json!({
        "earliest_events": [],
        "latest_events": [last(&room).event_id],
        "limit": 20,
    });

    let (status, answer) = world
        .other
        .request(&world.fed.app, "POST", &path, Some(&body))
        .await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    let events = answer["events"].as_array().expect("an array");
    let stamp = pdu_json(&before)["origin_server_ts"].clone();
    let secret = events
        .iter()
        .find(|event| event["origin_server_ts"] == stamp)
        .expect("the hidden event is still returned");
    assert_eq!(secret["content"], json!({}), "but redacted");
    assert!(
        events
            .iter()
            .any(|event| event["content"]["body"] == json!("public")),
        "while what the server could see is intact"
    );
}
