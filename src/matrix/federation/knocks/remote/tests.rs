//! Tests of knocking on a room through a resident server, and of rescinding the knock.

use serde_json::{Value, json};

use super::*;
use crate::{
    matrix::federation::leaves::{
        mock::{Rig, closed_destination, rig, rig_with, template},
        reject::rescind_remote_knock,
    },
    models::{matrix_event, matrix_room_state::membership_of},
};

/// A room whose ID names no server, so only the `via` servers are tried.
const ROOM_ID: &str = "!roomwithoutserver";

/// The local user who knocks.
fn local_user(rig: &Rig) -> String {
    format!("@bob:{}", rig.server_name())
}

/// The template a resident server hands `user_id` for knocking on [`ROOM_ID`].
fn knock_template(user_id: &str) -> Value {
    json!({
        "room_version": "11",
        "event": {
            "room_id": ROOM_ID,
            "type": "m.room.member",
            "state_key": user_id,
            "sender": user_id,
            "origin_server_ts": 1_700_000_000_000_i64,
            "content": {"membership": "knock"},
            "depth": 5,
            "prev_events": ["$prev"],
            "auth_events": ["$create", "$power", "$rules"],
        },
    })
}

/// What a resident server answers `send_knock` with: the create event, as a full PDU.
fn knock_answer() -> Value {
    json!({"knock_room_state": [{
        "type": "m.room.create",
        "state_key": "",
        "sender": "@alice:remote.example",
        "room_id": ROOM_ID,
        "origin_server_ts": 1,
        "depth": 1,
        "content": {"room_version": "11", "creator": "@alice:remote.example"},
        "signatures": {"remote.example": {"ed25519:a": "AAAA"}},
    }]})
}

/// A request to knock on [`ROOM_ID`] through `via`, with a reason.
fn request(rig: &Rig, via: Vec<String>) -> KnockRequest {
    KnockRequest {
        user_id: local_user(rig),
        room_id: ROOM_ID.to_owned(),
        via,
        alias_server: None,
        content: serde_json::from_value(json!({"reason": "let me in", "displayname": "Bob"}))
            .expect("an object"),
    }
}

/// Makes the mock hand out [`knock_template`] and [`knock_answer`].
fn serve_knock(rig: &Rig) {
    rig.mock
        .answer_make_knock(200, knock_template(&local_user(rig)));
    rig.mock.answer_send_knock(200, knock_answer());
}

/// A knock goes through the resident server: the template is signed and sent, and everything is stored.
#[tokio::test]
async fn a_knock_is_signed_sent_and_stored() {
    let rig = rig().await;
    serve_knock(&rig);
    let room = knock_remote(
        &rig.state,
        request(&rig, vec![rig.mock.destination.clone()]),
    )
    .await
    .expect("the knock goes through");
    assert_eq!(room, ROOM_ID, "the room ID comes back");

    let seen = rig.mock.seen();
    assert_eq!(seen.len(), 2, "one make_knock and one send_knock");
    let make = seen.first().expect("a first request");
    assert_eq!(make.method, "GET", "make_knock is a GET");
    assert!(
        make.uri.starts_with("/_matrix/federation/v1/make_knock/")
            && make.uri.contains("ver=7")
            && make.uri.contains("ver=10")
            && make.uri.contains("ver=11")
            && make.uri.contains("ver=12"),
        "make_knock offers the supported versions with knocking: {}",
        make.uri
    );
    assert!(
        !make.uri.contains("ver=3") && !make.uri.contains("ver=6"),
        "make_knock offers no version without knocking: {}",
        make.uri
    );
    let sent = rig.mock.sent_knock();
    assert_eq!(sent["content"]["membership"], json!("knock"), "a knock");
    assert_eq!(sent["content"]["reason"], json!("let me in"), "the reason");
    assert_eq!(sent["content"]["displayname"], json!("Bob"), "the name");
    assert_eq!(sent["origin"], json!(rig.server_name()), "our origin");
    assert!(
        sent["signatures"][rig.server_name()].is_object(),
        "signed by this server"
    );

    let user_id = local_user(&rig);
    let pool = rig.db.pool();
    let membership = membership_of(pool, ROOM_ID, &user_id)
        .await
        .expect("the membership reads")
        .expect("the user has a membership");
    assert_eq!(membership.membership, "knock", "the user is knocking");
    let event = matrix_event::get(pool, &membership.event_id)
        .await
        .expect("the event reads")
        .expect("the knock is stored");
    assert!(event.outlier, "no state of the room to place it in");
    assert_eq!(event.json, sent, "the stored knock is the one sent");
    let stub = matrix_knock_room_state::get(pool, ROOM_ID, &user_id)
        .await
        .expect("the stub reads")
        .expect("the stub is stored");
    assert_eq!(stub.server, rig.mock.destination, "the server that took it");
    assert_eq!(stub.event_id, membership.event_id, "the knock event");
    assert_eq!(
        stub.knock_room_state,
        json!([{
            "type": "m.room.create",
            "state_key": "",
            "sender": "@alice:remote.example",
            "content": {"room_version": "11", "creator": "@alice:remote.example"},
        }]),
        "the stripped state"
    );
}

/// A server that does not answer is skipped for the next one.
#[tokio::test]
async fn an_unreachable_server_is_skipped() {
    let rig = rig().await;
    serve_knock(&rig);
    let gone = closed_destination().await;
    let via = vec![gone, rig.mock.destination.clone()];
    let room = knock_remote(&rig.state, request(&rig, via))
        .await
        .expect("the second server takes the knock");
    assert_eq!(room, ROOM_ID, "the room ID");
    assert_eq!(rig.mock.seen().len(), 2, "the mock was asked twice");
}

/// A refusal ends the attempt: it is 403 and nothing is stored.
#[tokio::test]
async fn a_refusal_is_forbidden_and_stores_nothing() {
    let rig = rig().await;
    rig.mock.answer_make_knock(
        403,
        json!({"errcode": "M_FORBIDDEN", "error": "You don't have permission to knock"}),
    );
    let error = knock_remote(
        &rig.state,
        request(&rig, vec![rig.mock.destination.clone()]),
    )
    .await
    .expect_err("the knock is refused");
    assert_eq!(error.status.as_u16(), 403, "status");
    assert_eq!(error.errcode, "M_FORBIDDEN", "errcode");
    assert_eq!(error.error, "You don't have permission to knock", "message");

    let membership = membership_of(rig.db.pool(), ROOM_ID, &local_user(&rig))
        .await
        .expect("the membership reads");
    assert_eq!(membership, None, "no membership was stored");
}

/// A room of a version this server does not run is 400 `M_UNSUPPORTED_ROOM_VERSION`.
#[tokio::test]
async fn an_unsupported_room_version_is_refused() {
    let rig = rig().await;
    rig.mock.answer_make_knock(
        400,
        json!({"errcode": "M_INCOMPATIBLE_ROOM_VERSION", "error": "no", "room_version": "1"}),
    );
    let error = knock_remote(
        &rig.state,
        request(&rig, vec![rig.mock.destination.clone()]),
    )
    .await
    .expect_err("the room version is refused");
    assert_eq!(error.errcode, "M_UNSUPPORTED_ROOM_VERSION", "errcode");

    for (version, case) in [
        ("1", "an unknown version"),
        ("3", "v3, which has no knocking"),
        ("6", "v6, which has no knocking"),
    ] {
        let mut other = knock_template(&local_user(&rig));
        other["room_version"] = json!(version);
        rig.mock.answer_make_knock(200, other);
        let named = knock_remote(
            &rig.state,
            request(&rig, vec![rig.mock.destination.clone()]),
        )
        .await
        .expect_err("a template of a version without knocking is refused");
        assert_eq!(named.errcode, "M_UNSUPPORTED_ROOM_VERSION", "{case}");
    }

    let membership = membership_of(rig.db.pool(), ROOM_ID, &local_user(&rig))
        .await
        .expect("the membership reads");
    assert_eq!(membership, None, "no membership was stored");
}

/// A template of a version from 7 on, older than the default, is knocked on.
#[tokio::test]
async fn a_room_of_version_seven_is_knocked_on() {
    let rig = rig().await;
    let mut seven = knock_template(&local_user(&rig));
    seven["room_version"] = json!("7");
    rig.mock.answer_make_knock(200, seven);
    rig.mock.answer_send_knock(200, knock_answer());
    let room = knock_remote(
        &rig.state,
        request(&rig, vec![rig.mock.destination.clone()]),
    )
    .await
    .expect("the knock goes through");
    assert_eq!(room, ROOM_ID, "the room ID comes back");
    let sent = rig.mock.sent_knock();
    assert_eq!(sent["content"]["membership"], json!("knock"), "a knock");
}

/// A template that is not the user's knock is discarded: no server gave the room, 404.
#[tokio::test]
async fn a_wrong_template_is_discarded() {
    let rig = rig().await;
    let user_id = local_user(&rig);
    let mut other_user = knock_template(&user_id);
    other_user["event"]["state_key"] = json!("@mallory:remote.example");
    let mut not_a_knock = knock_template(&user_id);
    not_a_knock["event"]["content"] = json!({"membership": "join"});
    let mut other_room = knock_template(&user_id);
    other_room["event"]["room_id"] = json!("!other:remote.example");
    let mut no_event = knock_template(&user_id);
    no_event["event"] = json!("nothing");
    for (name, answer) in [
        ("another user", other_user),
        ("a join", not_a_knock),
        ("another room", other_room),
        ("no event", no_event),
    ] {
        rig.mock.answer_make_knock(200, answer);
        let error = knock_remote(
            &rig.state,
            request(&rig, vec![rig.mock.destination.clone()]),
        )
        .await
        .expect_err("the template is discarded");
        assert_eq!(error.status.as_u16(), 404, "{name}");
        assert_eq!(error.errcode, "M_NOT_FOUND", "{name}");
    }
    assert!(
        rig.mock
            .seen()
            .iter()
            .all(|seen| !seen.uri.contains("/send_knock/")),
        "nothing was sent"
    );
}

/// An answer without `knock_room_state`, or a failing `send_knock`, is no knock.
#[tokio::test]
async fn an_unusable_send_knock_answer_is_no_knock() {
    let rig = rig().await;
    rig.mock
        .answer_make_knock(200, knock_template(&local_user(&rig)));
    for (status, body) in [
        (200, json!({})),
        (200, json!({"knock_room_state": "no"})),
        (500, json!({"errcode": "M_UNKNOWN", "error": "down"})),
    ] {
        rig.mock.answer_send_knock(status, body);
        let error = knock_remote(
            &rig.state,
            request(&rig, vec![rig.mock.destination.clone()]),
        )
        .await
        .expect_err("no server took the knock");
        assert_eq!(error.errcode, "M_NOT_FOUND", "{status}");
    }
    let membership = membership_of(rig.db.pool(), ROOM_ID, &local_user(&rig))
        .await
        .expect("the membership reads");
    assert_eq!(membership, None, "nothing was stored");
}

/// With no candidate server the knock is 404.
#[tokio::test]
async fn no_server_to_ask_is_not_found() {
    let rig = rig().await;
    let error = knock_remote(&rig.state, request(&rig, Vec::new()))
        .await
        .expect_err("nobody to ask");
    assert_eq!(error.errcode, "M_NOT_FOUND", "errcode");
    assert!(rig.mock.seen().is_empty(), "nobody was asked");
}

/// With federation off the knock is 404 and nobody is asked.
#[tokio::test]
async fn knocking_needs_federation() {
    let rig = rig_with(|config| config.matrix.federation = false.into()).await;
    serve_knock(&rig);
    let error = knock_remote(
        &rig.state,
        request(&rig, vec![rig.mock.destination.clone()]),
    )
    .await
    .expect_err("federation is off");
    assert_eq!(error.errcode, "M_NOT_FOUND", "errcode");
    assert!(rig.mock.seen().is_empty(), "nobody was asked");
}

/// The content of the stored event that is the membership of `user_id` in [`ROOM_ID`].
async fn leave_content(rig: &Rig, user_id: &str) -> Value {
    let pool = rig.db.pool();
    let membership = membership_of(pool, ROOM_ID, user_id)
        .await
        .expect("the membership reads")
        .expect("the user has a membership");
    matrix_event::get(pool, &membership.event_id)
        .await
        .expect("the event reads")
        .expect("the leave event is stored")
        .json["content"]
        .clone()
}

/// Rescinding goes through the server that took the knock and leaves the user in `leave`.
#[tokio::test]
async fn a_knock_is_rescinded_through_the_same_server() {
    let rig = rig().await;
    serve_knock(&rig);
    let user_id = local_user(&rig);
    let via = vec![rig.mock.destination.clone()];
    let _room = knock_remote(&rig.state, request(&rig, via))
        .await
        .expect("the knock goes through");
    let pool = rig.db.pool();
    let stub = matrix_knock_room_state::get(pool, ROOM_ID, &user_id)
        .await
        .expect("the stub reads")
        .expect("the stub is stored");
    rig.mock.answer_make_leave(200, template(ROOM_ID, &user_id));

    rescind_remote_knock(&rig.state, &stub, Some("changed my mind"))
        .await
        .expect("the knock is rescinded");

    let expected = json!({"membership": "leave", "reason": "changed my mind"});
    assert_eq!(rig.mock.sent_leave()["content"], expected, "sent");
    let content = leave_content(&rig, &user_id).await;
    assert_eq!(content, expected, "stored");

    let uris: Vec<String> = rig.mock.seen().into_iter().map(|seen| seen.uri).collect();
    assert!(
        uris.iter().any(|uri| uri.contains("/make_leave/"))
            && uris.iter().any(|uri| uri.contains("/send_leave/")),
        "the server was asked to take the leave: {uris:?}"
    );
    let membership = membership_of(pool, ROOM_ID, &user_id)
        .await
        .expect("the membership reads")
        .expect("the user has a membership");
    assert_eq!(membership.membership, "leave", "the user has left");
    let gone = matrix_knock_room_state::get(pool, ROOM_ID, &user_id)
        .await
        .expect("the stub reads");
    assert_eq!(gone, None, "the stored knock is dropped");
}

/// A server that cannot be reached does not keep the user in the knock.
#[tokio::test]
async fn a_knock_is_rescinded_locally_when_the_server_is_gone() {
    let rig = rig().await;
    let user_id = local_user(&rig);
    let stub = RemoteKnock {
        room_id: ROOM_ID.to_owned(),
        user_id: user_id.clone(),
        event_id: "$knock".to_owned(),
        server: closed_destination().await,
        knock_room_state: json!([]),
    };
    let pool = rig.db.pool();
    matrix_knock_room_state::upsert(pool, &stub)
        .await
        .expect("the stub stores");

    rescind_remote_knock(&rig.state, &stub, None)
        .await
        .expect("an unreachable server does not stop the rescinding");

    assert_eq!(
        leave_content(&rig, &user_id).await,
        json!({"membership": "leave"}),
        "no reason was given"
    );

    let membership = membership_of(pool, ROOM_ID, &user_id)
        .await
        .expect("the membership reads")
        .expect("the user has a membership");
    assert_eq!(membership.membership, "leave", "the user has left");
    assert!(rig.mock.seen().is_empty(), "the mock was never asked");
    let gone = matrix_knock_room_state::get(pool, ROOM_ID, &user_id)
        .await
        .expect("the stub reads");
    assert_eq!(gone, None, "the stored knock is dropped");
}
