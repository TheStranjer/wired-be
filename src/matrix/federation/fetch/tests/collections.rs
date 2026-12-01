//! Tests of the endpoints that return lists: state IDs, state, missing events and the auth chain.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{
    encode, only_attempt,
    support::{Mock, ROOM, VERSION, event_in, forged, good, id_of, rig, sign, spawn},
};
use crate::matrix::federation::fetch::{AttemptError, MissingEvents, PduError, StateIds};

/// The route of the `v1` endpoint `endpoint` for `ROOM`.
fn room_path(endpoint: &str) -> String {
    format!("/_matrix/federation/v1/{endpoint}/{}", encode(ROOM))
}

/// A mock that answers `path` with `body`, and the name it runs under.
async fn serving(path: &str, body: Value) -> (Arc<Mock>, String) {
    let mock = Arc::new(Mock::default());
    mock.serve(path, body);
    let destination = spawn(&mock).await;
    (mock, destination)
}

/// The IDs of `pdus`, in order.
fn ids(pdus: &[Value]) -> Vec<String> {
    pdus.iter().map(id_of).collect()
}

/// The state IDs come back as sent, from a request that names the event.
#[tokio::test]
async fn fetch_state_ids_returns_the_ids() {
    let rig = rig().await;
    let path = room_path("state_ids");
    let (mock, destination) = serving(
        &path,
        json!({"pdu_ids": ["$one", "$two"], "auth_chain_ids": ["$three"]}),
    )
    .await;

    let found = rig
        .fetcher()
        .fetch_state_ids(&[destination], ROOM, "$at:remote.example")
        .await
        .expect("the ids");

    assert_eq!(
        found,
        StateIds {
            pdu_ids: vec!["$one".to_owned(), "$two".to_owned()],
            auth_chain_ids: vec!["$three".to_owned()],
        },
        "the ids are returned as sent"
    );
    let seen = mock.seen();
    assert_eq!(
        seen.first().map(|request| request.uri.clone()),
        Some(format!("{path}?event_id={}", encode("$at:remote.example"))),
        "the request names the event"
    );
}

/// An answer whose IDs are not strings is refused.
#[tokio::test]
async fn fetch_state_ids_rejects_a_malformed_answer() {
    let rig = rig().await;
    let (_mock, destination) = serving(
        &room_path("state_ids"),
        json!({"pdu_ids": [1], "auth_chain_ids": []}),
    )
    .await;

    let err = rig
        .fetcher()
        .fetch_state_ids(&[destination], ROOM, "$at")
        .await
        .expect_err("the ids are not strings");

    assert!(
        matches!(only_attempt(err).error, AttemptError::Response(_)),
        "the shape of the answer is refused"
    );
}

/// Verified state and auth chain come back, and unverifiable auth events are left out.
#[tokio::test]
async fn fetch_state_returns_verified_events() {
    let rig = rig().await;
    let state = [good(&rig, 1), good(&rig, 2)];
    let chain = [good(&rig, 3), forged(4)];
    let (_mock, destination) = serving(
        &room_path("state"),
        json!({"pdus": state, "auth_chain": chain}),
    )
    .await;

    let found = rig
        .fetcher()
        .fetch_state(&[destination], ROOM, "$at", VERSION)
        .await
        .expect("the state");

    assert_eq!(
        found
            .pdus
            .iter()
            .map(|pdu| pdu.event_id.clone())
            .collect::<Vec<_>>(),
        ids(&state),
        "every state event is returned, in order"
    );
    assert_eq!(
        found
            .auth_chain
            .iter()
            .map(|pdu| pdu.event_id.clone())
            .collect::<Vec<_>>(),
        ids(&chain[..1]),
        "the forged auth event is dropped"
    );
}

/// One state event that fails its signatures refuses the whole answer.
#[tokio::test]
async fn fetch_state_rejects_a_bad_state_event() {
    let rig = rig().await;
    let bad = forged(2);
    let (_mock, destination) = serving(
        &room_path("state"),
        json!({"pdus": [good(&rig, 1), bad], "auth_chain": []}),
    )
    .await;

    let err = rig
        .fetcher()
        .fetch_state(&[destination], ROOM, "$at", VERSION)
        .await
        .expect_err("a forged state event");

    assert_eq!(
        only_attempt(err).error,
        AttemptError::Pdu(PduError::BadSignature {
            event_id: id_of(&forged(2)),
        }),
        "the forged event is named"
    );
}

/// A state event of another room is refused.
#[tokio::test]
async fn fetch_state_rejects_an_event_of_another_room() {
    let rig = rig().await;
    let stray = sign(&event_in("!other:remote.example", 1), &rig.remote);
    let (_mock, destination) = serving(
        &room_path("state"),
        json!({"pdus": [stray], "auth_chain": []}),
    )
    .await;

    let err = rig
        .fetcher()
        .fetch_state(&[destination], ROOM, "$at", VERSION)
        .await
        .expect_err("an event of another room");

    assert!(
        matches!(
            only_attempt(err).error,
            AttemptError::Pdu(PduError::Malformed(_))
        ),
        "the stray event is refused"
    );
}

/// The missing events are asked for with the request's fields and cut to the limit.
#[tokio::test]
async fn get_missing_events_posts_the_request_and_returns_verified_events() {
    let rig = rig().await;
    let events = [good(&rig, 1), good(&rig, 2), good(&rig, 3)];
    let (mock, destination) =
        serving(&room_path("get_missing_events"), json!({"events": events})).await;
    let earliest = ["$a".to_owned()];
    let latest = ["$b".to_owned(), "$c".to_owned()];

    let found = rig
        .fetcher()
        .get_missing_events(
            &[destination],
            &MissingEvents {
                room_id: ROOM,
                earliest_events: &earliest,
                latest_events: &latest,
                limit: 2,
                min_depth: 3,
            },
            VERSION,
        )
        .await
        .expect("the events");

    assert_eq!(
        found
            .events
            .iter()
            .map(|pdu| pdu.event_id.clone())
            .collect::<Vec<_>>(),
        ids(&events[..2]),
        "two events, in order"
    );
    assert_eq!(found.dropped, 0, "nothing was dropped");
    let seen = mock.seen();
    assert_eq!(
        seen.first().and_then(|request| request.body.clone()),
        Some(json!({
            "earliest_events": ["$a"],
            "latest_events": ["$b", "$c"],
            "limit": 2,
            "min_depth": 3,
        })),
        "the request body carries the fields"
    );
}

/// A missing event that fails its signatures refuses the answer, and the next destination is tried.
#[tokio::test]
async fn get_missing_events_rejects_a_bad_signature() {
    let rig = rig().await;
    let path = room_path("get_missing_events");
    let (_bad_mock, first) = serving(&path, json!({"events": [good(&rig, 1), forged(2)]})).await;
    let (_mock, second) = serving(&path, json!({"events": [good(&rig, 1), good(&rig, 2)]})).await;
    let request = MissingEvents {
        room_id: ROOM,
        earliest_events: &[],
        latest_events: &[],
        limit: 10,
        min_depth: 0,
    };

    let only_first = rig
        .fetcher()
        .get_missing_events(std::slice::from_ref(&first), &request, VERSION)
        .await
        .expect_err("a forged event");
    let both = rig
        .fetcher()
        .get_missing_events(&[first, second], &request, VERSION)
        .await
        .expect("the second destination answers");

    assert_eq!(
        only_attempt(only_first).error,
        AttemptError::Pdu(PduError::BadSignature {
            event_id: id_of(&forged(2)),
        }),
        "the forged event is named"
    );
    assert_eq!(
        both.events.len(),
        2,
        "the second destination's events are used"
    );
}

/// A missing event that is not canonical JSON is dropped and counted, and the rest are kept.
#[tokio::test]
async fn get_missing_events_drops_a_malformed_event() {
    let rig = rig().await;
    let mut bad = event_in(ROOM, 2);
    bad["content"]["bad_val"] = json!(1.1);
    let events = [good(&rig, 1), bad, good(&rig, 3)];
    let (_mock, destination) =
        serving(&room_path("get_missing_events"), json!({"events": events})).await;
    let request = MissingEvents {
        room_id: ROOM,
        earliest_events: &[],
        latest_events: &[],
        limit: 10,
        min_depth: 0,
    };

    let found = rig
        .fetcher()
        .get_missing_events(&[destination], &request, VERSION)
        .await
        .expect("the answer is used");

    assert_eq!(
        found
            .events
            .iter()
            .map(|pdu| pdu.event_id.clone())
            .collect::<Vec<_>>(),
        vec![id_of(&events[0]), id_of(&events[2])],
        "the well-formed events"
    );
    assert_eq!(found.dropped, 1, "the float is dropped and counted");
}

/// An answer without an `events` list is an empty answer.
#[tokio::test]
async fn get_missing_events_takes_an_answer_without_events_as_empty() {
    let rig = rig().await;
    let (_mock, destination) = serving(&room_path("get_missing_events"), json!({})).await;
    let request = MissingEvents {
        room_id: ROOM,
        earliest_events: &[],
        latest_events: &[],
        limit: 10,
        min_depth: 0,
    };

    let found = rig
        .fetcher()
        .get_missing_events(&[destination], &request, VERSION)
        .await
        .expect("an empty answer");

    assert!(found.events.is_empty(), "no events");
    assert_eq!(found.dropped, 0, "none dropped");
}

/// The auth chain comes back verified, without the events that fail.
#[tokio::test]
async fn fetch_event_auth_returns_the_verified_chain() {
    let rig = rig().await;
    let chain = [good(&rig, 1), forged(2), good(&rig, 3)];
    let path = format!(
        "{}/{}",
        room_path("event_auth"),
        encode("$at:remote.example")
    );
    let (_mock, destination) = serving(&path, json!({"auth_chain": chain})).await;

    let found = rig
        .fetcher()
        .fetch_event_auth(&[destination], ROOM, "$at:remote.example", VERSION)
        .await
        .expect("the chain");

    assert_eq!(
        found
            .iter()
            .map(|pdu| pdu.event_id.clone())
            .collect::<Vec<_>>(),
        vec![id_of(&chain[0]), id_of(&chain[2])],
        "the forged event is left out"
    );
}

/// An answer without an `auth_chain` list is refused.
#[tokio::test]
async fn fetch_event_auth_rejects_an_answer_without_a_chain() {
    let rig = rig().await;
    let path = format!("{}/{}", room_path("event_auth"), encode("$at"));
    let (_mock, destination) = serving(&path, json!({"events": []})).await;

    let err = rig
        .fetcher()
        .fetch_event_auth(&[destination], ROOM, "$at", VERSION)
        .await
        .expect_err("no auth_chain");

    assert!(
        matches!(only_attempt(err).error, AttemptError::Response(_)),
        "the shape of the answer is refused"
    );
}
