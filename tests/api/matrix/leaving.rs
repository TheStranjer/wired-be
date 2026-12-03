//! Leaving rooms and rejecting invites: the client endpoint and the federation pair.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::{
    matrix::{
        events::{
            builder::{BuildRequest, Pdu, build_create_event, build_event},
            check::Verdict,
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        room_version::SupportedRoomVersion,
    },
    models::{
        matrix_event, matrix_federation_outbox as outbox,
        matrix_invite_room_state::{self, RemoteInvite},
        matrix_room_state::membership_of,
    },
    state::AppState,
    test_db::TestDb,
};

use crate::common::{
    self,
    matrix::{assert_errcode, matrix_user},
    matrix_federation::{FakeServer, FederatingApp, PduSpec, matrix_app_federating},
};

/// The room version every room here has.
const VERSION: SupportedRoomVersion = SupportedRoomVersion::V11;
/// The local room creator, on the app's server.
const ALICE: &str = "@alice:test.example";
/// The server that owns the remote users.
const REMOTE: &str = "remote.test";
/// A remote user, invited to the local room.
const BOB: &str = "@bob:remote.test";
/// A remote user who is not in the room.
const CAROL: &str = "@carol:remote.test";
/// Another server, which hosts nobody in the room.
const OTHER: &str = "other.test";

/// The federating app, the fake servers that call it, and the database slot they use.
struct World {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The federating app.
    fed: FederatingApp,
    /// The server of [`BOB`] and [`CAROL`].
    remote: FakeServer,
    /// A server that has no user in the room.
    other: FakeServer,
}

/// A federating app and two trusted fake servers.
async fn world() -> World {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let remote = FakeServer::new(REMOTE);
    let other = FakeServer::new(OTHER);
    remote.trust(&fed.app).await;
    other.trust(&fed.app).await;
    World {
        _db: db,
        fed,
        remote,
        other,
    }
}

/// Persists `pdu`, which the room must accept.
async fn accept(state: &AppState, pdu: &Pdu) {
    let outcome = persist_event(state, pdu.version, pdu, PersistOptions::default())
        .await
        .expect("the event persists");
    assert!(
        matches!(
            outcome,
            PersistOutcome::Persisted {
                verdict: Verdict::Accepted,
                ..
            }
        ),
        "{} is accepted, got {outcome:?}",
        pdu.event_id
    );
}

/// Builds the event `request` describes the way the server does, and persists it.
async fn send(state: &AppState, request: &BuildRequest<'_>) -> Pdu {
    let pdu = build_event(state, &SystemEventClock, request)
        .await
        .expect("the event builds");
    accept(state, &pdu).await;
    pdu
}

/// Persists a membership event: `sender` sets the membership of `target`.
async fn member(
    state: &AppState,
    room_id: &str,
    sender: &str,
    target: &str,
    membership: &str,
) -> Pdu {
    send(
        state,
        &BuildRequest {
            room_id,
            sender,
            event_type: "m.room.member",
            state_key: Some(target),
            content: &json!({"membership": membership}),
            redacts: None,
        },
    )
    .await
}

/// A room of this server that [`ALICE`] created and joined, with public join rules.
async fn local_room(fed: &FederatingApp) -> String {
    let create = build_create_event(
        fed.signing_key(),
        &SystemEventClock,
        VERSION,
        ALICE,
        &json!({}),
    )
    .expect("the create event builds");
    accept(&fed.state, &create).await;
    let room_id = create.room_id.clone();
    let _join = member(&fed.state, &room_id, ALICE, ALICE, "join").await;
    let _power = send(
        &fed.state,
        &BuildRequest {
            room_id: &room_id,
            sender: ALICE,
            event_type: "m.room.power_levels",
            state_key: Some(""),
            content: &json!({"users": {ALICE: 100}}),
            redacts: None,
        },
    )
    .await;
    let _rules = send(
        &fed.state,
        &BuildRequest {
            room_id: &room_id,
            sender: ALICE,
            event_type: "m.room.join_rules",
            state_key: Some(""),
            content: &json!({"join_rule": "public"}),
            redacts: None,
        },
    )
    .await;
    room_id
}

/// A local room where [`ALICE`] has invited [`BOB`].
async fn room_inviting_bob(world: &World) -> String {
    let room_id = local_room(&world.fed).await;
    let _invite = member(&world.fed.state, &room_id, ALICE, BOB, "invite").await;
    room_id
}

/// The membership `user_id` has in `room_id` in the database, if any.
async fn membership(world: &World, room_id: &str, user_id: &str) -> Option<String> {
    membership_of(&world.fed.app.pool, room_id, user_id)
        .await
        .expect("the membership reads")
        .map(|row| row.membership)
}

/// The path of `make_leave`.
fn make_leave_path(room_id: &str, user_id: &str) -> String {
    format!("/_matrix/federation/v1/make_leave/{room_id}/{user_id}")
}

/// `GET /v1/make_leave` as `fake`.
async fn make_leave(
    world: &World,
    fake: &FakeServer,
    room_id: &str,
    user_id: &str,
) -> (StatusCode, Value) {
    let path = make_leave_path(room_id, user_id);
    fake.request(&world.fed.app, "GET", &path, None).await
}

/// The strings of the JSON list `list`.
fn strings(list: &Value) -> Vec<String> {
    list.as_array()
        .expect("a list")
        .iter()
        .map(|item| item.as_str().expect("a string").to_owned())
        .collect()
}

/// The template `fake` fills in and signs as the leave of `user_id`.
fn signed_leave(fake: &FakeServer, room_id: &str, user_id: &str, template: &Value) -> Pdu {
    let event = &template["event"];
    fake.pdu(
        VERSION,
        &PduSpec {
            room_id: Some(room_id),
            sender: user_id,
            event_type: "m.room.member",
            state_key: Some(user_id),
            content: json!({"membership": "leave"}),
            prev_events: strings(&event["prev_events"]),
            auth_events: strings(&event["auth_events"]),
            depth: event["depth"].as_i64().expect("a depth"),
        },
    )
}

/// `PUT /v2/send_leave` of `pdu` as `fake`.
async fn send_leave(
    world: &World,
    fake: &FakeServer,
    room_id: &str,
    pdu: &Pdu,
) -> (StatusCode, Value) {
    let path = format!(
        "/_matrix/federation/v2/send_leave/{room_id}/{}",
        pdu.event_id
    );
    let body = serde_json::to_value(&pdu.json).expect("a PDU is JSON");
    fake.request(&world.fed.app, "PUT", &path, Some(&body))
        .await
}

/// A user of the origin, invited, gets a template of their leave.
#[tokio::test]
async fn make_leave_gives_an_invited_user_a_template() {
    let world = world().await;
    let room_id = room_inviting_bob(&world).await;

    let (status, body) = make_leave(&world, &world.remote, &room_id, BOB).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(body["room_version"], json!("11"), "the room's version");
    let event = &body["event"];
    assert_eq!(event["type"], json!("m.room.member"), "a member event");
    assert_eq!(event["sender"], json!(BOB), "the user leaves");
    assert_eq!(event["state_key"], json!(BOB), "their own membership");
    assert_eq!(event["room_id"], json!(room_id), "in this room");
    assert_eq!(event["content"], json!({"membership": "leave"}), "a leave");
    assert_eq!(event["origin"], json!("test.example"), "from this server");
    assert!(
        event.get("signatures").is_none() && event.get("hashes").is_none(),
        "it is a template, not a signed event: {event}"
    );
    assert!(
        event["depth"].as_i64().is_some_and(|depth| depth > 1),
        "it has a depth: {event}"
    );
    assert!(
        !strings(&event["prev_events"]).is_empty() && !strings(&event["auth_events"]).is_empty(),
        "it names its prev and auth events: {event}"
    );
}

/// A user who is joined can ask for the template too.
#[tokio::test]
async fn make_leave_gives_a_joined_user_a_template() {
    let world = world().await;
    let room_id = room_inviting_bob(&world).await;
    let _join = member(&world.fed.state, &room_id, BOB, BOB, "join").await;

    let (status, body) = make_leave(&world, &world.remote, &room_id, BOB).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
}

/// A user on another server, a user who is not in the room and an unknown room are refused.
#[tokio::test]
async fn make_leave_refuses_what_it_should() {
    let world = world().await;
    let room_id = room_inviting_bob(&world).await;

    let other_origin = make_leave(&world, &world.other, &room_id, BOB).await;
    assert_errcode(&other_origin, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let not_in_room = make_leave(&world, &world.remote, &room_id, CAROL).await;
    assert_errcode(&not_in_room, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let unknown = make_leave(&world, &world.remote, "!nowhere:test.example", BOB).await;
    assert_errcode(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// The signed leave is verified and persisted: the invite is rejected.
#[tokio::test]
async fn send_leave_persists_the_leave() {
    let world = world().await;
    let room_id = room_inviting_bob(&world).await;
    assert_eq!(
        membership(&world, &room_id, BOB).await.as_deref(),
        Some("invite"),
        "bob starts invited"
    );
    let (_status, template) = make_leave(&world, &world.remote, &room_id, BOB).await;
    let leave = signed_leave(&world.remote, &room_id, BOB, &template);

    let (status, body) = send_leave(&world, &world.remote, &room_id, &leave).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(body, json!({}), "the answer is empty");
    let stored = matrix_event::get(&world.fed.app.pool, &leave.event_id)
        .await
        .expect("the event reads")
        .expect("the leave is stored");
    assert!(
        !stored.outlier && stored.rejected_reason.is_none() && !stored.soft_failed,
        "the leave is a regular, accepted event"
    );
    assert_eq!(
        membership(&world, &room_id, BOB).await.as_deref(),
        Some("leave"),
        "bob's invite is rejected"
    );
    let (again, _body) = send_leave(&world, &world.remote, &room_id, &leave).await;
    assert_eq!(again, StatusCode::OK, "sending it twice is harmless");
}

/// `v1` answers `[200, {}]` and persists the leave, and refuses a non-leave as `v2` does.
#[tokio::test]
async fn send_leave_v1_wraps_the_v2_answer() {
    let world = world().await;
    let room_id = room_inviting_bob(&world).await;
    let (_status, template) = make_leave(&world, &world.remote, &room_id, BOB).await;
    let leave = signed_leave(&world.remote, &room_id, BOB, &template);
    let path = format!(
        "/_matrix/federation/v1/send_leave/{room_id}/{}",
        leave.event_id
    );
    let body = serde_json::to_value(&leave.json).expect("a PDU is JSON");

    let (status, answer) = world
        .remote
        .request(&world.fed.app, "PUT", &path, Some(&body))
        .await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    assert_eq!(answer, json!([200, {}]), "the v2 answer, wrapped");
    assert_eq!(
        membership(&world, &room_id, BOB).await.as_deref(),
        Some("leave"),
        "bob's invite is rejected"
    );

    let join = world.remote.pdu(
        VERSION,
        &PduSpec {
            room_id: Some(room_id.as_str()),
            sender: BOB,
            event_type: "m.room.member",
            state_key: Some(BOB),
            content: json!({"membership": "join"}),
            prev_events: strings(&template["event"]["prev_events"]),
            auth_events: strings(&template["event"]["auth_events"]),
            depth: 7,
        },
    );
    let join_path = format!(
        "/_matrix/federation/v1/send_leave/{room_id}/{}",
        join.event_id
    );
    let join_body = serde_json::to_value(&join.json).expect("a PDU is JSON");
    let refused = world
        .remote
        .request(&world.fed.app, "PUT", &join_path, Some(&join_body))
        .await;
    assert_errcode(&refused, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

/// The event IDs queued for `destination`, oldest first.
async fn queued_for(world: &World, destination: &str) -> Vec<String> {
    outbox::next_batch(&world.fed.app.pool, destination, 100, 100)
        .await
        .expect("the outbox reads")
        .into_iter()
        .filter_map(|row| row.payload.as_str().map(str::to_owned))
        .collect()
}

/// The leave of an invited user is queued for the room's other servers, not for its origin.
#[tokio::test]
async fn send_leave_forwards_the_leave_to_the_other_servers_but_not_the_origin() {
    let world = world().await;
    let room_id = room_inviting_bob(&world).await;
    let dan = "@dan:other.test";
    let _join = member(&world.fed.state, &room_id, dan, dan, "join").await;
    let (_status, template) = make_leave(&world, &world.remote, &room_id, BOB).await;
    let leave = signed_leave(&world.remote, &room_id, BOB, &template);

    let (status, body) = send_leave(&world, &world.remote, &room_id, &leave).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(
        queued_for(&world, OTHER).await,
        std::slice::from_ref(&leave.event_id),
        "the other server in the room is sent the leave"
    );
    assert!(
        !queued_for(&world, REMOTE).await.contains(&leave.event_id),
        "the origin is not sent its own leave"
    );
}

/// A leave that is not one, or not of a user of the origin, or not the event named, is a 400.
#[tokio::test]
async fn send_leave_refuses_a_bad_event() {
    let world = world().await;
    let room_id = room_inviting_bob(&world).await;
    let (_status, template) = make_leave(&world, &world.remote, &room_id, BOB).await;
    let event = &template["event"];

    let join = world.remote.pdu(
        VERSION,
        &PduSpec {
            room_id: Some(room_id.as_str()),
            sender: BOB,
            event_type: "m.room.member",
            state_key: Some(BOB),
            content: json!({"membership": "join"}),
            prev_events: strings(&event["prev_events"]),
            auth_events: strings(&event["auth_events"]),
            depth: 7,
        },
    );
    let not_a_leave = send_leave(&world, &world.remote, &room_id, &join).await;
    assert_errcode(&not_a_leave, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let leave = signed_leave(&world.remote, &room_id, BOB, &template);
    let wrong_origin = send_leave(&world, &world.other, &room_id, &leave).await;
    assert_errcode(&wrong_origin, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let wrong_id = format!("/_matrix/federation/v2/send_leave/{room_id}/$notthisevent");
    let body = serde_json::to_value(&leave.json).expect("a PDU is JSON");
    let renamed = world
        .remote
        .request(&world.fed.app, "PUT", &wrong_id, Some(&body))
        .await;
    assert_errcode(&renamed, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_eq!(
        membership(&world, &room_id, BOB).await.as_deref(),
        Some("invite"),
        "none of them changed bob's membership"
    );
}

/// A leave of a user who is not in the room is refused by the auth rules.
#[tokio::test]
async fn send_leave_refuses_a_user_who_is_not_in_the_room() {
    let world = world().await;
    let room_id = room_inviting_bob(&world).await;
    let (_status, template) = make_leave(&world, &world.remote, &room_id, BOB).await;
    let leave = signed_leave(&world.remote, &room_id, CAROL, &template);

    let refused = send_leave(&world, &world.remote, &room_id, &leave).await;

    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_eq!(
        membership(&world, &room_id, CAROL).await,
        None,
        "carol never was a member"
    );
}

/// A room this server is not in has no leave endpoints.
#[tokio::test]
async fn send_leave_refuses_an_unknown_room() {
    let world = world().await;
    let room_id = room_inviting_bob(&world).await;
    let (_status, template) = make_leave(&world, &world.remote, &room_id, BOB).await;
    let leave = signed_leave(&world.remote, "!nowhere:test.example", BOB, &template);

    let refused = send_leave(&world, &world.remote, "!nowhere:test.example", &leave).await;

    assert_errcode(&refused, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// With the inviting server unreachable the invite is rejected locally.
///
/// The inviting server is a loopback address nothing listens on, so the
/// connection is refused at once.
#[tokio::test]
async fn leaving_rejects_a_remote_invite_when_the_server_is_unreachable() {
    let world = world().await;
    let app = &world.fed.app;
    let bob = matrix_user(app, "bob").await;
    let room_id = "!invited:127.0.0.1:1";
    let invite = RemoteInvite {
        room_id: room_id.to_owned(),
        user_id: bob.user_id.clone(),
        sender: "@alice:127.0.0.1:1".to_owned(),
        event_id: "$invite".to_owned(),
        invite_room_state: json!([]),
    };
    matrix_invite_room_state::upsert(&app.pool, &invite)
        .await
        .expect("the invite stores");

    let (status, body) = bob
        .post(
            &format!("/v3/rooms/{room_id}/leave"),
            &json!({"reason": "no thanks"}),
        )
        .await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(body, json!({}), "the answer is empty");
    let row = membership_of(&app.pool, room_id, &bob.user_id)
        .await
        .expect("the membership reads")
        .expect("bob has a membership");
    assert_eq!(row.membership, "leave", "the invite is rejected");
    let event = matrix_event::get(&app.pool, &row.event_id)
        .await
        .expect("the event reads")
        .expect("the leave is stored");
    assert_eq!(
        event.json["content"],
        json!({"membership": "leave", "reason": "no thanks"}),
        "the request's reason is in the leave"
    );
    let kept = matrix_invite_room_state::get(&app.pool, room_id, &bob.user_id)
        .await
        .expect("the invite reads");
    assert_eq!(kept, None, "the stored invite is dropped");

    let (again, _body) = bob
        .post(&format!("/v3/rooms/{room_id}/leave"), &json!({}))
        .await;
    assert_eq!(again, StatusCode::OK, "leaving twice is harmless");
    let unknown = bob
        .post("/v3/rooms/!nowhere:remote.test/leave", &json!({}))
        .await;
    assert_errcode(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// A member of a room of this server leaves with an event of their own.
#[tokio::test]
async fn leaving_a_local_room_persists_a_leave() {
    let world = world().await;
    let bob = matrix_user(&world.fed.app, "bob").await;
    let room_id = local_room(&world.fed).await;
    let _join = member(
        &world.fed.state,
        &room_id,
        &bob.user_id,
        &bob.user_id,
        "join",
    )
    .await;

    let (status, body) = bob
        .post(
            &format!("/v3/rooms/{room_id}/leave"),
            &json!({"reason": "bye"}),
        )
        .await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    let row = membership_of(&world.fed.app.pool, &room_id, &bob.user_id)
        .await
        .expect("the membership reads")
        .expect("bob has a membership");
    assert_eq!(row.membership, "leave", "bob has left");
    let event = matrix_event::get(&world.fed.app.pool, &row.event_id)
        .await
        .expect("the event reads")
        .expect("the leave is stored");
    assert_eq!(
        event.json["content"],
        json!({"membership": "leave", "reason": "bye"}),
        "the leave carries the reason"
    );
    let (again, _body) = bob
        .post(&format!("/v3/rooms/{room_id}/leave"), &json!({}))
        .await;
    assert_eq!(again, StatusCode::OK, "leaving twice is harmless");
}

/// A banned user cannot leave their way out of the ban.
#[tokio::test]
async fn a_banned_user_cannot_leave() {
    let world = world().await;
    let bob = matrix_user(&world.fed.app, "bob").await;
    let room_id = local_room(&world.fed).await;
    let _ban = member(&world.fed.state, &room_id, ALICE, &bob.user_id, "ban").await;

    let refused = bob
        .post(&format!("/v3/rooms/{room_id}/leave"), &json!({}))
        .await;

    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}
