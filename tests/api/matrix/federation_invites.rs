//! A remote server invites a local user to its room: `PUT /v2/invite/{roomId}/{eventId}`.

#![cfg(test)]

use axum::http::StatusCode;
use ruma::signatures::PublicKeySet;
use serde_json::{Value, json};
use wired_be::{
    matrix::{
        events::builder::Pdu,
        federation::keyring::PublicKey,
        room_version::SupportedRoomVersion,
        signing::{Outcome, to_canonical_object, verify_event},
    },
    models::{
        matrix_account, matrix_event, matrix_invite_room_state, matrix_room_state::membership_of,
    },
    test_db::TestDb,
};

use crate::common::{
    self,
    matrix::{MatrixClient, assert_errcode, matrix_user},
    matrix_federation::{FakeRoom, FakeServer, FederatingApp, matrix_app_federating},
};

/// The room version every room here has.
const VERSION: SupportedRoomVersion = SupportedRoomVersion::V11;
/// The server of the inviting users.
const REMOTE: &str = "remote.test";
/// A user of the inviting server, who creates the room and invites.
const BOB: &str = "@bob:remote.test";
/// The app's server name.
const OURS: &str = "test.example";
/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// The federating app, the fake servers that call it, and the database slot they use.
struct World {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The federating app.
    fed: FederatingApp,
    /// The server of [`BOB`].
    remote: FakeServer,
    /// Another trusted server, whose users did not send the invites.
    other: FakeServer,
}

/// A federating app and two trusted fake servers.
async fn world() -> World {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let remote = FakeServer::new(REMOTE);
    let other = FakeServer::new("other.test");
    remote.trust(&fed.app).await;
    other.trust(&fed.app).await;
    World {
        _db: db,
        fed,
        remote,
        other,
    }
}

/// The JSON of `pdu`.
fn pdu_json(pdu: &Pdu) -> Value {
    serde_json::to_value(&pdu.json).expect("a PDU is JSON")
}

/// The stripped state of `room`: its create and join rules events.
fn stripped_state(room: &FakeRoom) -> Vec<Value> {
    room.pdus()
        .into_iter()
        .filter(|event| event["type"] == "m.room.create" || event["type"] == "m.room.join_rules")
        .map(|event| {
            json!({
                "type": event["type"],
                "state_key": event["state_key"],
                "sender": event["sender"],
                "content": event["content"],
            })
        })
        .collect()
}

/// The full PDUs of `room` that make its invite state: its create and join rules events.
fn full_state(room: &FakeRoom) -> Vec<Value> {
    room.pdus()
        .into_iter()
        .filter(|event| event["type"] == "m.room.create" || event["type"] == "m.room.join_rules")
        .collect()
}

/// The room [`BOB`] created and the invite of `target` he signs, unsent.
fn invite_of(world: &World, target: &str) -> (FakeRoom, Pdu) {
    invite_in(world, VERSION, target)
}

/// The room of `version` [`BOB`] created and the invite of `target` he signs, unsent.
fn invite_in(world: &World, version: SupportedRoomVersion, target: &str) -> (FakeRoom, Pdu) {
    let room = world.remote.make_room(version, BOB);
    let invite = room.build(BOB, MEMBER, Some(target), &json!({"membership": "invite"}));
    (room, invite)
}

/// The request body for `invite` in `room` declaring `version`, with its full state PDUs.
fn body_of(room: &FakeRoom, invite: &Pdu, version: &str) -> Value {
    json!({
        "event": pdu_json(invite),
        "room_version": version,
        "invite_room_state": full_state(room),
    })
}

/// `PUT /v2/invite/{room}/{eventId}` with `body`, as `fake`.
async fn put_invite(
    world: &World,
    fake: &FakeServer,
    room: &FakeRoom,
    invite: &Pdu,
    body: &Value,
) -> (StatusCode, Value) {
    let path = format!(
        "/_matrix/federation/v2/invite/{}/{}",
        room.room_id, invite.event_id
    );
    fake.request(&world.fed.app, "PUT", &path, Some(body)).await
}

/// The membership `user_id` has in `room_id` in the database, if any.
async fn membership(world: &World, room_id: &str, user_id: &str) -> Option<String> {
    membership_of(&world.fed.app.pool, room_id, user_id)
        .await
        .expect("the membership reads")
        .map(|row| row.membership)
}

/// The event types of the invite section of `room_id` in `/sync` of `user`.
async fn synced_invite(user: &MatrixClient, room_id: &str) -> Option<Vec<Value>> {
    let (status, body) = user.get("/v3/sync").await;
    assert_eq!(status, StatusCode::OK, "sync answered {body}");
    body["rooms"]["invite"][room_id]["invite_state"]["events"]
        .as_array()
        .cloned()
}

/// A valid invite is countersigned, stored as an outlier and shown in `/sync` with its state.
#[tokio::test]
async fn a_valid_invite_is_countersigned_and_synced() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_of(&world, &alice.user_id);
    let body = body_of(&room, &invite, "11");

    let (status, answer) = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    let event = &answer["event"];
    let signed = to_canonical_object(event).expect("canonical JSON");
    let key = world.fed.signing_key();
    let mut keys = world.remote.public_keys();
    let _ours = keys.insert(
        OURS.to_owned(),
        PublicKeySet::from([(
            key.key_id.clone(),
            PublicKey::new(key.keypair.public_key().to_vec()),
        )]),
    );
    assert_eq!(
        verify_event(&signed, &VERSION.room_version_id(), &keys),
        Outcome::Verified,
        "the event verifies"
    );
    assert!(
        event["signatures"][OURS].is_object() && event["signatures"][REMOTE].is_object(),
        "both servers signed: {event}"
    );
    assert_eq!(
        event["content"],
        json!({"membership": "invite"}),
        "the event is the one that was sent"
    );

    let stored = matrix_event::get(&world.fed.app.pool, &invite.event_id)
        .await
        .expect("the event reads")
        .expect("the invite is stored");
    assert!(stored.outlier, "held as an outlier");
    assert!(
        stored.json["signatures"][OURS].is_object(),
        "stored with this server's signature"
    );
    assert_eq!(
        membership(&world, &room.room_id, &alice.user_id)
            .await
            .as_deref(),
        Some("invite"),
        "alice is invited"
    );
    let kept = matrix_invite_room_state::get(&world.fed.app.pool, &room.room_id, &alice.user_id)
        .await
        .expect("the invite reads")
        .expect("the stripped state is kept");
    assert_eq!(kept.sender, BOB, "from bob");
    assert_eq!(kept.event_id, invite.event_id, "for this event");
    assert_eq!(
        kept.invite_room_state,
        Value::Array(stripped_state(&room)),
        "with the state that came along"
    );

    let events = synced_invite(&alice, &room.room_id)
        .await
        .expect("the invite is in sync");
    let types: Vec<&str> = events
        .iter()
        .map(|stripped| stripped["type"].as_str().expect("a type"))
        .collect();
    assert_eq!(
        types,
        ["m.room.create", "m.room.join_rules", MEMBER],
        "the stripped state, then the invite itself"
    );
    let member = events.last().expect("the member event");
    assert_eq!(member["state_key"], json!(alice.user_id), "for alice");
    assert_eq!(member["sender"], json!(BOB), "from bob");
}

/// Sending the same invite again changes nothing and is answered alike.
#[tokio::test]
async fn a_repeated_invite_is_answered_alike() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_of(&world, &alice.user_id);
    let body = body_of(&room, &invite, "11");
    let first = put_invite(&world, &world.remote, &room, &invite, &body).await;

    let second = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_eq!(first.0, StatusCode::OK, "the first answered {}", first.1);
    assert_eq!(second, first, "the second answer is the first");
    assert_eq!(
        membership(&world, &room.room_id, &alice.user_id)
            .await
            .as_deref(),
        Some("invite"),
        "still invited"
    );
}

/// A room version this server does not run is refused, naming the version.
#[tokio::test]
async fn an_unsupported_room_version_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_of(&world, &alice.user_id);
    let body = body_of(&room, &invite, "3");

    let refused = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_errcode(
        &refused,
        StatusCode::BAD_REQUEST,
        "M_INCOMPATIBLE_ROOM_VERSION",
    );
    assert_eq!(
        refused.1["room_version"],
        json!("3"),
        "it names the version"
    );
    assert_eq!(
        membership(&world, &room.room_id, &alice.user_id).await,
        None,
        "nothing was stored"
    );
}

/// An invite of a user of another server is refused.
#[tokio::test]
async fn a_non_local_invitee_is_refused() {
    let world = world().await;
    let (room, invite) = invite_of(&world, "@carol:other.test");
    let body = body_of(&room, &invite, "11");

    let refused = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_errcode(&refused, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_eq!(
        membership(&world, &room.room_id, "@carol:other.test").await,
        None,
        "nothing was stored"
    );
}

/// An invite sent by a user of another server than the caller is refused.
#[tokio::test]
async fn a_sender_not_on_the_origin_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_of(&world, &alice.user_id);
    let body = body_of(&room, &invite, "11");

    let refused = put_invite(&world, &world.other, &room, &invite, &body).await;

    assert_errcode(&refused, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_eq!(
        membership(&world, &room.room_id, &alice.user_id).await,
        None,
        "alice was not invited"
    );
}

/// An event whose content was changed after signing is refused.
#[tokio::test]
async fn a_tampered_invite_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_of(&world, &alice.user_id);
    let mut body = body_of(&room, &invite, "11");
    body["event"]["content"]["displayname"] = json!("Mallory");

    let refused = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_errcode(&refused, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_eq!(
        membership(&world, &room.room_id, &alice.user_id).await,
        None,
        "alice was not invited"
    );
}

/// An event that is not the one the path names is refused.
#[tokio::test]
async fn an_event_with_another_id_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_of(&world, &alice.user_id);
    let body = body_of(&room, &invite, "11");
    let path = format!(
        "/_matrix/federation/v2/invite/{}/$notthisevent",
        room.room_id
    );

    let refused = world
        .remote
        .request(&world.fed.app, "PUT", &path, Some(&body))
        .await;

    assert_errcode(&refused, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

/// An event that is not an invite is refused.
#[tokio::test]
async fn a_join_is_not_an_invite() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let room = world.remote.make_room(VERSION, BOB);
    let join = room.build(
        BOB,
        MEMBER,
        Some(&alice.user_id),
        &json!({"membership": "join"}),
    );
    let body = body_of(&room, &join, "11");

    let refused = put_invite(&world, &world.remote, &room, &join, &body).await;

    assert_errcode(&refused, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

/// An inviter the invitee ignores is refused with a 403.
#[tokio::test]
async fn an_ignored_inviter_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (set, reply) = alice
        .put(
            &format!(
                "/v3/user/{}/account_data/m.ignored_user_list",
                alice.user_id
            ),
            &json!({"ignored_users": {BOB: {}}}),
        )
        .await;
    assert_eq!(set, StatusCode::OK, "the list is set: {reply}");
    let (room, invite) = invite_of(&world, &alice.user_id);
    let body = body_of(&room, &invite, "11");

    let refused = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_eq!(
        membership(&world, &room.room_id, &alice.user_id).await,
        None,
        "alice was not invited"
    );
}

/// An invitee whose account is deactivated is refused with a 403.
#[tokio::test]
async fn a_deactivated_invitee_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let pool = &world.fed.app.pool;
    let account = matrix_account::get_by_localpart(pool, "alice")
        .await
        .expect("the account reads")
        .expect("alice has an account");
    let found = matrix_account::deactivate(pool, account.user_id, false)
        .await
        .expect("the account deactivates");
    assert!(found, "the account had a row");
    let (room, invite) = invite_of(&world, &alice.user_id);
    let body = body_of(&room, &invite, "11");

    let refused = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_USER_DEACTIVATED");
    assert_eq!(
        membership(&world, &room.room_id, &alice.user_id).await,
        None,
        "alice was not invited"
    );
}

/// An invitee with no account is refused with a 403.
#[tokio::test]
async fn an_unknown_invitee_is_refused() {
    let world = world().await;
    let ghost = format!("@ghost:{OURS}");
    let (room, invite) = invite_of(&world, &ghost);
    let body = body_of(&room, &invite, "11");

    let refused = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// A user who is already in the room cannot be invited again.
#[tokio::test]
async fn an_invitee_already_in_the_room_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_of(&world, &alice.user_id);
    set_membership(&world, &room.room_id, &alice.user_id, "join").await;
    let body = body_of(&room, &invite, "11");

    let refused = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_eq!(
        membership(&world, &room.room_id, &alice.user_id)
            .await
            .as_deref(),
        Some("join"),
        "alice is still joined"
    );
}

/// A user banned in a room this server has left (no local user is joined) is invited again.
#[tokio::test]
async fn a_stale_ban_does_not_refuse_an_invite() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_of(&world, &alice.user_id);
    set_membership(&world, &room.room_id, &alice.user_id, "ban").await;
    let body = body_of(&room, &invite, "11");

    let (status, answer) = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    assert_eq!(
        membership(&world, &room.room_id, &alice.user_id)
            .await
            .as_deref(),
        Some("invite"),
        "alice is invited"
    );
}

/// A ban is authoritative while another local user is joined to the room.
#[tokio::test]
async fn a_ban_refuses_an_invite_while_this_server_is_in_the_room() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_of(&world, &alice.user_id);
    set_membership(&world, &room.room_id, &alice.user_id, "ban").await;
    set_membership(&world, &room.room_id, &format!("@carol:{OURS}"), "join").await;
    let body = body_of(&room, &invite, "11");

    let refused = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_eq!(
        membership(&world, &room.room_id, &alice.user_id)
            .await
            .as_deref(),
        Some("ban"),
        "alice is still banned"
    );
}

/// Sends the invite of a new v12 room with `state` as its `invite_room_state`.
async fn invite_v12_with(
    world: &World,
    room: &FakeRoom,
    invite: &Pdu,
    state: Value,
) -> (StatusCode, Value) {
    let mut body = body_of(room, invite, "12");
    body["invite_room_state"] = state;
    put_invite(world, &world.remote, room, invite, &body).await
}

/// Asserts the invite was refused as having invalid stripped state and nothing was stored.
async fn assert_stripped_state_refused(
    world: &World,
    room: &FakeRoom,
    user_id: &str,
    answer: &(StatusCode, Value),
) {
    assert_errcode(answer, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    assert_eq!(
        membership(world, &room.room_id, user_id).await,
        None,
        "nothing was stored"
    );
}

/// A v12 invite with the full PDUs of the room, create event included, is accepted.
#[tokio::test]
async fn a_v12_invite_with_full_state_is_accepted() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_in(&world, SupportedRoomVersion::V12, &alice.user_id);

    let (status, answer) =
        invite_v12_with(&world, &room, &invite, Value::Array(full_state(&room))).await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    let kept = matrix_invite_room_state::get(&world.fed.app.pool, &room.room_id, &alice.user_id)
        .await
        .expect("the invite reads")
        .expect("the stripped state is kept");
    let types: Vec<&str> = kept
        .invite_room_state
        .as_array()
        .expect("a list")
        .iter()
        .map(|event| event["type"].as_str().expect("a type"))
        .collect();
    assert_eq!(types, ["m.room.create", "m.room.join_rules"], "validated");
}

/// A v12 invite without the `m.room.create` event is refused.
#[tokio::test]
async fn a_v12_invite_without_the_create_event_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_in(&world, SupportedRoomVersion::V12, &alice.user_id);
    let no_create: Vec<Value> = full_state(&room)
        .into_iter()
        .filter(|event| event["type"] != "m.room.create")
        .collect();

    let empty = invite_v12_with(&world, &room, &invite, json!([])).await;
    assert_stripped_state_refused(&world, &room, &alice.user_id, &empty).await;
    let partial = invite_v12_with(&world, &room, &invite, Value::Array(no_create)).await;
    assert_stripped_state_refused(&world, &room, &alice.user_id, &partial).await;
}

/// A v12 invite whose state has the create event of another room is refused.
#[tokio::test]
async fn a_v12_invite_with_another_rooms_create_event_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_in(&world, SupportedRoomVersion::V12, &alice.user_id);
    let other = world.remote.make_room(SupportedRoomVersion::V12, BOB);
    let mixed: Vec<Value> = full_state(&other)
        .into_iter()
        .filter(|event| event["type"] == "m.room.create")
        .chain(
            full_state(&room)
                .into_iter()
                .filter(|event| event["type"] != "m.room.create"),
        )
        .collect();

    let refused = invite_v12_with(&world, &room, &invite, Value::Array(mixed)).await;

    assert_stripped_state_refused(&world, &room, &alice.user_id, &refused).await;
}

/// A v12 invite whose entries are the old stripped shape, not PDUs, is refused.
#[tokio::test]
async fn a_v12_invite_with_legacy_stripped_state_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_in(&world, SupportedRoomVersion::V12, &alice.user_id);

    let refused =
        invite_v12_with(&world, &room, &invite, Value::Array(stripped_state(&room))).await;

    assert_stripped_state_refused(&world, &room, &alice.user_id, &refused).await;
}

/// A v12 invite with a state event whose signature is wrong is refused.
#[tokio::test]
async fn a_v12_invite_with_a_bad_signature_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_in(&world, SupportedRoomVersion::V12, &alice.user_id);
    let mut state = full_state(&room);
    for event in &mut state {
        let signatures = event["signatures"][REMOTE]
            .as_object_mut()
            .expect("the event is signed by the remote server");
        for signature in signatures.values_mut() {
            *signature = json!("A".repeat(86));
        }
    }

    let refused = invite_v12_with(&world, &room, &invite, Value::Array(state)).await;

    assert_stripped_state_refused(&world, &room, &alice.user_id, &refused).await;
}

/// A v12 invite whose `invite_room_state` is not a list is bad JSON.
#[tokio::test]
async fn a_v12_invite_with_state_that_is_not_a_list_is_refused() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_in(&world, SupportedRoomVersion::V12, &alice.user_id);

    let refused = invite_v12_with(&world, &room, &invite, json!(1)).await;

    assert_errcode(&refused, StatusCode::BAD_REQUEST, "M_BAD_JSON");
}

/// A v11 invite with the old stripped shape is still accepted, and the state is kept.
#[tokio::test]
async fn a_v11_invite_with_legacy_stripped_state_is_accepted() {
    let world = world().await;
    let alice = matrix_user(&world.fed.app, "alice").await;
    let (room, invite) = invite_of(&world, &alice.user_id);
    let mut body = body_of(&room, &invite, "11");
    body["invite_room_state"] = Value::Array(stripped_state(&room));

    let (status, answer) = put_invite(&world, &world.remote, &room, &invite, &body).await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    let kept = matrix_invite_room_state::get(&world.fed.app.pool, &room.room_id, &alice.user_id)
        .await
        .expect("the invite reads")
        .expect("the stripped state is kept");
    assert_eq!(
        kept.invite_room_state,
        Value::Array(stripped_state(&room)),
        "the legacy entries are kept"
    );
}

/// Writes a `membership` row of `user_id` in `room_id` in the database.
async fn set_membership(world: &World, room_id: &str, user_id: &str, membership: &str) {
    let inserted = sqlx::query(
        "INSERT INTO matrix_memberships
           (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, $3, $4, 1, $2)",
    )
    .bind(room_id)
    .bind(user_id)
    .bind(membership)
    .bind(format!("${membership}-{user_id}"))
    .execute(&world.fed.app.pool)
    .await
    .expect("the membership inserts")
    .rows_affected();
    assert_eq!(inserted, 1, "one membership row was written");
}
