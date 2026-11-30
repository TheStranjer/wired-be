//! The federation test kit: a fake remote server against the real extractors.

#![cfg(test)]

use axum::http::StatusCode;
use ruma::{CanonicalJsonValue, events::StateEventType};
use serde_json::json;
use wired_be::matrix::{
    federation::auth::sign_request,
    room_version::{SupportedRoomVersion, event_id_for},
    signing::{Outcome, verify_event},
};

use crate::common::{
    self,
    matrix::assert_errcode,
    matrix_federation::{FakeServer, PROBE_PATH, PduSpec, matrix_app_federating, send_federation},
};

/// The name of the fake remote server.
const REMOTE: &str = "remote.test";
/// A user of the fake server.
const ALICE: &str = "@alice:remote.test";
/// Another user of the fake server.
const BOB: &str = "@bob:remote.test";

/// A signed request passes the extractor, which names the signer, query and body included.
#[tokio::test]
async fn a_signed_request_passes_the_extractor() {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;

    let plain = fake.request(&fed.app, "GET", PROBE_PATH, None).await;
    assert_eq!(plain.0, StatusCode::OK, "answered {}", plain.1);
    assert_eq!(plain.1, json!({"origin": REMOTE}), "the signer is named");

    let with_query = fake
        .request(&fed.app, "GET", &format!("{PROBE_PATH}?a=1&b=2"), None)
        .await;
    assert_eq!(with_query.0, StatusCode::OK, "the query is signed too");

    let body = json!({"pdus": [], "edus": []});
    let echoed = fake.request(&fed.app, "PUT", PROBE_PATH, Some(&body)).await;
    assert_eq!(
        echoed,
        (StatusCode::OK, json!({"origin": REMOTE, "body": body})),
        "the body is verified and handed over"
    );

    let version = fake
        .request(&fed.app, "GET", "/_matrix/federation/v1/version", None)
        .await;
    assert_eq!(version.0, StatusCode::OK, "a real endpoint takes it too");
}

/// A request whose signature does not match what was sent is refused.
#[tokio::test]
async fn a_tampered_request_is_refused() {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;
    let ours = fed.signing_key().server_name.clone();

    let signed_path = fake.authorization("GET", PROBE_PATH, &ours, None);
    let other_path = format!("{PROBE_PATH}?tampered=1");
    let moved = send_federation(&fed.app, "GET", &other_path, Some(&signed_path), None).await;
    assert_errcode(&moved, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");

    let signed_body = fake.authorization("PUT", PROBE_PATH, &ours, Some(&json!({"a": 1})));
    let changed = send_federation(
        &fed.app,
        "PUT",
        PROBE_PATH,
        Some(&signed_body),
        Some(&json!({"a": 2})),
    )
    .await;
    assert_errcode(&changed, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");

    let elsewhere = fake.authorization("GET", PROBE_PATH, "other.example", None);
    let misaddressed = send_federation(&fed.app, "GET", PROBE_PATH, Some(&elsewhere), None).await;
    assert_errcode(&misaddressed, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let anonymous = send_federation(&fed.app, "GET", PROBE_PATH, None, None).await;
    assert_errcode(&anonymous, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
}

/// A server whose key was not trusted is refused, and the key ring does not fetch it.
#[tokio::test]
async fn an_untrusted_server_is_refused() {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let stranger = FakeServer::new("stranger.test");

    let refused = stranger.request(&fed.app, "GET", PROBE_PATH, None).await;

    assert_errcode(&refused, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
}

/// `make_room` gives a room whose events the authorisation rules accept, in every version.
#[test]
fn a_made_room_passes_the_auth_rules() {
    for version in SupportedRoomVersion::ALL {
        let fake = FakeServer::new(REMOTE);
        let mut room = fake.make_room(version, ALICE);

        assert_eq!(
            room.events.len(),
            4,
            "{version:?}: create, join, levels, rules"
        );
        room.replay_check()
            .unwrap_or_else(|failure| panic!("{version:?}: {failure}"));
        if version.creates_room_id_from_hash() {
            assert!(
                !room.room_id.contains(':'),
                "a v12 room ID has no server part"
            );
        } else {
            assert!(
                room.room_id.ends_with(":remote.test"),
                "{version:?}: the room is on the fake server"
            );
        }

        let _joined = room.join(BOB);
        let _said = room.message(BOB, "hello");
        assert_eq!(room.events.len(), 6, "{version:?}: a join and a message");
        room.replay_check()
            .unwrap_or_else(|failure| panic!("{version:?}: {failure}"));
        assert!(
            room.state
                .contains_key(&(StateEventType::RoomMember, BOB.to_owned())),
            "{version:?}: the join is in the state"
        );
        assert_eq!(room.pdus().len(), 6, "{version:?}: every event as JSON");
    }
}

/// An event the room's state refuses is refused by the check, and not added by `build`.
#[test]
fn an_event_from_a_stranger_fails_the_check() {
    let fake = FakeServer::new(REMOTE);
    let room = fake.make_room(SupportedRoomVersion::V11, ALICE);

    let intruder = room.build(
        "@mallory:remote.test",
        "m.room.message",
        None,
        &json!({"msgtype": "m.text", "body": "let me in"}),
    );

    assert!(room.check(&intruder).is_err(), "mallory never joined");
    assert_eq!(room.events.len(), 4, "building adds nothing");
}

/// Every event of a room is named by its reference hash and carries a signature that verifies.
#[test]
fn room_events_are_named_and_signed_by_the_fake() {
    for version in SupportedRoomVersion::ALL {
        let fake = FakeServer::new(REMOTE);
        let mut room = fake.make_room(version, ALICE);
        let _said = room.message(ALICE, "signed");
        let keys = fake.public_keys();

        for pdu in &room.events {
            assert_eq!(
                event_id_for(&pdu.json, version).expect("the event hashes"),
                pdu.event_id,
                "{version:?}: the ID is the reference hash"
            );
            assert_eq!(
                verify_event(&pdu.json, &version.room_version_id(), &keys),
                Outcome::Verified,
                "{version:?}: {} verifies",
                pdu.event_id
            );
        }

        let mut forged = room.events.last().expect("a message").json.clone();
        let _old = forged.insert(
            "sender".to_owned(),
            CanonicalJsonValue::String("@mallory:remote.test".to_owned()),
        );
        assert_eq!(
            verify_event(&forged, &version.room_version_id(), &keys),
            Outcome::Fail,
            "{version:?}: a changed event does not verify"
        );
    }
}

/// `pdu` signs what the spec says, and each PDU gets a later timestamp than the last.
#[test]
fn pdu_signs_the_spec() {
    let fake = FakeServer::new(REMOTE);
    let spec = PduSpec {
        room_id: Some("!room:remote.test"),
        sender: ALICE,
        event_type: "m.room.message",
        state_key: None,
        content: json!({"msgtype": "m.text", "body": "hi"}),
        prev_events: vec!["$prev".to_owned()],
        auth_events: vec!["$auth".to_owned()],
        depth: 7,
    };

    let first = fake.pdu(SupportedRoomVersion::V11, &spec);
    let second = fake.pdu(SupportedRoomVersion::V11, &spec);

    assert_eq!(first.depth, 7, "the depth is kept");
    assert_eq!(first.room_id, "!room:remote.test", "the room is kept");
    assert_eq!(first.prev_events, ["$prev"], "the prevs are kept");
    assert_ne!(first.event_id, second.event_id, "the timestamps differ");
    assert_eq!(
        verify_event(
            &first.json,
            &SupportedRoomVersion::V11.room_version_id(),
            &fake.public_keys()
        ),
        Outcome::Verified,
        "the signature verifies"
    );
}

/// The recorder captures what the app's outbound client sends, signature header included.
#[tokio::test]
async fn the_outbound_recorder_captures_a_request() {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let path = "/_matrix/federation/v1/send/txn1";
    let body = json!({"pdus": [], "edus": []});
    let authorization = sign_request(fed.signing_key(), "POST", path, REMOTE, Some(&body))
        .expect("the request signs");
    assert!(fed.outbound.requests().is_empty(), "nothing was sent yet");

    let response = fed
        .state
        .http_client
        .post_bytes(
            &fed.outbound.url(path),
            &[
                ("authorization", authorization.as_str()),
                ("content-type", "application/json"),
            ],
            serde_json::to_vec(&body).expect("the body serialises"),
            1024,
        )
        .await
        .expect("the mock answers");

    assert_eq!(response.status, 200, "the mock accepts everything");
    let seen = fed.outbound.requests();
    assert_eq!(seen.len(), 1, "one request was recorded");
    let request = seen.first().expect("one request");
    assert_eq!(request.method, "POST", "the method");
    assert_eq!(request.uri, path, "the path");
    assert_eq!(
        request.header("authorization"),
        Some(authorization.as_str()),
        "the signature header"
    );
    assert!(
        authorization.starts_with("X-Matrix origin=\"test.example\",destination=\"remote.test\""),
        "signed as the app, to the fake: {authorization}"
    );
    assert_eq!(request.json(), body, "the body");
}
