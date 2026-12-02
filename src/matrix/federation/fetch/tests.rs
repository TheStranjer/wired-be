//! Tests of fetching one event, of trying destinations in order, and of path encoding.
//!
//! The endpoints that return lists are tested in [`collections`].

mod collections;
mod support;
mod timestamp;

use std::sync::Arc;

use serde_json::{Value, json};

use self::support::{
    Mock, REMOTE, ROOM, VERSION, event, forged, good, id_of, key_of, rig, sign, spawn,
};
use super::{Attempt, AttemptError, FetchError, PduError, encode};
use crate::matrix::{
    federation::client::FederationError,
    room_version::{SupportedRoomVersion, event_id_for},
    signing::{self, to_canonical_object},
};

/// The route of `GET /event/{id}`.
fn event_path(event_id: &str) -> String {
    format!("/_matrix/federation/v1/event/{}", encode(event_id))
}

/// The transaction `/event` answers with, holding `pdu`.
fn transaction(pdu: &Value) -> Value {
    json!({"origin": REMOTE, "origin_server_ts": 1, "pdus": [pdu]})
}

/// The one attempt that `err` reports, which must be an exhausted fetch.
fn only_attempt(err: FetchError) -> Attempt {
    let FetchError::Exhausted(mut attempts) = err else {
        panic!("the fetch should have run out of destinations");
    };
    assert_eq!(attempts.len(), 1, "one destination was offered");
    attempts.remove(0)
}

/// A mock that serves `pdu` as the event `event_id`, and the name it runs under.
async fn serving(event_id: &str, pdu: &Value) -> (Arc<Mock>, String) {
    let mock = Arc::new(Mock::default());
    mock.serve(&event_path(event_id), transaction(pdu));
    let destination = spawn(&mock).await;
    (mock, destination)
}

/// A verified event comes back as sent, with its fields read out.
#[tokio::test]
async fn fetch_event_returns_the_verified_event() {
    let rig = rig().await;
    let pdu = good(&rig, 4);
    let id = id_of(&pdu);
    let (mock, destination) = serving(&id, &pdu).await;

    let found = rig
        .fetcher()
        .fetch_event(&[destination], &id, VERSION)
        .await
        .expect("the event");

    assert_eq!(found.event_id, id, "the event keeps its ID");
    assert_eq!(found.room_id, ROOM, "the room");
    assert_eq!(found.depth, 4, "the depth");
    assert_eq!(found.prev_events, ["$previous"], "the prev_events");
    assert_eq!(found.auth_events, ["$auth"], "the auth_events");
    assert_eq!(
        serde_json::to_value(&found.json).expect("JSON"),
        pdu,
        "the event is returned as it was sent"
    );
    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "one request");
    assert_eq!(
        seen.first().map(|request| request.uri.as_str()),
        Some(event_path(&id).as_str()),
        "the event ID is percent-encoded in the path"
    );
}

/// A v3 event whose ID holds `/` and `+`, signed by the remote server, and its ID.
fn v3_event_with_a_slash(rig: &support::Rig) -> (Value, String) {
    let version = SupportedRoomVersion::V3;
    for n in 0..500 {
        let mut object = to_canonical_object(&event(n)).expect("the event is an object");
        signing::hash_and_sign_event(
            REMOTE,
            &rig.remote.keypair,
            &mut object,
            &version.room_version_id(),
        )
        .expect("the event signs");
        let id = event_id_for(&object, version).expect("the event is named");
        if id.contains('/') && id.contains('+') {
            return (serde_json::to_value(object).expect("JSON"), id);
        }
    }
    panic!("no event hashed to an ID with `/` and `+`");
}

/// A v3 event ID with `/` and `+` goes out percent-encoded in one path segment, and is verified.
#[tokio::test]
async fn fetch_event_percent_encodes_a_v3_event_id() {
    let rig = rig().await;
    let (pdu, id) = v3_event_with_a_slash(&rig);
    let (mock, destination) = serving(&id, &pdu).await;

    let found = rig
        .fetcher()
        .fetch_event(&[destination], &id, SupportedRoomVersion::V3)
        .await
        .expect("the event");

    assert_eq!(found.event_id, id, "the event keeps its standard-base64 ID");
    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "one request");
    let uri = seen.first().map(|request| request.uri.as_str());
    let tail = uri
        .and_then(|text| text.strip_prefix("/_matrix/federation/v1/event/"))
        .expect("the event route");
    assert!(
        !tail.contains('/') && !tail.contains('+') && tail.contains("%2F") && tail.contains("%2B"),
        "`/` and `+` are escaped: {tail}"
    );
}

/// An event whose ID is not the one asked for is refused.
#[tokio::test]
async fn fetch_event_rejects_another_event() {
    let rig = rig().await;
    let wanted = id_of(&good(&rig, 1));
    let other = good(&rig, 2);
    let (_mock, destination) = serving(&wanted, &other).await;

    let err = rig
        .fetcher()
        .fetch_event(std::slice::from_ref(&destination), &wanted, VERSION)
        .await
        .expect_err("the wrong event is refused");

    assert_eq!(
        only_attempt(err),
        Attempt {
            destination,
            error: AttemptError::Pdu(PduError::EventIdMismatch {
                expected: wanted,
                computed: id_of(&other),
            }),
        },
        "the mismatch is reported"
    );
}

/// An event signed with the wrong key is refused.
#[tokio::test]
async fn fetch_event_rejects_a_bad_signature() {
    let rig = rig().await;
    let pdu = forged(5);
    let id = id_of(&pdu);
    let (_mock, destination) = serving(&id, &pdu).await;

    let err = rig
        .fetcher()
        .fetch_event(std::slice::from_ref(&destination), &id, VERSION)
        .await
        .expect_err("the forgery is refused");

    assert_eq!(
        only_attempt(err).error,
        AttemptError::Pdu(PduError::BadSignature { event_id: id }),
        "the signature failure is reported"
    );
}

/// An event signed by a server whose key cannot be had is refused.
#[tokio::test]
async fn fetch_event_rejects_an_unknown_signer() {
    let rig = rig().await;
    let mut unsigned = event(6);
    unsigned["sender"] = json!("@mallory:unknown.example");
    let pdu = sign(&unsigned, &key_of("unknown.example", 5));
    let id = id_of(&pdu);
    let (_mock, destination) = serving(&id, &pdu).await;

    let err = rig
        .fetcher()
        .fetch_event(std::slice::from_ref(&destination), &id, VERSION)
        .await
        .expect_err("an unverifiable event is refused");

    assert_eq!(
        only_attempt(err).error,
        AttemptError::Pdu(PduError::BadSignature { event_id: id }),
        "no key means no verification"
    );
}

/// A good signature over a changed content gives the redacted event.
#[tokio::test]
async fn fetch_event_with_a_wrong_content_hash_is_redacted() {
    let rig = rig().await;
    let signed = good(&rig, 7);
    let id = id_of(&signed);
    let mut tampered = signed;
    tampered["content"]["body"] = json!("something else");
    assert_eq!(
        id_of(&tampered),
        id,
        "redaction hides the change from the ID"
    );
    let (_mock, destination) = serving(&id, &tampered).await;

    let found = rig
        .fetcher()
        .fetch_event(&[destination], &id, VERSION)
        .await
        .expect("the redacted event");

    let redacted = signing::redact(
        &to_canonical_object(&tampered).expect("an object"),
        &VERSION.room_version_id(),
    )
    .expect("redacts");
    assert_eq!(found.json, redacted, "the event is the redacted form");
    assert_eq!(found.event_id, id, "the redacted event keeps its ID");
    assert_eq!(
        serde_json::to_value(&found.json).expect("JSON")["content"],
        json!({}),
        "the content is gone"
    );
}

/// An answer without `pdus` is refused.
#[tokio::test]
async fn fetch_event_rejects_an_answer_without_pdus() {
    let rig = rig().await;
    let pdu = good(&rig, 8);
    let id = id_of(&pdu);
    let mock = Arc::new(Mock::default());
    mock.serve(&event_path(&id), json!({"origin": REMOTE}));
    let destination = spawn(&mock).await;

    let err = rig
        .fetcher()
        .fetch_event(&[destination], &id, VERSION)
        .await
        .expect_err("no pdus");

    assert!(
        matches!(only_attempt(err).error, AttemptError::Response(_)),
        "the shape of the answer is refused"
    );
}

/// A destination that fails is followed by the next one.
#[tokio::test]
async fn fetch_event_falls_over_to_the_next_destination() {
    let rig = rig().await;
    let pdu = good(&rig, 9);
    let id = id_of(&pdu);
    let empty = Arc::new(Mock::default());
    let first = spawn(&empty).await;
    let (second_mock, second) = serving(&id, &pdu).await;

    let found = rig
        .fetcher()
        .fetch_event(&[first, second], &id, VERSION)
        .await
        .expect("the second destination answers");

    assert_eq!(found.event_id, id, "the event came from the second");
    assert_eq!(empty.hits(), 1, "the first was asked and said no");
    assert_eq!(second_mock.hits(), 1, "the second was asked once");
}

/// A destination that sends a bad event is followed by the next one.
#[tokio::test]
async fn fetch_event_falls_over_after_a_bad_event() {
    let rig = rig().await;
    let pdu = good(&rig, 10);
    let id = id_of(&pdu);
    let (_bad_mock, first) = serving(&id, &forged(10)).await;
    let (_mock, second) = serving(&id, &pdu).await;

    let found = rig
        .fetcher()
        .fetch_event(&[first, second], &id, VERSION)
        .await
        .expect("the second destination answers");

    assert_eq!(
        serde_json::to_value(&found.json).expect("JSON"),
        pdu,
        "the good copy is used"
    );
}

/// A destination in back-off is not asked at all.
#[tokio::test]
async fn fetch_event_skips_destinations_that_are_backing_off() {
    let rig = rig().await;
    let pdu = good(&rig, 11);
    let id = id_of(&pdu);
    let (sleeping_mock, sleeping) = serving(&id, &pdu).await;
    let (second_mock, second) = serving(&id, &pdu).await;
    rig.back_off(&sleeping).await;

    let found = rig
        .fetcher()
        .fetch_event(&[sleeping, second], &id, VERSION)
        .await
        .expect("the second destination answers");

    assert_eq!(found.event_id, id, "the event is found");
    assert_eq!(
        sleeping_mock.hits(),
        0,
        "the backing-off destination was skipped"
    );
    assert_eq!(second_mock.hits(), 1, "the other was asked");
}

/// When every destination is backing off, the error says so for each.
#[tokio::test]
async fn fetch_event_reports_destinations_that_were_skipped() {
    let rig = rig().await;
    let id = id_of(&good(&rig, 12));
    let (mock, destination) = serving(&id, &good(&rig, 12)).await;
    rig.back_off(&destination).await;

    let err = rig
        .fetcher()
        .fetch_event(std::slice::from_ref(&destination), &id, VERSION)
        .await
        .expect_err("nobody is asked");

    assert_eq!(
        err,
        FetchError::Exhausted(vec![Attempt {
            destination,
            error: AttemptError::BackingOff,
        }]),
        "the skipped destination is named"
    );
    assert_eq!(mock.hits(), 0, "nothing was sent");
}

/// A failed request is reported with its kind.
#[tokio::test]
async fn fetch_event_reports_a_failed_request() {
    let rig = rig().await;
    let id = id_of(&good(&rig, 13));
    let empty = Arc::new(Mock::default());
    let destination = spawn(&empty).await;

    let err = rig
        .fetcher()
        .fetch_event(&[destination], &id, VERSION)
        .await
        .expect_err("the route is unknown");

    assert!(
        matches!(
            only_attempt(err).error,
            AttemptError::Request(FederationError::Remote { status: 404, .. })
        ),
        "the 404 is the reason"
    );
}

/// With no candidate destination there is nothing to try.
#[tokio::test]
async fn fetch_event_without_destinations_fails() {
    let rig = rig().await;

    let err = rig
        .fetcher()
        .fetch_event(&[], "$event", VERSION)
        .await
        .expect_err("nothing to ask");

    assert_eq!(err, FetchError::NoDestinations, "no destinations");
}

/// Everything but the unreserved characters is percent-encoded, a space as `%20`.
#[test]
fn encode_escapes_what_a_path_cannot_hold() {
    assert_eq!(
        encode("$a:b/c d+e"),
        "%24a%3Ab%2Fc%20d%2Be",
        "reserved characters"
    );
    assert_eq!(
        encode("abc-DEF_0.9~"),
        "abc-DEF_0.9%7E",
        "unreserved ones stay"
    );
}
