//! Tests of `POST /createRoom` inviting users on other servers, against a mock invitee server.

use axum::{
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use super::tests::{Signed, create_ok, event_order, signed};
use crate::{
    matrix::client::{
        membership::remote_invite::tests::{Behaviour, federating_state, start},
        rooms::members,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The `membership` of `user_id` in the answer of `GET /rooms/{room}/members`, as `who`.
async fn listed_membership(
    state: &AppState,
    who: &Signed,
    room: &str,
    user_id: &str,
) -> Option<String> {
    let response = members::router()
        .with_state(state.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/v3/rooms/{room}/members"))
                .header(AUTHORIZATION, &who.bearer)
                .body(Body::empty())
                .expect("a request"),
        )
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK, "the members list reads");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body reads")
        .to_bytes();
    let answer: Value = serde_json::from_slice(&bytes).expect("JSON");
    answer["chunk"]
        .as_array()
        .expect("a chunk list")
        .iter()
        .find(|event| event["state_key"] == user_id)
        .and_then(|event| event["content"]["membership"].as_str())
        .map(str::to_owned)
}

/// The invites of `room` in the order they were stored, as state keys.
async fn invited_in_order(state: &AppState, room: &str) -> Vec<String> {
    event_order(state, room)
        .await
        .into_iter()
        .skip_while(|(kind, key)| kind != "m.room.member" || key.is_empty())
        .filter(|(kind, _key)| kind == "m.room.member")
        .map(|(_kind, key)| key)
        .collect()
}

#[tokio::test]
async fn a_remote_invitee_is_invited_over_federation_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "cr_ok_a").await;
    let (mock, destination) = start(db.pool(), Behaviour::Countersign).await;
    let bob = format!("@bob:{destination}");

    let room = create_ok(
        &state,
        &alice,
        &json!({"invite": [bob], "preset": "trusted_private_chat", "is_direct": true}),
    )
    .await;

    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "the invitee's server got one invite");
    let request = seen.first().expect("one request");
    assert_eq!(request.room_id, room, "the room is in the path");
    assert_eq!(request.body["event"]["state_key"], bob, "bob is invited");
    assert_eq!(
        request.body["event"]["content"],
        json!({"membership": "invite", "is_direct": true}),
        "is_direct stays in the content"
    );
    let types: Vec<&str> = request.body["invite_room_state"]
        .as_array()
        .expect("a state list")
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert!(
        types.contains(&"m.room.create") && types.contains(&"m.room.join_rules"),
        "the stripped room state goes along: {types:?}"
    );
    let stored = matrix_room_state::current_state_event(&state.db, &room, "m.room.member", &bob)
        .await
        .expect("the state reads")
        .expect("the invite is current state");
    assert_eq!(
        stored.event_id, request.event_id,
        "the sent event is stored"
    );
    assert!(
        stored.json["signatures"][&destination].is_object(),
        "the stored invite is countersigned: {}",
        stored.json
    );
    assert_eq!(
        listed_membership(&state, &alice, &room, &bob)
            .await
            .as_deref(),
        Some("invite"),
        "the members list shows bob as invited"
    );
}

#[tokio::test]
async fn a_refusing_remote_server_does_not_fail_the_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "cr_no_a").await;
    let refusal = json!({"errcode": "M_FORBIDDEN", "error": "No invites from strangers"});
    let (mock, destination) = start(db.pool(), Behaviour::Refuse(403, refusal)).await;
    let bob = format!("@bob:{destination}");

    let room = create_ok(&state, &alice, &json!({"invite": [bob], "name": "Kept"})).await;

    assert_eq!(mock.seen().len(), 1, "the remote server was asked");
    assert_eq!(
        listed_membership(&state, &alice, &room, &bob).await,
        None,
        "the refused invite is not stored"
    );
    assert_eq!(
        listed_membership(&state, &alice, &room, &alice.user_id)
            .await
            .as_deref(),
        Some("join"),
        "the creator is in the room"
    );
}

#[tokio::test]
async fn an_unreachable_remote_server_does_not_fail_the_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "cr_down_a").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let destination = listener.local_addr().expect("an address").to_string();
    drop(listener);
    let bob = format!("@bob:{destination}");

    let room = create_ok(&state, &alice, &json!({"invite": [bob]})).await;

    assert_eq!(
        listed_membership(&state, &alice, &room, &bob).await,
        None,
        "nothing is stored for the unreachable invitee"
    );
}

#[tokio::test]
async fn local_and_remote_invitees_are_all_invited_in_order() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "cr_mix_a").await;
    let carol = signed(db.pool(), &state, "cr_mix_c").await;
    let (down, down_name) = start(db.pool(), Behaviour::Refuse(500, json!({}))).await;
    let (up, up_name) = start(db.pool(), Behaviour::Countersign).await;
    let broken = format!("@dan:{down_name}");
    let remote = format!("@bob:{up_name}");

    let room = create_ok(
        &state,
        &alice,
        &json!({"invite": [broken, carol.user_id, remote]}),
    )
    .await;

    assert_eq!(down.seen().len(), 1, "the failing server was asked once");
    assert_eq!(up.seen().len(), 1, "the working server was asked once");
    assert_eq!(
        listed_membership(&state, &alice, &room, &carol.user_id)
            .await
            .as_deref(),
        Some("invite"),
        "the local invitee is invited"
    );
    assert_eq!(
        listed_membership(&state, &alice, &room, &remote)
            .await
            .as_deref(),
        Some("invite"),
        "the remote invitee after the failed one is invited"
    );
    assert_eq!(
        listed_membership(&state, &alice, &room, &broken).await,
        None,
        "the failed invite is not stored"
    );
    assert_eq!(
        invited_in_order(&state, &room).await,
        [alice.user_id.clone(), carol.user_id.clone(), remote],
        "the invites keep the request's order, after the creator's join"
    );
}
