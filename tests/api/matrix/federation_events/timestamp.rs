//! `GET /v1/timestamp_to_event/{roomId}`: the nearest event, visibility, and who may ask.

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::matrix::{events::builder::Pdu, room_version::SupportedRoomVersion};

use super::{ALICE, BOB, World, fed, last, nth, pdu_json, stored_room, world};
use crate::common::{
    matrix::assert_errcode,
    matrix_federation::{FakeRoom, FakeServer, store_room},
};

/// `GET /v1/timestamp_to_event/{roomId}?{query}` for `room`, as `fake`.
async fn lookup(
    world: &World,
    fake: &FakeServer,
    room: &FakeRoom,
    query: &str,
) -> (StatusCode, Value) {
    let path = fed(&format!("/v1/timestamp_to_event/{}?{query}", room.room_id));
    fake.request(&world.fed.app, "GET", &path, None).await
}

/// The `origin_server_ts` of `pdu`.
fn ts_of(pdu: &Pdu) -> i64 {
    pdu_json(pdu)["origin_server_ts"]
        .as_i64()
        .expect("an event has a timestamp")
}

/// The answer `{event_id, origin_server_ts}` that names `pdu`.
fn naming(pdu: &Pdu) -> Value {
    json!({"event_id": pdu.event_id, "origin_server_ts": ts_of(pdu)})
}

/// Forwards finds the first event at or after the timestamp, backwards the last at or before it.
#[tokio::test]
async fn the_nearest_event_is_named_in_both_directions() {
    let world = world().await;
    let room = stored_room(&world, 4).await;
    let middle = nth(&room, 3);
    let at = ts_of(middle);

    let forwards = lookup(&world, &world.remote, &room, &format!("dir=f&ts={at}")).await;
    let backwards = lookup(&world, &world.remote, &room, &format!("dir=b&ts={at}")).await;

    assert_eq!(forwards.0, StatusCode::OK, "answered {}", forwards.1);
    assert_eq!(forwards.1, naming(middle), "an event stamped ts counts");
    assert_eq!(backwards.0, StatusCode::OK, "answered {}", backwards.1);
    assert_eq!(backwards.1, naming(middle), "in both directions");
}

/// The ends of the room are found, and beyond them is a 404.
#[tokio::test]
async fn the_ends_are_found_and_beyond_them_is_not_found() {
    let world = world().await;
    let room = stored_room(&world, 3).await;
    let first = nth(&room, 0);
    let newest = last(&room);

    let earliest = lookup(&world, &world.remote, &room, "dir=f&ts=0").await;
    let latest = lookup(
        &world,
        &world.remote,
        &room,
        &format!("dir=b&ts={}", i64::MAX),
    )
    .await;
    let after_the_end = lookup(
        &world,
        &world.remote,
        &room,
        &format!("dir=f&ts={}", ts_of(newest) + 1),
    )
    .await;
    let before_the_start = lookup(
        &world,
        &world.remote,
        &room,
        &format!("dir=b&ts={}", ts_of(first) - 1),
    )
    .await;

    assert_eq!(earliest.1, naming(first), "the first event");
    assert_eq!(latest.1, naming(newest), "the last event");
    assert_errcode(&after_the_end, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_errcode(&before_the_start, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// A server with no member in the room is refused, whatever it asks.
#[tokio::test]
async fn a_server_with_no_members_is_refused() {
    let world = world().await;
    let room = stored_room(&world, 2).await;

    let answer = lookup(&world, &world.stranger, &room, "dir=f&ts=0").await;

    assert_errcode(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// A room nobody here knows is refused the same way.
#[tokio::test]
async fn an_unknown_room_is_refused() {
    let world = world().await;
    let room = world.remote.make_room(SupportedRoomVersion::V10, ALICE);

    let answer = lookup(&world, &world.remote, &room, "dir=f&ts=0").await;

    assert_errcode(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// Missing or unusable parameters are 400s.
#[tokio::test]
async fn bad_parameters_are_refused() {
    let world = world().await;
    let room = stored_room(&world, 1).await;

    let no_ts = lookup(&world, &world.remote, &room, "dir=f").await;
    let no_dir = lookup(&world, &world.remote, &room, "ts=5").await;
    let word_ts = lookup(&world, &world.remote, &room, "dir=f&ts=soon").await;
    let odd_dir = lookup(&world, &world.remote, &room, "dir=x&ts=5").await;

    assert_errcode(&no_ts, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    assert_errcode(&no_dir, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    assert_errcode(&word_ts, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_errcode(&odd_dir, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

/// An event the asking server may not see is skipped, never named.
#[tokio::test]
async fn events_the_server_may_not_see_are_skipped() {
    let world = world().await;
    let mut room = world.remote.make_room(SupportedRoomVersion::V10, ALICE);
    let setting = room
        .send(
            ALICE,
            "m.room.history_visibility",
            Some(""),
            &json!({"history_visibility": "joined"}),
        )
        .clone();
    let secret = room.message(ALICE, "secret").clone();
    let join = room.join(BOB).clone();
    let _public = room.message(ALICE, "public");
    store_room(&world.fed.app.pool, &room).await;
    let secret_at = ts_of(&secret);

    let forwards = lookup(
        &world,
        &world.other,
        &room,
        &format!("dir=f&ts={secret_at}"),
    )
    .await;
    let backwards = lookup(
        &world,
        &world.other,
        &room,
        &format!("dir=b&ts={secret_at}"),
    )
    .await;
    let resident = lookup(
        &world,
        &world.remote,
        &room,
        &format!("dir=f&ts={secret_at}"),
    )
    .await;

    assert_eq!(
        forwards.1,
        naming(&join),
        "the next event the server may see"
    );
    let named = backwards.1["event_id"].as_str().expect("an event is named");
    assert!(
        named != secret.event_id && named != setting.event_id,
        "neither hidden event is named: {}",
        backwards.1
    );
    assert!(
        backwards.1["origin_server_ts"]
            .as_i64()
            .is_some_and(|ts| ts < ts_of(&setting)),
        "what came before the hiding: {}",
        backwards.1
    );
    assert_eq!(resident.1, naming(&secret), "a server in the room sees it");
}

/// A world-readable room answers any server.
#[tokio::test]
async fn a_world_readable_room_answers_any_server() {
    let world = world().await;
    let mut room = world.remote.make_room(SupportedRoomVersion::V10, ALICE);
    let _setting = room.send(
        ALICE,
        "m.room.history_visibility",
        Some(""),
        &json!({"history_visibility": "world_readable"}),
    );
    let message = room.message(ALICE, "open").clone();
    store_room(&world.fed.app.pool, &room).await;

    let answer = lookup(
        &world,
        &world.stranger,
        &room,
        &format!("dir=f&ts={}", ts_of(&message)),
    )
    .await;

    assert_eq!(answer.1, naming(&message), "named for a stranger");
}
