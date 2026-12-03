//! Tests of `rooms.invite` and `rooms.leave`: invites, rejections, kicks, bans and forgotten rooms.

use serde_json::{Value, json};
use sqlx::PgPool;

use super::support::{Room, Slot, World, filter_query, ids, joined, next_batch, ok_sync, world};
use crate::models::{
    matrix_event::{self, NewMatrixEvent},
    matrix_invite_room_state::{self, RemoteInvite},
    matrix_room_state::{StateChange, apply_current_state_delta, forget_room},
};

/// The `rooms.invite` entry of `room` in `body`, `Null` when it has none.
pub(super) fn invited<'a>(body: &'a Value, room: &Room) -> &'a Value {
    &body["rooms"]["invite"][room.id.as_str()]
}

/// The `rooms.leave` entry of `room` in `body`, `Null` when it has none.
pub(super) fn left<'a>(body: &'a Value, room: &Room) -> &'a Value {
    &body["rooms"]["leave"][room.id.as_str()]
}

/// The event IDs of the timeline of the left `room`.
pub(super) fn left_timeline_ids(body: &Value, room: &Room) -> Vec<String> {
    ids(&left(body, room)["timeline"]["events"])
}

/// The `type` of each event of a list of events.
pub(super) fn kinds(events: &Value) -> Vec<&str> {
    events
        .as_array()
        .expect("a list of events")
        .iter()
        .map(|event| event["type"].as_str().expect("an event type"))
        .collect()
}

/// Has Alice invite Bob to `room`; returns the invite event's ID.
pub(super) async fn invite_bob(world: &World, room: &Room) -> String {
    let bob = world.bob.mxid.clone();
    world
        .send(
            room,
            &world.alice.mxid,
            Slot::state("m.room.member", &bob),
            &json!({"membership": "invite"}),
        )
        .await
}

/// Sends a member event for Bob to `room` as `sender`; returns its ID.
pub(super) async fn member_event(
    world: &World,
    room: &Room,
    sender: &str,
    membership: &str,
) -> String {
    let bob = world.bob.mxid.clone();
    world
        .send(
            room,
            sender,
            Slot::state("m.room.member", &bob),
            &json!({"membership": membership}),
        )
        .await
}

#[tokio::test]
async fn an_invite_arrives_with_stripped_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _name = world
        .send(
            &room,
            &alice,
            Slot::state("m.room.name", ""),
            &json!({"name": "Lobby"}),
        )
        .await;
    let _topic = world.topic(&room, "Chat").await;
    let _invite = invite_bob(&world, &room).await;

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    let events = &invited(&body, &room)["invite_state"]["events"];
    assert_eq!(
        kinds(events),
        [
            "m.room.create",
            "m.room.join_rules",
            "m.room.name",
            "m.room.topic",
            "m.room.member"
        ],
        "the stripped state, then the invite itself"
    );
    for event in events.as_array().expect("events") {
        let mut keys: Vec<&str> = event
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["content", "sender", "state_key", "type"], "stripped");
    }
    let member = events
        .as_array()
        .and_then(|list| list.last())
        .expect("last");
    assert_eq!(member["state_key"], json!(bob), "the invitee");
    assert_eq!(member["sender"], json!(alice), "the inviter");
    assert_eq!(member["content"]["membership"], json!("invite"));
    assert_eq!(
        events[2]["content"]["name"],
        json!("Lobby"),
        "the room name"
    );
    assert_eq!(body["rooms"]["join"], json!({}), "not joined");
    assert_eq!(body["rooms"]["leave"], json!({}), "not left");
}

#[tokio::test]
async fn an_invite_is_sent_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = world.room().await;
    let before = ok_sync(&world.state, &world.bob, None, "").await;
    let _invite = invite_bob(&world, &room).await;

    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&before)), "").await;
    assert_ne!(invited(&body, &room), &Value::Null, "the new invite");

    let again = ok_sync(&world.state, &world.bob, Some(&next_batch(&body)), "").await;
    assert_eq!(again["rooms"]["invite"], json!({}), "already delivered");
}

#[tokio::test]
async fn an_accepted_invite_moves_to_join() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _invite = invite_bob(&world, &room).await;
    let first = ok_sync(&world.state, &world.bob, None, "").await;
    assert_ne!(invited(&first, &room), &Value::Null, "invited first");

    let join = world.join(&room, &bob).await;
    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&first)), "").await;

    assert_eq!(body["rooms"]["invite"], json!({}), "no longer an invite");
    assert_eq!(body["rooms"]["leave"], json!({}), "not left");
    let entry = joined(&body, &room);
    assert!(
        ids(&entry["timeline"]["events"]).contains(&join),
        "the join is in the timeline"
    );
    assert_eq!(
        entry["timeline"]["limited"],
        json!(false),
        "the room is sent whole"
    );
}

#[tokio::test]
async fn a_rejected_invite_appears_in_leave() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _invite = invite_bob(&world, &room).await;
    let first = ok_sync(&world.state, &world.bob, None, "").await;

    let rejection = member_event(&world, &room, &bob, "leave").await;
    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&first)), "").await;

    assert_eq!(body["rooms"]["invite"], json!({}), "the invite is gone");
    assert_eq!(body["rooms"]["join"], json!({}), "never joined");
    assert_eq!(
        left_timeline_ids(&body, &room),
        vec![rejection],
        "the leave event alone"
    );
    assert_eq!(
        left(&body, &room)["state"],
        json!({"events": []}),
        "no state for a user who was never in the room"
    );
}

#[tokio::test]
async fn a_kick_arrives_with_the_timeline_up_to_the_leave() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _join = world.join(&room, &bob).await;
    let first = ok_sync(&world.state, &world.bob, None, "").await;
    assert_ne!(joined(&first, &room), &Value::Null, "Bob is joined");

    let before = world.message(&room, &alice, "before").await;
    let kick = member_event(&world, &room, &alice, "leave").await;
    let _after = world.message(&room, &alice, "after").await;
    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&first)), "").await;

    assert_eq!(
        left_timeline_ids(&body, &room),
        vec![before, kick],
        "up to and including the kick"
    );
    assert_eq!(
        left(&body, &room)["timeline"]["limited"],
        json!(false),
        "it all fits"
    );
    assert_eq!(body["rooms"]["join"], json!({}), "only in leave now");
    assert_eq!(
        left(&body, &room)["state"],
        json!({"events": []}),
        "Bob had the state already"
    );
}

#[tokio::test]
async fn a_ban_appears_in_leave() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _join = world.join(&room, &bob).await;
    let first = ok_sync(&world.state, &world.bob, None, "").await;

    let ban = member_event(&world, &room, &alice, "ban").await;
    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&first)), "").await;

    assert_eq!(left_timeline_ids(&body, &room), vec![ban], "the ban");
    assert_eq!(body["rooms"]["join"], json!({}), "only in leave now");
}

#[tokio::test]
async fn include_leave_lists_left_rooms_on_an_initial_sync_only_when_asked() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _join = world.join(&room, &bob).await;
    let _message = world.message(&room, &alice, "hello").await;
    let kick = member_event(&world, &room, &alice, "leave").await;

    let plain = ok_sync(&world.state, &world.bob, None, "").await;
    assert_eq!(plain["rooms"]["leave"], json!({}), "not asked for");
    assert_eq!(plain["rooms"]["join"], json!({}), "not joined any more");

    let filter = filter_query(&json!({"room": {"include_leave": true}}));
    let body = ok_sync(&world.state, &world.bob, None, &filter).await;
    let timeline = left_timeline_ids(&body, &room);
    assert_eq!(
        timeline.last(),
        Some(&kick),
        "the timeline ends at the kick"
    );
    assert!(
        left(&body, &room)["timeline"]["events"]
            .as_array()
            .is_some_and(|events| events.len() > 1),
        "history Bob could see comes with it"
    );
    assert_eq!(body["rooms"]["join"], json!({}), "only in leave");
}

#[tokio::test]
async fn a_forgotten_room_is_listed_by_incremental_syncs_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _join = world.join(&room, &bob).await;
    let first = ok_sync(&world.state, &world.bob, None, "").await;
    let leave = member_event(&world, &room, &bob, "leave").await;
    let forgot = forget_room(db.pool(), &room.id, &bob)
        .await
        .expect("forgets");
    assert!(forgot, "the left room was forgotten");

    let filter = filter_query(&json!({"room": {"include_leave": true}}));
    let since = next_batch(&first);
    let incremental = ok_sync(&world.state, &world.bob, Some(&since), &filter).await;
    assert_eq!(
        left_timeline_ids(&incremental, &room),
        vec![leave],
        "the leave since the token"
    );
    let initial = ok_sync(&world.state, &world.bob, None, &filter).await;
    assert_eq!(initial["rooms"]["leave"], json!({}), "initial");
}

/// The server of the remote room and inviter in the remote tests.
pub(super) const REMOTE: &str = "other.test";

/// Stores `event_id` as an outlier member event of Bob in the remote room, and makes it his membership.
pub(super) async fn store_remote_member(
    pool: &PgPool,
    world: &World,
    event_id: &str,
    membership: &str,
) {
    let room_id = format!("!remote:{REMOTE}");
    let bob = world.bob.mxid.clone();
    let sender = if membership == "invite" {
        format!("@carol:{REMOTE}")
    } else {
        bob.clone()
    };
    let body = json!({
        "type": "m.room.member",
        "room_id": room_id,
        "state_key": bob,
        "sender": sender,
        "origin_server_ts": 1_700_000_000_000_i64,
        "content": {"membership": membership},
    });
    let new = NewMatrixEvent {
        event_id,
        room_id: &room_id,
        kind: "m.room.member",
        state_key: Some(&bob),
        sender: &sender,
        origin_server_ts: 1_700_000_000_000,
        depth: 1,
        topological_ordering: 1,
        json: &body,
        outlier: true,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut conn = pool.acquire().await.expect("a connection");
    let _stored = matrix_event::insert(&mut conn, &new)
        .await
        .expect("the event inserts")
        .expect("the event is new");
    let slot = StateChange {
        kind: "m.room.member",
        state_key: &bob,
        event_id: Some(event_id),
    };
    apply_current_state_delta(&mut conn, &room_id, &[slot])
        .await
        .expect("the membership applies");
}

/// The room of the remote tests, as a [`Room`] with no setup events.
pub(super) fn remote_room() -> Room {
    Room {
        id: format!("!remote:{REMOTE}"),
        setup: Vec::new(),
    }
}

#[tokio::test]
async fn a_remote_invite_carries_the_stored_invite_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = remote_room();
    store_remote_member(db.pool(), &world, "$remote_invite", "invite").await;
    let stored = RemoteInvite {
        room_id: room.id.clone(),
        user_id: world.bob.mxid.clone(),
        sender: format!("@carol:{REMOTE}"),
        event_id: "$remote_invite".to_owned(),
        invite_room_state: json!([{
            "type": "m.room.name",
            "state_key": "",
            "sender": format!("@carol:{REMOTE}"),
            "content": {"name": "Remote"},
        }]),
    };
    matrix_invite_room_state::upsert(db.pool(), &stored)
        .await
        .expect("the invite stores");

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    let events = &invited(&body, &room)["invite_state"]["events"];
    assert_eq!(
        kinds(events),
        ["m.room.name", "m.room.member"],
        "the stored state, then the invite event"
    );
    assert_eq!(events[0]["content"]["name"], json!("Remote"));
    assert_eq!(events[1]["state_key"], json!(world.bob.mxid));
    assert_eq!(events[1]["sender"], json!(format!("@carol:{REMOTE}")));
}

#[tokio::test]
async fn a_remote_invite_without_stored_state_is_just_the_invite_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = remote_room();
    store_remote_member(db.pool(), &world, "$remote_invite", "invite").await;

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    assert_eq!(
        kinds(&invited(&body, &room)["invite_state"]["events"]),
        ["m.room.member"],
        "only the invite event"
    );
}

#[tokio::test]
async fn a_rejected_remote_invite_appears_in_leave() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = remote_room();
    store_remote_member(db.pool(), &world, "$remote_invite", "invite").await;
    let first = ok_sync(&world.state, &world.bob, None, "").await;
    assert_ne!(invited(&first, &room), &Value::Null, "invited first");

    store_remote_member(db.pool(), &world, "$remote_leave", "leave").await;
    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&first)), "").await;

    assert_eq!(body["rooms"]["invite"], json!({}), "the invite is gone");
    assert_eq!(
        left_timeline_ids(&body, &room),
        vec!["$remote_leave".to_owned()],
        "the leave event alone"
    );
    assert_eq!(
        left(&body, &room)["timeline"]["limited"],
        json!(false),
        "nothing older here"
    );
}
