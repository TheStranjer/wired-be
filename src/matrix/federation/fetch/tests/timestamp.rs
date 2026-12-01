//! Tests of asking servers for the event nearest a timestamp.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{
    encode,
    support::{Mock, ROOM, rig, spawn},
};
use crate::{
    matrix::federation::fetch::{FetchError, TimestampHit, TimestampRequest},
    models::matrix_event::Direction,
};

/// The route of `/timestamp_to_event` for `ROOM`.
fn path() -> String {
    format!("/_matrix/federation/v1/timestamp_to_event/{}", encode(ROOM))
}

/// The request for the event after `ts`.
const fn after(ts: i64) -> TimestampRequest<'static> {
    TimestampRequest {
        room_id: ROOM,
        ts,
        direction: Direction::Forwards,
    }
}

/// A mock that answers `/timestamp_to_event` with `body`, and the name it runs under.
async fn serving(body: Value) -> (Arc<Mock>, String) {
    let mock = Arc::new(Mock::default());
    mock.serve(&path(), body);
    let destination = spawn(&mock).await;
    (mock, destination)
}

/// The event is read from the answer, and the request names the timestamp and direction.
#[tokio::test]
async fn the_named_event_is_returned() {
    let rig = rig().await;
    let (mock, destination) = serving(json!({"event_id": "$near", "origin_server_ts": 42})).await;

    let hit = rig
        .fetcher()
        .timestamp_to_event(std::slice::from_ref(&destination), &after(40))
        .await
        .expect("an event");

    assert_eq!(
        hit,
        TimestampHit {
            server: destination,
            event_id: "$near".to_owned(),
            origin_server_ts: 42,
        },
        "the event and who named it"
    );
    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "one request");
    assert_eq!(
        seen.first().map(|request| request.uri.clone()),
        Some(format!("{}?ts=40&dir=f", path())),
        "the timestamp and the direction are in the query"
    );
}

/// Looking backwards asks with `dir=b`.
#[tokio::test]
async fn looking_backwards_asks_for_b() {
    let rig = rig().await;
    let (mock, destination) = serving(json!({"event_id": "$near", "origin_server_ts": 42})).await;
    let request = TimestampRequest {
        direction: Direction::Backwards,
        ..after(50)
    };

    let _hit = rig
        .fetcher()
        .timestamp_to_event(&[destination], &request)
        .await
        .expect("an event");

    assert_eq!(
        mock.seen().first().map(|seen| seen.uri.clone()),
        Some(format!("{}?ts=50&dir=b", path())),
        "dir is b"
    );
}

/// A server that has no such event is skipped for the next one.
#[tokio::test]
async fn a_server_with_no_answer_is_skipped() {
    let rig = rig().await;
    let (_empty, silent) = serving(json!({"nonsense": true})).await;
    let missing = Arc::new(Mock::default());
    let absent = spawn(&missing).await;
    let (_mock, useful) = serving(json!({"event_id": "$near", "origin_server_ts": 7})).await;

    let hit = rig
        .fetcher()
        .timestamp_to_event(&[absent, silent, useful.clone()], &after(0))
        .await
        .expect("the last server answers");

    assert_eq!(hit.server, useful, "the third destination answered");
    assert_eq!(missing.hits(), 1, "the 404 was tried");
}

/// An answer that is not an event ID and a timestamp is refused.
#[tokio::test]
async fn an_unusable_answer_is_refused() {
    let rig = rig().await;
    for body in [
        json!({"event_id": "nope", "origin_server_ts": 1}),
        json!({"event_id": "$a"}),
        json!({"event_id": "$a", "origin_server_ts": "soon"}),
    ] {
        let (_mock, destination) = serving(body.clone()).await;

        let err = rig
            .fetcher()
            .timestamp_to_event(&[destination], &after(0))
            .await
            .expect_err("the answer is no use");

        assert!(
            matches!(err, FetchError::Exhausted(_)),
            "{body} is refused: {err:?}"
        );
    }
}

/// With no destinations there is nobody to ask.
#[tokio::test]
async fn no_destinations_is_an_error() {
    let rig = rig().await;

    let err = rig
        .fetcher()
        .timestamp_to_event(&[], &after(0))
        .await
        .expect_err("nobody to ask");

    assert_eq!(err, FetchError::NoDestinations, "no destinations");
}
