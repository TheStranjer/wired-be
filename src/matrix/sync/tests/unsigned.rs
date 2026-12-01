//! Tests of `unsigned.prev_content`, `replaces_state` and `membership` in `/sync`.

use serde_json::{Value, json};

use super::support::{Slot, joined, ok_sync, world};

/// The event `event_id` of the timeline list `events`.
fn find<'a>(events: &'a Value, event_id: &str) -> &'a Value {
    events
        .as_array()
        .expect("a list of events")
        .iter()
        .find(|event| event["event_id"] == event_id)
        .expect("the event is in the timeline")
}

#[tokio::test]
async fn a_changed_state_event_carries_the_replaced_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let first = world.topic(&room, "one").await;
    let second = world.topic(&room, "two").await;

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    let events = &joined(&body, &room)["timeline"]["events"];
    let original = &find(events, &first)["unsigned"];
    assert!(
        original.get("prev_content").is_none(),
        "the first topic replaced nothing"
    );
    assert!(
        original.get("replaces_state").is_none(),
        "the first topic replaced nothing"
    );
    let changed = &find(events, &second)["unsigned"];
    assert_eq!(changed["prev_content"], json!({"topic": "one"}), "content");
    assert_eq!(changed["prev_sender"], alice, "the replaced event's sender");
    assert_eq!(changed["replaces_state"], first, "the replaced event's id");
}

#[tokio::test]
async fn a_renamed_member_is_told_from_a_join() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let rename = world
        .send(
            &room,
            &alice,
            Slot::state("m.room.member", &alice),
            &json!({"membership": "join", "displayname": "Alicia"}),
        )
        .await;

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    let events = &joined(&body, &room)["timeline"]["events"];
    let shown = &find(events, &rename)["unsigned"];
    assert_eq!(
        shown["prev_content"],
        json!({"membership": "join"}),
        "the previous member event was a join"
    );
    assert_eq!(
        shown["replaces_state"],
        room.setup.get(1).expect("Alice's join").as_str(),
        "it replaced Alice's join"
    );
    assert_eq!(shown["membership"], "join", "Alice is joined at her rename");
}

#[tokio::test]
async fn membership_is_leave_until_the_user_joins() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let before = world.message(&room, &alice, "prejoin").await;
    let join = world.join(&room, &bob).await;
    let after = world.message(&room, &alice, "postjoin").await;

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    let events = &joined(&body, &room)["timeline"]["events"];
    assert_eq!(
        find(events, &before)["unsigned"]["membership"],
        "leave",
        "before Bob's join"
    );
    assert_eq!(
        find(events, &join)["unsigned"]["membership"],
        "join",
        "at Bob's join, from the state after it"
    );
    assert_eq!(
        find(events, &after)["unsigned"]["membership"],
        "join",
        "after Bob's join"
    );
}
