//! Tests of the walk through spaces whose rooms are on other servers, against a mock server.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{Signed, ids, link, public_space, signed, walk};
use crate::{
    matrix::federation::hierarchy::mock::{Mock, federating_state, start},
    rate_limit::ManualClock,
    state::AppState,
};

/// The `m.space.child` event, stripped, that links to `room_id`.
fn child_event(room_id: &str) -> Value {
    json!({
        "type": "m.space.child",
        "state_key": room_id,
        "content": {"via": ["remote.test"]},
        "sender": "@a:remote.test",
        "origin_server_ts": 10,
    })
}

/// The summary a remote server gives of `room_id`, joinable by `join_rule`, linking to `children`.
fn remote_room(room_id: &str, join_rule: &str, allowed: &[&str], children: &[&str]) -> Value {
    json!({
        "room_id": room_id,
        "name": format!("Remote {room_id}"),
        "num_joined_members": 7,
        "join_rule": join_rule,
        "world_readable": false,
        "guest_can_join": false,
        "room_type": "m.space",
        "allowed_room_ids": allowed,
        "children_state": children.iter().map(|id| child_event(id)).collect::<Vec<_>>(),
    })
}

/// What the mock gives for `room`: the room, and the summaries of its `children`.
fn answer_for(room: &Value, children: &[Value]) -> Value {
    json!({"room": room, "children": children, "inaccessible_children": []})
}

/// Links `child` under `space` as a room `mock` has.
async fn link_remote(state: &AppState, who: &Signed, space: &str, child: (&str, &Mock)) {
    let via = json!({"via": [child.1.destination]});
    link(state, who, space, child.0, &via).await;
}

#[tokio::test]
async fn a_remote_room_and_its_children_are_merged_into_the_walk() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool(), Arc::new(ManualClock::new()));
    let alice = signed(db.pool(), &state, "hr_merge").await;
    let mock = start().await;
    let (far, deep) = ("!far:remote.test", "!deep:remote.test");
    mock.answer(
        far,
        200,
        answer_for(
            &remote_room(far, "public", &[], &[deep]),
            &[remote_room(deep, "public", &[], &[])],
        ),
    );
    let space = public_space(&state, &alice, "Top").await;
    link_remote(&state, &alice, &space, (far, &mock)).await;

    let answer = walk(&state, &alice, &space).await;

    assert_eq!(
        ids(&answer),
        [space, far.to_owned(), deep.to_owned()],
        "the local space, the remote room below it, and its child"
    );
    let remote = &answer["rooms"][1];
    assert_eq!(
        remote["name"],
        json!(format!("Remote {far}")),
        "its summary"
    );
    assert_eq!(remote["num_joined_members"], json!(7), "its size");
    assert_eq!(
        remote["children_state"],
        json!([child_event(deep)]),
        "its links, for the client"
    );
    assert_eq!(
        mock.asked(),
        [far],
        "the child came with its parent's answer"
    );
}

#[tokio::test]
async fn a_second_walk_is_served_from_the_cache() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool(), Arc::new(ManualClock::new()));
    let alice = signed(db.pool(), &state, "hr_cache").await;
    let mock = start().await;
    let far = "!far:remote.test";
    mock.answer(
        far,
        200,
        answer_for(&remote_room(far, "public", &[], &[]), &[]),
    );
    let space = public_space(&state, &alice, "Top").await;
    link_remote(&state, &alice, &space, (far, &mock)).await;

    let first = walk(&state, &alice, &space).await;
    let second = walk(&state, &alice, &space).await;

    assert_eq!(ids(&first), ids(&second), "the same rooms");
    assert_eq!(ids(&second).len(), 2, "with the remote one");
    assert_eq!(mock.asked().len(), 1, "one request for two walks");
}

#[tokio::test]
async fn a_remote_room_a_server_cannot_give_is_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool(), Arc::new(ManualClock::new()));
    let alice = signed(db.pool(), &state, "hr_gone").await;
    let mock = start().await;
    let space = public_space(&state, &alice, "Top").await;
    link_remote(&state, &alice, &space, ("!gone:remote.test", &mock)).await;

    let answer = walk(&state, &alice, &space).await;

    assert_eq!(ids(&answer), [space], "only the local room");
    assert_eq!(mock.asked(), ["!gone:remote.test"], "it was asked for");
}

#[tokio::test]
async fn a_restricted_remote_room_is_shown_to_members_of_an_allowed_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool(), Arc::new(ManualClock::new()));
    let alice = signed(db.pool(), &state, "hr_in").await;
    let bob = signed(db.pool(), &state, "hr_out").await;
    let space = public_space(&state, &alice, "Top").await;
    let mock = start().await;
    let (restricted, private) = ("!restricted:remote.test", "!private:remote.test");
    mock.answer(
        restricted,
        200,
        answer_for(
            &remote_room(restricted, "restricted", &[space.as_str()], &[]),
            &[],
        ),
    );
    mock.answer(
        private,
        200,
        answer_for(&remote_room(private, "invite", &[], &[]), &[]),
    );
    link_remote(&state, &alice, &space, (restricted, &mock)).await;
    link_remote(&state, &alice, &space, (private, &mock)).await;

    let member = walk(&state, &alice, &space).await;
    let outsider = walk(&state, &bob, &space).await;

    assert_eq!(
        ids(&member),
        [space.clone(), restricted.to_owned()],
        "alice is in the allowed room, so the restricted room is shown, not the private one"
    );
    assert_eq!(
        ids(&outsider),
        [space],
        "bob is in none of the allowed rooms"
    );
}

#[tokio::test]
async fn a_remote_room_that_is_not_a_space_is_not_followed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool(), Arc::new(ManualClock::new()));
    let alice = signed(db.pool(), &state, "hr_plain").await;
    let mock = start().await;
    let (far, deep) = ("!far:remote.test", "!deep:remote.test");
    let mut plain = remote_room(far, "public", &[], &[deep]);
    if let Some(fields) = plain.as_object_mut() {
        drop(fields.remove("room_type"));
    }
    mock.answer(far, 200, answer_for(&plain, &[]));
    let space = public_space(&state, &alice, "Top").await;
    link_remote(&state, &alice, &space, (far, &mock)).await;

    let answer = walk(&state, &alice, &space).await;

    assert_eq!(ids(&answer), [space, far.to_owned()], "{answer}");
    assert_eq!(answer["rooms"][1]["children_state"], json!([]), "no links");
    assert_eq!(mock.asked(), [far], "the child was never asked for");
}
