//! Tests of asking other servers for the rooms of a space tree, against mock servers.

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};

use super::{candidates, clean, fetch_remote_hierarchy};
use crate::{
    matrix::federation::hierarchy::{
        TTL_MS,
        mock::{Mock, federating_state, start},
    },
    rate_limit::ManualClock,
    state::AppState,
    test_db::TestDb,
    test_support::app_state,
};

/// The room every test asks for.
const ROOM: &str = "!space:remote.test";
/// A child of [`ROOM`].
const CHILD: &str = "!child:remote.test";

/// The `m.space.child` event that links to `room_id`, stripped, with a timestamp.
fn child_event(room_id: &str) -> Value {
    json!({
        "type": "m.space.child",
        "state_key": room_id,
        "content": {"via": ["remote.test"]},
        "sender": "@a:remote.test",
        "origin_server_ts": 10,
    })
}

/// The summary of `room_id` a server gives, linking to `children`.
fn summary(room_id: &str, children: &[&str]) -> Value {
    json!({
        "room_id": room_id,
        "name": "A space",
        "topic": "Rooms",
        "num_joined_members": 3,
        "join_rule": "public",
        "world_readable": false,
        "guest_can_join": false,
        "room_type": "m.space",
        "children_state": children.iter().map(|id| child_event(id)).collect::<Vec<_>>(),
    })
}

/// The database slot, a state federating over plain HTTP, and the clock that ages its cache.
struct World {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The state.
    state: AppState,
    /// The clock the federation client reads.
    clock: Arc<ManualClock>,
}

/// A fresh world.
async fn world() -> World {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let clock = Arc::new(ManualClock::new());
    let state = federating_state(db.pool(), Arc::clone(&clock));
    World {
        _db: db,
        state,
        clock,
    }
}

/// The servers `mock` is the only one of.
fn via(mock: &Mock) -> Vec<String> {
    vec![mock.destination.clone()]
}

#[tokio::test]
async fn a_server_that_has_the_room_gives_its_summary() {
    let world = world().await;
    let mock = start().await;
    mock.answer(
        ROOM,
        200,
        json!({
            "room": summary(ROOM, &[CHILD]),
            "children": [],
            "inaccessible_children": [],
        }),
    );

    let room = fetch_remote_hierarchy(&world.state, ROOM, &via(&mock))
        .await
        .expect("the server gave the room");

    assert_eq!(room["room_id"], json!(ROOM), "the room");
    assert_eq!(room["name"], json!("A space"), "its name");
    assert_eq!(room["num_joined_members"], json!(3), "its size");
    assert_eq!(room["room_type"], json!("m.space"), "a space");
    assert_eq!(
        room["children_state"],
        json!([child_event(CHILD)]),
        "its links"
    );
    assert_eq!(mock.asked(), [ROOM], "one request");
}

#[tokio::test]
async fn an_answer_is_cached_for_five_minutes() {
    let world = world().await;
    let mock = start().await;
    mock.answer(
        ROOM,
        200,
        json!({"room": summary(ROOM, &[]), "children": [], "inaccessible_children": []}),
    );
    let servers = via(&mock);

    let first = fetch_remote_hierarchy(&world.state, ROOM, &servers).await;
    let second = fetch_remote_hierarchy(&world.state, ROOM, &servers).await;
    assert_eq!(first, second, "the same answer");
    assert_eq!(mock.asked().len(), 1, "the second is from the cache");

    world.clock.advance(Duration::from_millis(
        u64::try_from(TTL_MS).expect("a positive TTL") - 1,
    ));
    let _still_fresh = fetch_remote_hierarchy(&world.state, ROOM, &servers).await;
    assert_eq!(mock.asked().len(), 1, "fresh until the five minutes are up");

    world.clock.advance(Duration::from_millis(1));
    let _stale = fetch_remote_hierarchy(&world.state, ROOM, &servers).await;
    assert_eq!(mock.asked().len(), 2, "asked again once stale");
}

#[tokio::test]
async fn a_refused_room_is_asked_for_again() {
    let world = world().await;
    let mock = start().await;
    let servers = via(&mock);

    let refused = fetch_remote_hierarchy(&world.state, ROOM, &servers).await;
    mock.answer(
        ROOM,
        200,
        json!({"room": summary(ROOM, &[]), "children": [], "inaccessible_children": []}),
    );
    let allowed = fetch_remote_hierarchy(&world.state, ROOM, &servers).await;

    assert_eq!(refused, None, "the mock has no such room yet");
    assert!(allowed.is_some(), "a refusal is not cached");
    assert_eq!(mock.asked().len(), 2, "asked both times");
}

#[tokio::test]
async fn a_failure_to_get_an_answer_is_cached() {
    let world = world().await;
    let mock = start().await;
    mock.answer(
        ROOM,
        500,
        json!({"errcode": "M_UNKNOWN", "error": "broken"}),
    );
    let servers = via(&mock);

    let first = fetch_remote_hierarchy(&world.state, ROOM, &servers).await;
    let second = fetch_remote_hierarchy(&world.state, ROOM, &servers).await;

    assert_eq!(first, None, "the server failed");
    assert_eq!(second, None, "still none");
    assert_eq!(mock.asked().len(), 1, "the failure is cached");
}

#[tokio::test]
async fn the_next_server_is_asked_when_one_has_not_the_room() {
    let world = world().await;
    let empty = start().await;
    let full = start().await;
    full.answer(
        ROOM,
        200,
        json!({"room": summary(ROOM, &[]), "children": [], "inaccessible_children": []}),
    );

    let servers = vec![empty.destination.clone(), full.destination.clone()];
    let room = fetch_remote_hierarchy(&world.state, ROOM, &servers).await;

    assert!(room.is_some(), "the second server gave it");
    assert_eq!(empty.asked(), [ROOM], "the first was asked");
    assert_eq!(full.asked(), [ROOM], "then the second");
}

#[tokio::test]
async fn the_children_of_an_answer_are_kept_so_the_walk_needs_no_more_requests() {
    let world = world().await;
    let mock = start().await;
    let hidden = "!hidden:remote.test";
    let stranger = "!stranger:remote.test";
    let bare = "!bare:remote.test";
    let mut without_state = summary(bare, &[]);
    drop(
        without_state
            .as_object_mut()
            .expect("an object")
            .remove("children_state"),
    );
    mock.answer(
        ROOM,
        200,
        json!({
            "room": summary(ROOM, &[CHILD, hidden, bare]),
            "children": [summary(CHILD, &[]), summary(stranger, &[]), without_state],
            "inaccessible_children": [hidden, stranger],
        }),
    );
    let servers = via(&mock);
    let _root = fetch_remote_hierarchy(&world.state, ROOM, &servers).await;

    let child = fetch_remote_hierarchy(&world.state, CHILD, &servers).await;
    let unreachable = fetch_remote_hierarchy(&world.state, hidden, &servers).await;

    assert_eq!(
        child.expect("the child was kept")["room_id"],
        json!(CHILD),
        "the child's summary"
    );
    assert_eq!(
        unreachable, None,
        "an inaccessible child is not asked for again"
    );
    assert_eq!(mock.asked(), [ROOM], "one request for all of it");

    let _unlinked = fetch_remote_hierarchy(&world.state, stranger, &servers).await;
    let _childless = fetch_remote_hierarchy(&world.state, bare, &servers).await;
    assert_eq!(
        mock.asked(),
        [ROOM, stranger, bare],
        "a room the parent does not link to, and one with no children_state, are asked for"
    );
}

#[tokio::test]
async fn an_answer_for_another_room_is_refused() {
    let world = world().await;
    let mock = start().await;
    mock.answer(
        ROOM,
        200,
        json!({"room": summary(CHILD, &[]), "children": [], "inaccessible_children": []}),
    );

    let room = fetch_remote_hierarchy(&world.state, ROOM, &via(&mock)).await;

    assert_eq!(room, None, "the room ID is not the one asked for");
}

#[tokio::test]
async fn nothing_is_asked_while_federation_is_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let room = fetch_remote_hierarchy(&state, ROOM, &["127.0.0.1:1".to_owned()]).await;

    assert_eq!(room, None, "no Matrix state, no request");
}

#[test]
fn the_servers_are_the_via_then_the_one_in_the_room_id() {
    let servers = candidates(
        "!room:remote.test",
        &[
            "a.test".to_owned(),
            "own.test".to_owned(),
            "a.test".to_owned(),
            String::new(),
        ],
        "own.test",
    );
    assert_eq!(
        servers,
        ["a.test", "remote.test"],
        "no repeats, not ourselves"
    );
    assert!(
        candidates("!hashonly", &[], "own.test").is_empty(),
        "a room ID with no server part names none"
    );
}

#[test]
fn a_summary_keeps_only_the_fields_of_the_spec() {
    let cleaned = clean(
        &json!({
            "room_id": ROOM,
            "name": "Name",
            "topic": 5,
            "world_readable": "yes",
            "num_joined_members": -1,
            "allowed_room_ids": ["!a:x.test", 1],
            "evil": "<script>",
            "children_state": [
                child_event(CHILD),
                {"type": "m.room.name", "state_key": "", "content": {}, "sender": "@a:x", "origin_server_ts": 1},
                {"type": "m.space.child", "state_key": "!x:y"},
            ],
        }),
        ROOM,
    )
    .expect("the room ID matches");

    assert_eq!(
        cleaned,
        json!({
            "room_id": ROOM,
            "name": "Name",
            "children_state": [child_event(CHILD)],
        }),
        "wrongly typed fields, unknown fields and other events are dropped"
    );
    assert_eq!(clean(&cleaned, "!other:x.test"), None, "another room");
    assert_eq!(clean(&json!("room"), ROOM), None, "not an object");
}
