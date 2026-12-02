//! Rooms of versions 3 to 9: made and spoken in through the client API, read through federation.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::matrix::room_version::SupportedRoomVersion;

use crate::common::{
    self,
    matrix::{MatrixClient, assert_errcode, matrix_user},
    matrix_federation::{FakeServer, matrix_app_federating, store_room},
};

/// The fake server that owns the v3 room.
const REMOTE: &str = "remote.test";
/// The creator of that room.
const ALICE: &str = "@alice:remote.test";

/// `text` as one URL path segment.
fn encoded(text: &str) -> String {
    text.replace('$', "%24")
        .replace('!', "%21")
        .replace(':', "%3A")
        .replace('/', "%2F")
        .replace('+', "%2B")
}

/// A public room of `version` made by `client`, with `extra` merged into the request.
async fn make_room(client: &MatrixClient, version: &str, extra: &Value) -> String {
    let mut body = json!({"room_version": version, "preset": "public_chat"});
    if let (Some(into), Some(from)) = (body.as_object_mut(), extra.as_object()) {
        into.extend(from.clone());
    }
    let (status, answer) = client.post("/v3/createRoom", &body).await;
    assert_eq!(status, StatusCode::OK, "createRoom v{version}: {answer}");
    answer["room_id"]
        .as_str()
        .expect("the answer has a room_id")
        .to_owned()
}

/// Sends the text `body` to `room` as `client`, with transaction `txn`.
async fn say(client: &MatrixClient, room: &str, txn: &str, body: &str) -> (StatusCode, Value) {
    let path = format!("/v3/rooms/{}/send/m.room.message/{txn}", encoded(room));
    client
        .put(&path, &json!({"msgtype": "m.text", "body": body}))
        .await
}

/// The content of the room's `m.room.create` event, as `client` reads the state.
async fn create_content(client: &MatrixClient, room: &str) -> Value {
    let (status, state) = client
        .get(&format!("/v3/rooms/{}/state", encoded(room)))
        .await;
    assert_eq!(status, StatusCode::OK, "state answers {state}");
    state
        .as_array()
        .and_then(|events| events.iter().find(|event| event["type"] == "m.room.create"))
        .map(|event| event["content"].clone())
        .expect("the room has a create event")
}

/// Rooms of versions 3, 7 and 8 are made, name their version and their creator, and take messages.
#[tokio::test]
async fn rooms_of_versions_3_7_and_8_work() {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let app = fed.app.clone();
    let alice = matrix_user(&app, "rv_alice").await;
    for version in ["3", "7", "8"] {
        let room = make_room(&alice, version, &json!({})).await;

        let create = create_content(&alice, &room).await;
        assert_eq!(create["room_version"], version, "the version is named");
        assert_eq!(create["creator"], alice.user_id, "v{version} has a creator");

        // Transaction IDs are per device, not per room: each room needs its own.
        let (sent_status, sent) = say(&alice, &room, &format!("txn-{version}"), "hello").await;
        assert_eq!(sent_status, StatusCode::OK, "v{version}: {sent}");
        let event_id = sent["event_id"].as_str().expect("an event_id");
        let alphabet_ok = if version == "3" {
            !event_id.contains(['-', '_'])
        } else {
            !event_id.contains(['+', '/'])
        };
        assert!(alphabet_ok, "v{version} event ID alphabet: {event_id}");

        let (read_status, event) = alice
            .get(&format!(
                "/v3/rooms/{}/event/{}",
                encoded(&room),
                encoded(event_id)
            ))
            .await;
        assert_eq!(read_status, StatusCode::OK, "v{version} event: {event}");
        assert_eq!(event["content"]["body"], "hello", "v{version} content");
        assert_eq!(event["event_id"], event_id, "v{version} ID round-trips");
    }
}

/// A v3 event ID with `/` and `+` is sent, read back through an encoded path, and redacted.
#[tokio::test]
async fn a_v3_event_id_with_slashes_round_trips_through_the_client_api() {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let app = fed.app.clone();
    let alice = matrix_user(&app, "rv_slash").await;
    let room = make_room(&alice, "3", &json!({})).await;

    let mut found = None;
    for number in 0..300 {
        let (status, sent) =
            say(&alice, &room, &format!("t{number}"), &format!("m {number}")).await;
        assert_eq!(status, StatusCode::OK, "send answers {sent}");
        let id = sent["event_id"].as_str().expect("an event_id").to_owned();
        if id.contains('/') {
            found = Some(id);
            break;
        }
    }
    let id = found.expect("one of the v3 event IDs holds a `/`");

    let (read_status, event) = alice
        .get(&format!(
            "/v3/rooms/{}/event/{}",
            encoded(&room),
            encoded(&id)
        ))
        .await;
    assert_eq!(read_status, StatusCode::OK, "the event reads: {event}");
    assert_eq!(event["event_id"], id, "the same ID");

    let (redact_status, redacted) = alice
        .put(
            &format!("/v3/rooms/{}/redact/{}/r1", encoded(&room), encoded(&id)),
            &json!({"reason": "oops"}),
        )
        .await;
    assert_eq!(
        redact_status,
        StatusCode::OK,
        "the redaction is accepted: {redacted}"
    );
}

/// A v8 room whose power levels are strings: they count, and they gate the room.
#[tokio::test]
async fn a_v8_room_reads_string_power_levels() {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let app = fed.app.clone();
    let alice = matrix_user(&app, "rv_levels_a").await;
    let bob = matrix_user(&app, "rv_levels_b").await;
    let overridden = json!({
        "power_level_content_override": {
            "users": {(alice.user_id.as_str()): "100"},
            "events_default": "50",
            "state_default": "50",
        },
    });
    let room = make_room(&alice, "8", &overridden).await;
    let (join_status, joined) = bob
        .post(&format!("/v3/join/{}", encoded(&room)), &json!({}))
        .await;
    assert_eq!(join_status, StatusCode::OK, "bob joins: {joined}");

    let (spoke_status, spoke) = say(&alice, &room, "a1", "from the admin").await;
    assert_eq!(
        spoke_status,
        StatusCode::OK,
        "\"100\" reaches \"50\": {spoke}"
    );
    let refused = say(&bob, &room, "b1", "from the crowd").await;
    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// The capabilities list versions 3 to 12 as stable.
#[tokio::test]
async fn capabilities_list_versions_3_to_12() {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let app = fed.app.clone();
    let alice = matrix_user(&app, "rv_caps").await;

    let (status, caps) = alice.get("/v3/capabilities").await;

    assert_eq!(status, StatusCode::OK, "capabilities: {caps}");
    let available = &caps["capabilities"]["m.room_versions"]["available"];
    for version in SupportedRoomVersion::ALL {
        assert_eq!(
            available[version.as_str()],
            "stable",
            "v{} is stable",
            version.as_str()
        );
    }
    assert_eq!(
        caps["capabilities"]["m.room_versions"]["default"], "11",
        "the default stays 11"
    );
    let (refused_status, answer) = alice
        .post("/v3/createRoom", &json!({"room_version": "2"}))
        .await;
    assert_eq!(
        refused_status,
        StatusCode::BAD_REQUEST,
        "v2 is out: {answer}"
    );
}

/// A server asks for a v3 event whose ID holds `/`, which arrives percent-encoded in one segment.
#[tokio::test]
async fn an_inbound_event_route_takes_a_v3_id_with_slashes() {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let remote = FakeServer::new(REMOTE);
    remote.trust(&fed.app).await;
    let mut room = remote.make_room(SupportedRoomVersion::V3, ALICE);
    let mut slashed = None;
    for number in 0..300 {
        let id = room
            .message(ALICE, &format!("message {number}"))
            .event_id
            .clone();
        if id.contains('/') {
            slashed = Some(id);
            break;
        }
    }
    let id = slashed.expect("one of the v3 event IDs holds a `/`");
    store_room(&fed.app.pool, &room).await;

    let path = format!("/_matrix/federation/v1/event/{}", encoded(&id));
    let (status, body) = remote.request(&fed.app, "GET", &path, None).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    let served = &body["pdus"][0];
    assert_eq!(
        served["content"]["body"]
            .as_str()
            .map(|text| text.starts_with("message ")),
        Some(true),
        "the PDU is the message: {served}"
    );
    let stored = room
        .events
        .iter()
        .find(|pdu| pdu.event_id == id)
        .map(|pdu| serde_json::to_value(&pdu.json).expect("a PDU is JSON"));
    assert_eq!(Some(served.clone()), stored, "served as stored");
}
