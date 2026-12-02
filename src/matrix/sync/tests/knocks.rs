//! Tests of `rooms.knock`: knocks on local and remote rooms, accepted, denied and rescinded.

use serde_json::{Value, json};

use super::{
    membership::{
        REMOTE, invite_bob, invited, kinds, left, left_timeline_ids, member_event, remote_room,
        store_remote_member,
    },
    support::{Room, Slot, World, next_batch, ok_sync, world},
};
use crate::models::matrix_knock_room_state::{self, RemoteKnock};

/// The `rooms.knock` entry of `room` in `body`, `Null` when it has none.
fn knocked<'a>(body: &'a Value, room: &Room) -> &'a Value {
    &body["rooms"]["knock"][room.id.as_str()]
}

/// A room of Alice's that takes knocks.
async fn knock_room(world: &World) -> Room {
    let room = world.room().await;
    let _rules = world
        .send(
            &room,
            &world.alice.mxid,
            Slot::state("m.room.join_rules", ""),
            &json!({"join_rule": "knock"}),
        )
        .await;
    room
}

/// Has Bob knock on `room`; returns the knock event's ID.
async fn knock_bob(world: &World, room: &Room) -> String {
    let bob = world.bob.mxid.clone();
    member_event(world, room, &bob, "knock").await
}

#[tokio::test]
async fn a_knock_arrives_with_stripped_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = knock_room(&world).await;
    let _knock = knock_bob(&world, &room).await;

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    let events = &knocked(&body, &room)["knock_state"]["events"];
    assert_eq!(
        kinds(events),
        ["m.room.create", "m.room.join_rules", "m.room.member"],
        "the stripped state, then the knock itself"
    );
    assert_eq!(
        events[1]["content"]["join_rule"],
        json!("knock"),
        "the join rule"
    );
    let member = events
        .as_array()
        .and_then(|list| list.last())
        .expect("last");
    assert_eq!(member["state_key"], json!(bob), "the knocker");
    assert_eq!(member["sender"], json!(bob), "by their own hand");
    assert_eq!(member["content"]["membership"], json!("knock"));
    assert_eq!(body["rooms"]["join"], json!({}), "not joined");
    assert_eq!(body["rooms"]["invite"], json!({}), "not invited");
    assert_eq!(body["rooms"]["leave"], json!({}), "not left");
}

#[tokio::test]
async fn a_knock_is_sent_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = knock_room(&world).await;
    let before = ok_sync(&world.state, &world.bob, None, "").await;
    let _knock = knock_bob(&world, &room).await;

    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&before)), "").await;
    assert_ne!(knocked(&body, &room), &Value::Null, "the new knock");

    let again = ok_sync(&world.state, &world.bob, Some(&next_batch(&body)), "").await;
    assert_eq!(again["rooms"]["knock"], json!({}), "already delivered");
}

#[tokio::test]
async fn an_accepted_knock_moves_to_invite() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = knock_room(&world).await;
    let _knock = knock_bob(&world, &room).await;
    let first = ok_sync(&world.state, &world.bob, None, "").await;
    assert_ne!(knocked(&first, &room), &Value::Null, "knocking first");

    let _invite = invite_bob(&world, &room).await;
    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&first)), "").await;

    assert_eq!(body["rooms"]["knock"], json!({}), "no longer a knock");
    assert_ne!(invited(&body, &room), &Value::Null, "an invite now");
}

#[tokio::test]
async fn a_denied_knock_moves_to_leave() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = knock_room(&world).await;
    let _knock = knock_bob(&world, &room).await;
    let first = ok_sync(&world.state, &world.bob, None, "").await;

    let kick = member_event(&world, &room, &alice, "leave").await;
    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&first)), "").await;

    assert_eq!(body["rooms"]["knock"], json!({}), "no longer a knock");
    assert_eq!(left_timeline_ids(&body, &room), vec![kick], "the denial");
}

#[tokio::test]
async fn a_rescinded_knock_moves_to_leave() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = knock_room(&world).await;
    let _knock = knock_bob(&world, &room).await;
    let first = ok_sync(&world.state, &world.bob, None, "").await;

    let leave = member_event(&world, &room, &bob, "leave").await;
    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&first)), "").await;

    assert_eq!(body["rooms"]["knock"], json!({}), "no longer a knock");
    assert_eq!(
        left_timeline_ids(&body, &room),
        vec![leave],
        "the rescinding"
    );
    assert_ne!(left(&body, &room), &Value::Null, "in the leave section");
}

#[tokio::test]
async fn a_knock_on_another_room_is_filtered_out_by_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = knock_room(&world).await;
    let _knock = knock_bob(&world, &room).await;
    let filter = super::support::filter_query(&json!({"room": {"not_rooms": [room.id]}}));

    let body = ok_sync(&world.state, &world.bob, None, &filter).await;

    assert_eq!(body["rooms"]["knock"], json!({}), "the room is excluded");
}

#[tokio::test]
async fn a_remote_knock_carries_the_stored_knock_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = remote_room();
    store_remote_member(db.pool(), &world, "$remote_knock", "knock").await;
    let stored = RemoteKnock {
        room_id: room.id.clone(),
        user_id: world.bob.mxid.clone(),
        event_id: "$remote_knock".to_owned(),
        server: REMOTE.to_owned(),
        knock_room_state: json!([{
            "type": "m.room.create",
            "state_key": "",
            "sender": format!("@carol:{REMOTE}"),
            "content": {"room_version": "11"},
        }]),
    };
    matrix_knock_room_state::upsert(db.pool(), &stored)
        .await
        .expect("the knock stores");

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    let events = &knocked(&body, &room)["knock_state"]["events"];
    assert_eq!(
        kinds(events),
        ["m.room.create", "m.room.member"],
        "the stored state, then the knock event"
    );
    assert_eq!(events[0]["content"]["room_version"], json!("11"));
    assert_eq!(events[1]["state_key"], json!(world.bob.mxid));
    assert_eq!(events[1]["content"]["membership"], json!("knock"));
}

#[tokio::test]
async fn a_remote_knock_without_stored_state_is_just_the_knock_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = remote_room();
    store_remote_member(db.pool(), &world, "$remote_knock", "knock").await;

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    assert_eq!(
        kinds(&knocked(&body, &room)["knock_state"]["events"]),
        ["m.room.member"],
        "only the knock event"
    );
}

#[tokio::test]
async fn a_rescinded_remote_knock_appears_in_leave() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = remote_room();
    store_remote_member(db.pool(), &world, "$remote_knock", "knock").await;
    let first = ok_sync(&world.state, &world.bob, None, "").await;
    assert_ne!(knocked(&first, &room), &Value::Null, "knocking first");

    store_remote_member(db.pool(), &world, "$remote_leave", "leave").await;
    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&first)), "").await;

    assert_eq!(body["rooms"]["knock"], json!({}), "the knock is gone");
    assert_eq!(
        left_timeline_ids(&body, &room),
        vec!["$remote_leave".to_owned()],
        "the leave event alone"
    );
}
