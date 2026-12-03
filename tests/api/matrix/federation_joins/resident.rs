//! A room another server created, joined through us: a local user with invite power vouches.

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::{
    matrix::room_version::SupportedRoomVersion,
    models::{matrix_event, matrix_partial_state},
};

use super::{BOB, CAROL, Local, OURS, REMOTE, World, make_join, send_join, signed_join, world};
use crate::common::{
    matrix::assert_errcode,
    matrix_federation::{FakeRoom, store_room},
};

/// The remote creator of the room: not a user of the app's server.
const OWNER: &str = "@owner:remote.test";

/// A restricted room the fake server created, where the local Carol has `carol_level`.
///
/// The invite level is 50. The allowed room is a space the fake server owns,
/// where Bob is joined. Both rooms are stored in the app's database.
async fn restricted_room_elsewhere(
    world: &World,
    version: SupportedRoomVersion,
    carol_level: i64,
) -> FakeRoom {
    let mut space = world.remote.make_room(SupportedRoomVersion::V11, OWNER);
    let _bob = space.join(BOB);
    // A local member: we are in the space, so our copy of it can be trusted.
    let _watcher = space.join(CAROL);
    store_room(&world.fed.app.pool, &space).await;
    let mut room = world.remote.make_room(version, OWNER);
    let _carol = room.join(CAROL);
    let levels = if version.creates_room_id_from_hash() {
        json!({"invite": 50, "users": {CAROL: carol_level}})
    } else {
        json!({"invite": 50, "users": {OWNER: 100, CAROL: carol_level}})
    };
    let _levels = room.send(OWNER, "m.room.power_levels", Some(""), &levels);
    let rules = json!({
        "join_rule": "restricted",
        "allow": [{"type": "m.room_membership", "room_id": space.room_id}],
    });
    let _rules = room.send(OWNER, "m.room.join_rules", Some(""), &rules);
    store_room(&world.fed.app.pool, &room).await;
    let last = room.events.last().expect("the room has events");
    matrix_event::set_forward_extremities(
        &world.fed.app.pool,
        &room.room_id,
        std::slice::from_ref(&last.event_id),
    )
    .await
    .expect("the room's leaf is recorded");
    room
}

/// Bob's `make_join` of `room` offering only its version.
async fn bob_makes_join(world: &World, room: &FakeRoom) -> (StatusCode, Value) {
    make_join(
        world,
        &world.remote,
        &room.room_id,
        BOB,
        &[room.version.as_str()],
    )
    .await
}

/// `make_join` names the local user with invite power, which is not a creator of the room.
async fn the_local_inviter_is_named(version: SupportedRoomVersion) {
    let world = world().await;
    let room = restricted_room_elsewhere(&world, version, 50).await;

    let (status, body) = bob_makes_join(&world, &room).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(
        body["event"]["content"],
        json!({"membership": "join", "join_authorised_via_users_server": CAROL}),
        "Carol authorises the join"
    );
}

/// A v11 room made elsewhere is joined through the local user the power levels name.
#[tokio::test]
async fn make_join_names_the_local_inviter_of_a_v11_room() {
    the_local_inviter_is_named(SupportedRoomVersion::V11).await;
}

/// A v12 room made elsewhere: the creator is not in `users`, the local user is.
#[tokio::test]
async fn make_join_names_the_local_inviter_of_a_v12_room() {
    the_local_inviter_is_named(SupportedRoomVersion::V12).await;
}

/// Complement `TestRestrictedRoomsRemoteJoinFailOver`: we left the allowed room, so cannot tell.
///
/// Our copy still has Bob joined, but it may be stale: the joiner is sent to
/// another server.
#[tokio::test]
async fn an_allowed_room_we_are_not_in_cannot_be_checked() {
    let world = world().await;
    let mut space = world.remote.make_room(SupportedRoomVersion::V11, OWNER);
    let _bob = space.join(BOB);
    store_room(&world.fed.app.pool, &space).await;
    let rules = json!({
        "join_rule": "restricted",
        "allow": [{"type": "m.room_membership", "room_id": space.room_id}],
    });
    let room = Local::create(&world, SupportedRoomVersion::V11, &rules).await;

    let answer = make_join(&world, &world.remote, &room.id, BOB, &["11"]).await;

    assert_errcode(
        &answer,
        StatusCode::BAD_REQUEST,
        "M_UNABLE_TO_AUTHORISE_JOIN",
    );
}

/// A local user below the invite level cannot vouch, so nobody can.
#[tokio::test]
async fn a_local_user_without_invite_power_cannot_vouch() {
    let world = world().await;
    let room = restricted_room_elsewhere(&world, SupportedRoomVersion::V11, 0).await;

    let answer = bob_makes_join(&world, &room).await;

    assert_errcode(&answer, StatusCode::BAD_REQUEST, "M_UNABLE_TO_GRANT_JOIN");
}

/// `send_join` adds our signature to a join the local inviter authorised.
#[tokio::test]
async fn send_join_countersigns_a_join_authorised_by_a_local_user() {
    let world = world().await;
    let room = restricted_room_elsewhere(&world, SupportedRoomVersion::V12, 50).await;
    let (_status, made) = bob_makes_join(&world, &room).await;
    let join = signed_join(&world.remote, room.version, &made["event"]);

    let (status, body) = send_join(&world, &world.remote, &room.room_id, &join, "").await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    let event = &body["event"];
    assert_eq!(
        event["content"]["join_authorised_via_users_server"], CAROL,
        "the voucher stays: {event}"
    );
    assert!(
        event["signatures"][REMOTE].is_object(),
        "their signature stays: {event}"
    );
    assert!(
        event["signatures"][OURS].is_object(),
        "ours is added: {event}"
    );
}

/// While the room's state is partial, both endpoints say 404 so the joiner tries another server.
#[tokio::test]
async fn a_partial_state_room_is_not_found_for_make_and_send_join() {
    let world = world().await;
    let room = restricted_room_elsewhere(&world, SupportedRoomVersion::V11, 50).await;
    let (_status, made) = bob_makes_join(&world, &room).await;
    let join = signed_join(&world.remote, room.version, &made["event"]);
    matrix_partial_state::mark(&world.fed.app.pool, &room.room_id, &[REMOTE.to_owned()])
        .await
        .expect("the room is marked partial");

    let made_again = bob_makes_join(&world, &room).await;
    let sent = send_join(&world, &world.remote, &room.room_id, &join, "").await;

    assert_errcode(&made_again, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(
        made_again.1["error"],
        "Unable to handle /make_join right now; this server is not fully joined.",
        "Synapse's message"
    );
    assert_errcode(&sent, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let stored = matrix_event::get(&world.fed.app.pool, &join.event_id)
        .await
        .expect("the event reads");
    assert!(stored.is_none(), "the join was not stored");

    let mut conn = world.fed.app.pool.acquire().await.expect("a connection");
    matrix_partial_state::finish(&mut conn, &room.room_id)
        .await
        .expect("the state completes");
    drop(conn);
    let (status, body) = bob_makes_join(&world, &room).await;
    assert_eq!(status, StatusCode::OK, "complete again, answered {body}");
}
