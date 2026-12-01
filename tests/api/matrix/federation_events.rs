//! The federation endpoints that read a room's events and state, called by fake servers.

#![cfg(test)]

use std::collections::BTreeSet;

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::{
    matrix::{events::builder::Pdu, room_version::SupportedRoomVersion},
    test_db::TestDb,
};

use crate::common::{
    self,
    matrix::assert_errcode,
    matrix_federation::{FakeRoom, FakeServer, FederatingApp, matrix_app_federating, store_room},
};

/// Server ACLs refusing denied servers.
mod acl;
/// Retrieval of older events with `backfill`.
mod backfill;
/// Retrieval with `get_missing_events`.
mod missing;
/// The event nearest a timestamp.
mod timestamp;

/// The fake server that owns the rooms, and its user.
const REMOTE: &str = "remote.test";
/// The creator of every room.
const ALICE: &str = "@alice:remote.test";
/// A second server with one member of some rooms.
const OTHER: &str = "other.test";
/// The user of [`OTHER`].
const BOB: &str = "@bob:other.test";
/// A server that is in no room.
const STRANGER: &str = "stranger.test";

/// The app, the fake servers that call it, and the database slot they use.
struct World {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The federating app.
    fed: FederatingApp,
    /// The server that owns the rooms.
    remote: FakeServer,
    /// A server that joins some rooms.
    other: FakeServer,
    /// A server that never does.
    stranger: FakeServer,
}

/// A federating app and three trusted fake servers.
async fn world() -> World {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let remote = FakeServer::new(REMOTE);
    let other = FakeServer::new(OTHER);
    let stranger = FakeServer::new(STRANGER);
    for fake in [&remote, &other, &stranger] {
        fake.trust(&fed.app).await;
    }
    World {
        _db: db,
        fed,
        remote,
        other,
        stranger,
    }
}

/// The path of a federation endpoint.
fn fed(path: &str) -> String {
    format!("/_matrix/federation{path}")
}

/// A new room with `messages` messages by Alice, stored in the app.
async fn stored_room(world: &World, messages: usize) -> FakeRoom {
    let mut room = world.remote.make_room(SupportedRoomVersion::V10, ALICE);
    for number in 0..messages {
        let _sent = room.message(ALICE, &format!("message {number}"));
    }
    store_room(&world.fed.app.pool, &room).await;
    room
}

/// The room's event at `index`.
fn nth(room: &FakeRoom, index: usize) -> &Pdu {
    room.events.get(index).expect("the room has that event")
}

/// The room's last event.
fn last(room: &FakeRoom) -> &Pdu {
    room.events.last().expect("the room has events")
}

/// The JSON of `pdu`, as a federation answer carries it.
fn pdu_json(pdu: &Pdu) -> Value {
    serde_json::to_value(&pdu.json).expect("a PDU is JSON")
}

/// The events of `array`, oldest first.
fn by_age(array: &Value) -> Vec<Value> {
    let mut events = array.as_array().expect("an array").clone();
    events.sort_by_key(|event| event["origin_server_ts"].as_i64());
    events
}

/// The IDs of the events reachable from `seeds` through `auth_events`, seeds excluded unless reached.
fn chain_of(room: &FakeRoom, seeds: &[String]) -> BTreeSet<String> {
    let mut chain = BTreeSet::new();
    let mut pending = seeds.to_vec();
    while let Some(id) = pending.pop() {
        let Some(pdu) = room.events.iter().find(|stored| stored.event_id == id) else {
            continue;
        };
        for auth in &pdu.auth_events {
            if chain.insert(auth.clone()) {
                pending.push(auth.clone());
            }
        }
    }
    chain
}

/// The JSON of the room's events named in `ids`, oldest first.
fn pdus_named(room: &FakeRoom, ids: &BTreeSet<String>) -> Vec<Value> {
    room.events
        .iter()
        .filter(|pdu| ids.contains(&pdu.event_id))
        .map(pdu_json)
        .collect()
}

/// `GET /v1/event/{eventId}` as `fake`.
async fn get_event(world: &World, fake: &FakeServer, event_id: &str) -> (StatusCode, Value) {
    let path = fed(&format!("/v1/event/{event_id}"));
    fake.request(&world.fed.app, "GET", &path, None).await
}

/// `GET /v1/{endpoint}/{roomId}?event_id=` as `fake`.
async fn get_state(
    world: &World,
    fake: &FakeServer,
    endpoint: &str,
    room: &FakeRoom,
    event_id: &str,
) -> (StatusCode, Value) {
    let path = fed(&format!(
        "/v1/{endpoint}/{}?event_id={event_id}",
        room.room_id
    ));
    fake.request(&world.fed.app, "GET", &path, None).await
}

/// A server with a member reads an event: a transaction holding the PDU as stored.
#[tokio::test]
async fn a_member_server_reads_an_event() {
    let world = world().await;
    let room = stored_room(&world, 2).await;
    let target = last(&room);

    let (status, body) = get_event(&world, &world.remote, &target.event_id).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(
        body["origin"],
        json!(world.fed.signing_key().server_name),
        "the answer names this server"
    );
    assert!(
        body["origin_server_ts"].as_i64().is_some_and(|ts| ts > 0),
        "the answer is stamped: {body}"
    );
    assert_eq!(
        body["pdus"],
        json!([pdu_json(target)]),
        "the PDU is served as it was stored"
    );
}

/// A server with no member in the room is refused by every endpoint.
#[tokio::test]
async fn a_server_with_no_members_is_refused() {
    let world = world().await;
    let room = stored_room(&world, 2).await;
    let id = &last(&room).event_id;
    let requests = [
        ("GET", fed(&format!("/v1/event/{id}")), None),
        (
            "GET",
            fed(&format!("/v1/state/{}?event_id={id}", room.room_id)),
            None,
        ),
        (
            "GET",
            fed(&format!("/v1/state_ids/{}?event_id={id}", room.room_id)),
            None,
        ),
        (
            "GET",
            fed(&format!("/v1/event_auth/{}/{id}", room.room_id)),
            None,
        ),
        (
            "POST",
            fed(&format!("/v1/get_missing_events/{}", room.room_id)),
            Some(json!({"earliest_events": [], "latest_events": [id]})),
        ),
    ];
    for (method, path, body) in &requests {
        let response = world
            .stranger
            .request(&world.fed.app, method, path, body.as_ref())
            .await;
        assert_errcode(&response, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    }
}

/// A server asking about a room this server does not know is refused too.
#[tokio::test]
async fn an_unknown_room_is_refused() {
    let world = world().await;
    let path = fed("/v1/state_ids/!nowhere:remote.test?event_id=$nothing");
    let response = world
        .remote
        .request(&world.fed.app, "GET", &path, None)
        .await;
    assert_errcode(&response, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// A world-readable room is open to a server with no member in it.
#[tokio::test]
async fn a_world_readable_room_is_open_to_any_server() {
    let world = world().await;
    let mut room = world.remote.make_room(SupportedRoomVersion::V10, ALICE);
    let _setting = room.send(
        ALICE,
        "m.room.history_visibility",
        Some(""),
        &json!({"history_visibility": "world_readable"}),
    );
    let message = room.message(ALICE, "hello").event_id.clone();
    store_room(&world.fed.app.pool, &room).await;

    let event = get_event(&world, &world.stranger, &message).await;
    assert_eq!(event.0, StatusCode::OK, "answered {}", event.1);
    let ids = get_state(&world, &world.stranger, "state_ids", &room, &message).await;
    assert_eq!(ids.0, StatusCode::OK, "answered {}", ids.1);
}

/// An event this server does not hold is 404, whichever endpoint asks.
#[tokio::test]
async fn an_unknown_event_is_not_found() {
    let world = world().await;
    let room = stored_room(&world, 1).await;
    let unknown = "$unknown";

    let event = get_event(&world, &world.remote, unknown).await;
    assert_errcode(&event, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    for endpoint in ["state", "state_ids"] {
        let response = get_state(&world, &world.remote, endpoint, &room, unknown).await;
        assert_errcode(&response, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    }
    let auth_path = fed(&format!("/v1/event_auth/{}/{unknown}", room.room_id));
    let auth = world
        .remote
        .request(&world.fed.app, "GET", &auth_path, None)
        .await;
    assert_errcode(&auth, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// An event of another room is unknown to this room's endpoints.
#[tokio::test]
async fn an_event_of_another_room_is_not_found() {
    let world = world().await;
    let room = stored_room(&world, 1).await;
    let elsewhere = stored_room(&world, 1).await;
    let foreign = &last(&elsewhere).event_id;

    let state = get_state(&world, &world.remote, "state_ids", &room, foreign).await;
    assert_errcode(&state, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let path = fed(&format!("/v1/event_auth/{}/{foreign}", room.room_id));
    let auth = world
        .remote
        .request(&world.fed.app, "GET", &path, None)
        .await;
    assert_errcode(&auth, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// The state endpoints need `event_id`.
#[tokio::test]
async fn the_state_endpoints_need_an_event_id() {
    let world = world().await;
    let room = stored_room(&world, 1).await;
    for endpoint in ["state", "state_ids"] {
        let path = fed(&format!("/v1/{endpoint}/{}", room.room_id));
        let response = world
            .remote
            .request(&world.fed.app, "GET", &path, None)
            .await;
        assert_errcode(&response, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    }
}

/// The state after an event, and the auth chain of that state, as PDUs.
#[tokio::test]
async fn state_is_the_state_after_the_event_with_its_auth_chain() {
    let world = world().await;
    let room = stored_room(&world, 3).await;

    let early = nth(&room, 1);
    let (status, body) = get_state(&world, &world.remote, "state", &room, &early.event_id).await;
    assert_eq!(status, StatusCode::OK, "answered {body}");
    let create = nth(&room, 0);
    assert_eq!(
        by_age(&body["pdus"]),
        vec![pdu_json(create), pdu_json(early)],
        "the create event and the creator's join are the state then"
    );
    let chain = chain_of(&room, &[create.event_id.clone(), early.event_id.clone()]);
    assert_eq!(
        by_age(&body["auth_chain"]),
        pdus_named(&room, &chain),
        "the auth chain of that state"
    );

    let now = last(&room);
    let (now_status, now_body) =
        get_state(&world, &world.remote, "state", &room, &now.event_id).await;
    assert_eq!(now_status, StatusCode::OK, "answered {now_body}");
    let ids: BTreeSet<String> = room.state.values().map(ToString::to_string).collect();
    assert_eq!(
        by_age(&now_body["pdus"]),
        pdus_named(&room, &ids),
        "the whole current state"
    );
    let seeds: Vec<String> = ids.iter().cloned().collect();
    assert_eq!(
        by_age(&now_body["auth_chain"]),
        pdus_named(&room, &chain_of(&room, &seeds)),
        "the auth chain of the whole state"
    );
}

/// `state_ids` answers the same as IDs.
#[tokio::test]
async fn state_ids_are_the_same_as_ids() {
    let world = world().await;
    let room = stored_room(&world, 2).await;
    let now = last(&room);

    let (status, body) = get_state(&world, &world.remote, "state_ids", &room, &now.event_id).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    let ids: BTreeSet<String> = room.state.values().map(ToString::to_string).collect();
    let strings = |field: &str| -> BTreeSet<String> {
        body[field]
            .as_array()
            .expect("an array")
            .iter()
            .map(|id| id.as_str().expect("an id").to_owned())
            .collect()
    };
    assert_eq!(strings("pdu_ids"), ids, "the state events");
    let seeds: Vec<String> = ids.iter().cloned().collect();
    assert_eq!(
        strings("auth_chain_ids"),
        chain_of(&room, &seeds),
        "their auth chain"
    );
}

/// `event_auth` answers the auth chain of an event, not the event itself.
#[tokio::test]
async fn event_auth_is_the_auth_chain_of_the_event() {
    let world = world().await;
    let room = stored_room(&world, 2).await;
    let message = last(&room);
    let path = fed(&format!(
        "/v1/event_auth/{}/{}",
        room.room_id, message.event_id
    ));

    let (status, body) = world
        .remote
        .request(&world.fed.app, "GET", &path, None)
        .await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    let chain = chain_of(&room, std::slice::from_ref(&message.event_id));
    assert!(!chain.is_empty(), "a message has auth events");
    assert_eq!(
        by_age(&body["auth_chain"]),
        pdus_named(&room, &chain),
        "exactly the chain"
    );
}

/// What `OTHER` may not see comes back redacted, not dropped.
#[tokio::test]
async fn events_a_server_may_not_see_are_redacted() {
    let world = world().await;
    let mut room = world.remote.make_room(SupportedRoomVersion::V10, ALICE);
    let _setting = room.send(
        ALICE,
        "m.room.history_visibility",
        Some(""),
        &json!({"history_visibility": "joined"}),
    );
    let before = room.message(ALICE, "secret").event_id.clone();
    let _join = room.join(BOB);
    let after = room.message(ALICE, "public").event_id.clone();
    store_room(&world.fed.app.pool, &room).await;

    let hidden = get_event(&world, &world.other, &before).await;
    assert_eq!(hidden.0, StatusCode::OK, "answered {}", hidden.1);
    assert_eq!(
        hidden.1["pdus"][0]["content"],
        json!({}),
        "sent before the server had a member: redacted"
    );
    let shown = get_event(&world, &world.other, &after).await;
    assert_eq!(
        shown.1["pdus"][0]["content"]["body"],
        json!("public"),
        "sent while it had one: intact"
    );
    let home = get_event(&world, &world.remote, &before).await;
    assert_eq!(
        home.1["pdus"][0]["content"]["body"],
        json!("secret"),
        "the server of the sender sees it"
    );
}
