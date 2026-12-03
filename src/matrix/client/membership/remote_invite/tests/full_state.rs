//! Tests of the `invite_room_state` an outbound invite carries: full PDUs (MSC4311).
//!
//! The second test invites a user of another `WiredBE`, served in process on
//! loopback with its own database, so its inbound check judges the list.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use super::{
    super::super::tests::{Signed, act, membership, post_json, signed},
    Behaviour, federating_state, start,
};
use crate::{
    config::Toggle,
    matrix::{
        client::sync,
        federation,
        media::test_rig::{key_of, trust, with_matrix},
    },
    state::AppState,
    test_support::app_state_with,
};

/// A named room of `version` made by `who`.
async fn named_room(state: &AppState, who: &Signed, version: &str) -> String {
    let (status, answer) = post_json(
        state,
        &who.bearer,
        "/v3/createRoom",
        &json!({"room_version": version, "name": "Lobby"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"].as_str().expect("a room_id").to_owned()
}

/// Asserts `event` is a whole PDU signed by `server`.
fn assert_full_pdu(event: &Value, server: &str) {
    assert!(event["origin_server_ts"].is_i64(), "a timestamp: {event}");
    assert!(event["auth_events"].is_array(), "auth events: {event}");
    assert!(event["prev_events"].is_array(), "prev events: {event}");
    assert!(event["depth"].is_i64(), "a depth: {event}");
    assert!(event["hashes"].is_object(), "hashes: {event}");
    assert!(event["signatures"][server].is_object(), "signed: {event}");
    assert!(event.get("unsigned").is_none(), "no unsigned: {event}");
}

/// The state key of the `kind` event in `events`, if there is one.
fn state_key_of<'e>(events: &'e [Value], kind: &str) -> Option<&'e str> {
    events
        .iter()
        .find(|event| event["type"] == kind)
        .and_then(|event| event["state_key"].as_str())
}

#[tokio::test]
async fn the_invite_room_state_is_full_pdus_in_old_and_new_versions() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "ri_full_a").await;
    let (mock, destination) = start(db.pool(), Behaviour::Countersign).await;
    let remote = format!("@far:{destination}");

    for version in ["11", "12"] {
        let room = named_room(&state, &alice, version).await;

        let result = act(&state, &alice, &room, "invite", &json!({"user_id": remote})).await;

        assert_eq!(result.0, StatusCode::OK, "v{version} answers {}", result.1);
        let seen = mock.seen();
        let request = seen.last().expect("a request");
        assert_eq!(request.body["room_version"], version, "the version");
        let events = request.body["invite_room_state"]
            .as_array()
            .expect("a state list");
        for event in events {
            assert_full_pdu(event, &state.config.matrix.server_name);
        }
        for kind in ["m.room.create", "m.room.join_rules", "m.room.name"] {
            assert_eq!(state_key_of(events, kind), Some(""), "v{version} {kind}");
        }
        assert_eq!(
            state_key_of(events, "m.room.member"),
            Some(alice.user_id.as_str()),
            "v{version} the inviter's member event"
        );
        let members = events
            .iter()
            .filter(|event| event["type"] == "m.room.member")
            .count();
        assert_eq!(members, 1, "v{version} no other member event");
    }
}

/// Serves the federation API of a second `WiredBE` over `pool`; gives its state and server name.
async fn start_wiredbe(pool: &PgPool) -> (AppState, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let name = listener.local_addr().expect("an address").to_string();
    let state = with_matrix(
        app_state_with(pool, |config| {
            config.rate_limit.enabled = Toggle::new(false);
            config.matrix.federation = true.into();
            config.matrix.server_name.clone_from(&name);
        }),
        pool,
    );
    let app = Router::new()
        .nest("/_matrix/federation", federation::router())
        .with_state(state.clone());
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("second server stopped: {err}");
        }
    }));
    (state, name)
}

/// The `invite_state` events `/sync` of `who` shows for `room`.
async fn synced_invite_state(state: &AppState, who: &Signed, room: &str) -> Vec<Value> {
    let app = Router::new()
        .nest("/_matrix/client", sync::router())
        .with_state(state.clone());
    let request = Request::get("/_matrix/client/v3/sync")
        .header(AUTHORIZATION, &who.bearer)
        .body(Body::empty())
        .expect("a request");
    let response = app.oneshot(request).await.expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK, "sync answers");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body reads")
        .to_bytes();
    let body: Value = serde_json::from_slice(&bytes).expect("JSON");
    body["rooms"]["invite"][room]["invite_state"]["events"]
        .as_array()
        .cloned()
        .expect("the invite is in sync")
}

#[tokio::test]
async fn another_wiredbe_accepts_a_v12_invite_and_syncs_it_stripped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let other_db = crate::test_db::test_db().await.expect("a second slot");
    let state = federating_state(db.pool());
    let (other, destination) = start_wiredbe(other_db.pool()).await;
    trust(db.pool(), &key_of(&destination, 7)).await;
    trust(
        other_db.pool(),
        &key_of(&state.config.matrix.server_name, 7),
    )
    .await;
    let alice = signed(db.pool(), &state, "ri_two_a").await;
    let bob = signed(other_db.pool(), &other, "ri_two_b").await;
    let room = named_room(&state, &alice, "12").await;

    let result = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": bob.user_id}),
    )
    .await;

    assert_eq!(result.0, StatusCode::OK, "the invite answers {}", result.1);
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("invite"),
        "the inviting server stores the invite"
    );
    let events = synced_invite_state(&other, &bob, &room).await;
    for event in &events {
        let mut keys: Vec<&str> = event
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["content", "sender", "state_key", "type"], "stripped");
    }
    assert_eq!(
        state_key_of(&events, "m.room.create"),
        Some(""),
        "the create event: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event["state_key"] == bob.user_id.as_str()),
        "the invite itself: {events:?}"
    );
}
