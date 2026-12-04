//! A remote inviter withdraws their invite of a local user over `/send`.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::{
    matrix::{events::builder::Pdu, room_version::SupportedRoomVersion},
    models::{matrix_event, matrix_invite_room_state, matrix_room_state::membership_of},
    test_db::TestDb,
};

use crate::common::{
    self,
    matrix::{MatrixClient, matrix_user},
    matrix_federation::{FakeRoom, FakeServer, FederatingApp, matrix_app_federating},
};

/// The server of the inviting user.
const REMOTE: &str = "remote.test";
/// The user who creates the room and invites.
const BOB: &str = "@bob:remote.test";
/// Another member of the room, who did not invite.
const CAROL: &str = "@carol:remote.test";
/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The `filter` query asking for left rooms: `{"room":{"include_leave":true}}`.
const WITH_LEFT: &str = "filter=%7B%22room%22%3A%7B%22include_leave%22%3Atrue%7D%7D";

/// The federating app, the inviting server and the invited local user.
struct World {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The federating app.
    fed: FederatingApp,
    /// The server of [`BOB`].
    remote: FakeServer,
    /// The local user who is invited.
    alice: MatrixClient,
}

/// A room of [`BOB`] and what it looked like before it invited anyone.
struct Invited {
    /// The room, with the invite of the local user in its state.
    room: FakeRoom,
    /// The room before the invite: events built from it do not name the invite.
    before: FakeRoom,
}

/// A federating app that trusts the remote server, with the user `alice`.
async fn world() -> World {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let remote = FakeServer::new(REMOTE);
    remote.trust(&fed.app).await;
    let alice = matrix_user(&fed.app, "alice").await;
    World {
        _db: db,
        fed,
        remote,
        alice,
    }
}

/// [`BOB`] creates a room of `version` and invites alice through `PUT /v2/invite`.
async fn invite(world: &World, version: SupportedRoomVersion) -> Invited {
    let before = world.remote.make_room(version, BOB);
    let mut room = before.clone();
    let target = world.alice.user_id.as_str();
    let invite = room
        .send(BOB, MEMBER, Some(target), &json!({"membership": "invite"}))
        .clone();
    let state: Vec<Value> = before
        .pdus()
        .into_iter()
        .filter(|event| event["type"] == "m.room.create" || event["type"] == "m.room.join_rules")
        .collect();
    let body = json!({
        "event": pdu_json(&invite),
        "room_version": version.as_str(),
        "invite_room_state": state,
    });
    let path = format!(
        "/_matrix/federation/v2/invite/{}/{}",
        room.room_id, invite.event_id
    );
    let (status, answer) = world
        .remote
        .request(&world.fed.app, "PUT", &path, Some(&body))
        .await;
    assert_eq!(status, StatusCode::OK, "the invite answered {answer}");
    Invited { room, before }
}

/// The JSON of `pdu`.
fn pdu_json(pdu: &Pdu) -> Value {
    serde_json::to_value(&pdu.json).expect("a PDU is JSON")
}

/// The leave of `target` that `sender` sends, following the last event of `room`.
fn leave_of(room: &FakeRoom, sender: &str, target: &str) -> Pdu {
    room.build(
        sender,
        MEMBER,
        Some(target),
        &json!({"membership": "leave"}),
    )
}

/// Sends `pdu` in the transaction `txn_id` and returns the result it got, `null` when left out.
async fn send(world: &World, txn_id: &str, pdu: &Pdu, raw: &Value) -> Value {
    let path = format!("/_matrix/federation/v1/send/{txn_id}");
    let body = json!({
        "origin": REMOTE,
        "origin_server_ts": 1_700_000_000_000_i64,
        "pdus": [raw],
    });
    let (status, answer) = world
        .remote
        .request(&world.fed.app, "PUT", &path, Some(&body))
        .await;
    assert_eq!(status, StatusCode::OK, "the transaction answered {answer}");
    answer["pdus"][pdu.event_id.as_str()].clone()
}

/// The membership `user_id` has in `room_id`, if any.
async fn membership(world: &World, room_id: &str, user_id: &str) -> Option<String> {
    membership_of(&world.fed.app.pool, room_id, user_id)
        .await
        .expect("the membership reads")
        .map(|row| row.membership)
}

/// The body of `GET /v3/sync` of alice with `query`.
async fn synced(world: &World, query: &str) -> Value {
    let (status, body) = world.alice.get(&format!("/v3/sync?{query}")).await;
    assert_eq!(status, StatusCode::OK, "sync answered {body}");
    body
}

/// Asserts `body` lists `room_id` as left, by `leave`, and not as an invite.
fn assert_left(body: &Value, room_id: &str, leave: &Pdu) {
    assert!(
        body["rooms"]["invite"][room_id].is_null(),
        "no longer an invite: {body}"
    );
    let events = body["rooms"]["leave"][room_id]["timeline"]["events"]
        .as_array()
        .unwrap_or_else(|| panic!("the room is under leave: {body}"));
    assert_eq!(events.len(), 1, "the leave alone: {body}");
    let event = events.first().expect("one event");
    assert_eq!(event["event_id"], json!(leave.event_id), "the rescission");
    assert_eq!(event["sender"], json!(BOB), "sent by the inviter");
    assert_eq!(event["content"]["membership"], json!("leave"), "a leave");
}

/// Asserts the invite of alice to `room_id` still stands.
async fn assert_still_invited(world: &World, room_id: &str) {
    let user_id = world.alice.user_id.as_str();
    assert_eq!(
        membership(world, room_id, user_id).await.as_deref(),
        Some("invite"),
        "still invited"
    );
    let stub = matrix_invite_room_state::get(&world.fed.app.pool, room_id, user_id)
        .await
        .expect("the invite reads");
    assert!(stub.is_some(), "the stored invite is kept");
}

/// A rescission ends the invite, and both kinds of sync list the room as left.
#[tokio::test]
async fn a_rescinded_invite_moves_to_left_rooms() {
    let world = world().await;
    let invited = invite(&world, SupportedRoomVersion::V11).await;
    let room_id = invited.room.room_id.as_str();
    let user_id = world.alice.user_id.as_str();
    let first = synced(&world, WITH_LEFT).await;
    assert!(!first["rooms"]["invite"][room_id].is_null(), "invited");
    let since = first["next_batch"].as_str().expect("a token").to_owned();
    let leave = leave_of(&invited.room, BOB, user_id);

    let result = send(&world, "t1", &leave, &pdu_json(&leave)).await;

    assert_eq!(result, json!({}), "the rescission is accepted");
    assert_eq!(
        membership(&world, room_id, user_id).await.as_deref(),
        Some("leave"),
        "alice has left"
    );
    let stored = matrix_event::get(&world.fed.app.pool, &leave.event_id)
        .await
        .expect("the event reads")
        .expect("the leave is stored");
    assert!(stored.outlier, "held as an outlier");
    let stub = matrix_invite_room_state::get(&world.fed.app.pool, room_id, user_id)
        .await
        .expect("the invite reads");
    assert_eq!(stub, None, "the stored invite is dropped");

    let incremental = synced(&world, &format!("since={since}&{WITH_LEFT}")).await;
    assert_left(&incremental, room_id, &leave);
    let initial = synced(&world, WITH_LEFT).await;
    assert_left(&initial, room_id, &leave);
}

/// The room version of an invite-only room comes from the invite's stripped create event.
#[tokio::test]
async fn a_rescission_is_taken_in_the_version_of_the_invite() {
    let world = world().await;
    let invited = invite(&world, SupportedRoomVersion::V12).await;
    let user_id = world.alice.user_id.as_str();
    let leave = leave_of(&invited.room, BOB, user_id);

    let result = send(&world, "t1", &leave, &pdu_json(&leave)).await;

    assert_eq!(result, json!({}), "accepted under its v12 ID");
    assert_eq!(
        membership(&world, &invited.room.room_id, user_id)
            .await
            .as_deref(),
        Some("leave"),
        "alice has left"
    );
}

/// A leave sent by someone other than the inviter is dropped.
#[tokio::test]
async fn a_leave_by_another_user_is_dropped() {
    let world = world().await;
    let mut invited = invite(&world, SupportedRoomVersion::V11).await;
    let _joined = invited.room.join(CAROL);
    let leave = leave_of(&invited.room, CAROL, &world.alice.user_id);

    let result = send(&world, "t1", &leave, &pdu_json(&leave)).await;

    assert_eq!(result, Value::Null, "dropped: left out of the answer");
    assert_still_invited(&world, &invited.room.room_id).await;
}

/// A leave that does not name the invite in its `auth_events` is dropped.
#[tokio::test]
async fn a_leave_without_the_invite_in_its_auth_events_is_dropped() {
    let world = world().await;
    let invited = invite(&world, SupportedRoomVersion::V11).await;
    let leave = leave_of(&invited.before, BOB, &world.alice.user_id);

    let result = send(&world, "t1", &leave, &pdu_json(&leave)).await;

    assert_eq!(result, Value::Null, "dropped: left out of the answer");
    assert_still_invited(&world, &invited.room.room_id).await;
}

/// A leave of a local user who has no invite is dropped.
#[tokio::test]
async fn a_leave_of_a_user_with_no_invite_is_dropped() {
    let world = world().await;
    let dave = matrix_user(&world.fed.app, "dave").await;
    let invited = invite(&world, SupportedRoomVersion::V11).await;
    let leave = leave_of(&invited.room, BOB, &dave.user_id);

    let result = send(&world, "t1", &leave, &pdu_json(&leave)).await;

    assert_eq!(result, Value::Null, "dropped: left out of the answer");
    assert_eq!(
        membership(&world, &invited.room.room_id, &dave.user_id).await,
        None,
        "dave got no membership"
    );
    assert_still_invited(&world, &invited.room.room_id).await;
}

/// A rescission whose signature does not verify is dropped.
#[tokio::test]
async fn a_rescission_with_a_bad_signature_is_dropped() {
    let world = world().await;
    let invited = invite(&world, SupportedRoomVersion::V11).await;
    let leave = leave_of(&invited.room, BOB, &world.alice.user_id);
    let mut raw = pdu_json(&leave);
    let signatures = raw["signatures"][REMOTE]
        .as_object_mut()
        .expect("the event is signed by the remote server");
    for signature in signatures.values_mut() {
        *signature = json!("A".repeat(86));
    }

    let result = send(&world, "t1", &leave, &raw).await;

    assert!(result["error"].is_string(), "refused: {result}");
    assert_still_invited(&world, &invited.room.room_id).await;
}

/// A rescission that does not fit the room version's format is refused.
#[tokio::test]
async fn a_malformed_rescission_is_refused() {
    let world = world().await;
    let invited = invite(&world, SupportedRoomVersion::V11).await;
    let leave = leave_of(&invited.room, BOB, &world.alice.user_id);
    let mut raw = pdu_json(&leave);
    raw["depth"] = json!(-1);
    let path = "/_matrix/federation/v1/send/t1";
    let body = json!({"origin": REMOTE, "origin_server_ts": 1, "pdus": [raw]});

    let (status, answer) = world
        .remote
        .request(&world.fed.app, "PUT", path, Some(&body))
        .await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    let results = answer["pdus"].as_object().expect("a pdus object");
    assert!(
        results.values().all(|result| result["error"].is_string()),
        "refused: {answer}"
    );
    assert_still_invited(&world, &invited.room.room_id).await;
}
