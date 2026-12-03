//! Tests of lazy loading of members and of the room `summary` in a sync answer.

use serde_json::{Value, json};

use super::support::{
    Room, Slot, World, filter_query, joined, next_batch, ok_sync, other_device, sorted, state_ids,
    world,
};

/// The query of a lazy-loading filter with a one-event timeline.
fn lazy_filter(extra: &Value) -> String {
    let mut state = json!({"lazy_load_members": true});
    if let (Some(state), Some(extra)) = (state.as_object_mut(), extra.as_object()) {
        state.extend(extra.clone());
    }
    filter_query(&json!({"room": {"state": state, "timeline": {"limit": 1}}}))
}

/// The user ID of the test user `name`.
fn user(world: &World, name: &str) -> String {
    format!("@sync_{name}:{}", world.state.config.matrix.server_name)
}

/// The `m.room.member` state keys of the state of `room` in the answer, sorted.
fn member_keys(body: &Value, room: &Room) -> Vec<String> {
    let events = joined(body, room)["state"]["events"]
        .as_array()
        .expect("state events");
    let mut keys: Vec<String> = events
        .iter()
        .filter(|event| event["type"] == "m.room.member")
        .map(|event| event["state_key"].as_str().expect("a state key").to_owned())
        .collect();
    keys.sort();
    keys
}

/// The `summary` of `room` in the answer.
fn summary<'a>(body: &'a Value, room: &Room) -> &'a Value {
    &joined(body, room)["summary"]
}

/// Has Alice name `room`, so it has no heroes; returns the name event's ID.
async fn named(world: &World, room: &Room) -> String {
    world
        .send(
            room,
            &world.alice.mxid,
            Slot::state("m.room.name", ""),
            &json!({"name": "The Room"}),
        )
        .await
}

#[tokio::test]
async fn a_large_room_returns_only_the_senders_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let bob_join = world.join(&room, &bob).await;
    for index in 0..12 {
        let _join = world
            .join(&room, &user(&world, &format!("extra{index}")))
            .await;
    }
    let name = named(&world, &room).await;
    let _message = world.message(&room, &bob, "hi").await;

    let body = ok_sync(&world.state, &world.alice, None, &lazy_filter(&json!({}))).await;

    let mut expected = room.setup.clone();
    expected.extend([bob_join, name]);
    assert_eq!(
        state_ids(&body, &room),
        sorted(expected),
        "the setup, Alice's own member and the sender's, not the twelve others"
    );
}

#[tokio::test]
async fn the_users_own_member_is_always_in_an_initial_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &bob).await;
    let _message = world.message(&room, &bob, "hi").await;

    let body = ok_sync(&world.state, &world.alice, None, &lazy_filter(&json!({}))).await;

    assert_eq!(
        member_keys(&body, &room),
        sorted(vec![world.alice.mxid.clone(), bob]),
        "Alice sent nothing and still has her member event"
    );
}

#[tokio::test]
async fn a_member_the_device_has_is_not_sent_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &bob).await;
    let _first = world.message(&room, &bob, "one").await;
    let filter = lazy_filter(&json!({}));
    let initial = ok_sync(&world.state, &world.alice, None, &filter).await;
    assert!(
        member_keys(&initial, &room).contains(&bob),
        "Bob comes first"
    );
    let _second = world.message(&room, &bob, "two").await;

    let since = next_batch(&initial);
    let body = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;

    assert_eq!(
        joined(&body, &room)["timeline"]["events"][0]["sender"],
        json!(bob),
        "the timeline is Bob's message"
    );
    assert!(
        member_keys(&body, &room).is_empty(),
        "the device has Bob's member event already"
    );
}

#[tokio::test]
async fn include_redundant_members_sends_them_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &bob).await;
    let _first = world.message(&room, &bob, "one").await;
    let filter = lazy_filter(&json!({"include_redundant_members": true}));
    let initial = ok_sync(&world.state, &world.alice, None, &filter).await;
    let _second = world.message(&room, &bob, "two").await;

    let since = next_batch(&initial);
    let body = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;

    assert_eq!(member_keys(&body, &room), vec![bob], "Bob is sent again");
}

#[tokio::test]
async fn another_device_has_its_own_record() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &bob).await;
    let _message = world.message(&room, &bob, "one").await;
    let filter = lazy_filter(&json!({}));
    let _first = ok_sync(&world.state, &world.alice, None, &filter).await;
    let tablet = other_device(db.pool(), &world.alice, "TABLET").await;

    let body = ok_sync(&world.state, &tablet, None, &filter).await;

    assert!(
        member_keys(&body, &room).contains(&bob),
        "the second device was sent nothing yet"
    );
}

#[tokio::test]
async fn a_changed_member_event_is_sent_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &bob).await;
    let _first = world.message(&room, &bob, "one").await;
    let filter = lazy_filter(&json!({}));
    let initial = ok_sync(&world.state, &world.alice, None, &filter).await;
    let renamed = world
        .send(
            &room,
            &bob,
            Slot::state("m.room.member", &bob),
            &json!({"membership": "join", "displayname": "Bobby"}),
        )
        .await;
    let _second = world.message(&room, &bob, "two").await;

    let since = next_batch(&initial);
    let body = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;

    assert_eq!(
        state_ids(&body, &room),
        vec![renamed],
        "the new member event is in the delta"
    );
}

#[tokio::test]
async fn a_senders_member_change_in_the_timeline_comes_with_the_old_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let bob_join = world.join(&room, &bob).await;
    let _first = world.message(&room, &bob, "one").await;
    let filter = lazy_filter(&json!({"include_redundant_members": true}));
    let initial = ok_sync(&world.state, &world.alice, None, &filter).await;
    let _renamed = world
        .send(
            &room,
            &bob,
            Slot::state("m.room.member", &bob),
            &json!({"membership": "join", "displayname": "Bobby"}),
        )
        .await;

    let since = next_batch(&initial);
    let body = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;

    assert_eq!(
        state_ids(&body, &room),
        vec![bob_join],
        "Bob as he was at the start of the timeline"
    );
}

#[tokio::test]
async fn a_full_sync_sends_the_members_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &bob).await;
    let _first = world.message(&room, &bob, "one").await;
    let filter = lazy_filter(&json!({}));
    let initial = ok_sync(&world.state, &world.alice, None, &filter).await;
    let _second = world.message(&room, &bob, "two").await;
    let since = next_batch(&initial);

    let full = ok_sync(
        &world.state,
        &world.alice,
        Some(&since),
        &format!("{filter}&full_state=true"),
    )
    .await;
    assert!(
        member_keys(&full, &room).contains(&bob),
        "full_state resets"
    );
    let _third = world.message(&room, &bob, "three").await;
    let since_full = next_batch(&full);
    let next = ok_sync(&world.state, &world.alice, Some(&since_full), &filter).await;
    assert!(
        member_keys(&next, &room).is_empty(),
        "and Bob is known again"
    );

    let again = ok_sync(&world.state, &world.alice, None, &filter).await;
    assert!(
        member_keys(&again, &room).contains(&bob),
        "an initial sync resets"
    );
}

#[tokio::test]
async fn the_summary_counts_joined_and_invited_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &world.bob.mxid).await;
    let _invite = world
        .send(
            &room,
            &alice,
            Slot::state("m.room.member", &user(&world, "carol")),
            &json!({"membership": "invite"}),
        )
        .await;
    let _message = world.message(&room, &alice, "hi").await;

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    let summary = summary(&body, &room);
    assert_eq!(summary["m.joined_member_count"], json!(2), "Alice and Bob");
    assert_eq!(summary["m.invited_member_count"], json!(1), "Carol");
}

#[tokio::test]
async fn heroes_are_the_other_members_oldest_first() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let carol = user(&world, "carol");
    let dave = user(&world, "dave");
    let _carol_join = world.join(&room, &carol).await;
    let _dave_invite = world
        .send(
            &room,
            &alice,
            Slot::state("m.room.member", &dave),
            &json!({"membership": "invite"}),
        )
        .await;
    let _bob_join = world.join(&room, &world.bob.mxid).await;

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    assert_eq!(
        summary(&body, &room)["m.heroes"],
        json!([carol, dave, world.bob.mxid]),
        "not Alice, in the order of their memberships"
    );
}

#[tokio::test]
async fn at_most_five_heroes_are_named() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = world.room().await;
    for index in 0..7 {
        let _join = world
            .join(&room, &user(&world, &format!("hero{index}")))
            .await;
    }

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    let heroes = summary(&body, &room)["m.heroes"]
        .as_array()
        .expect("heroes");
    assert_eq!(heroes.len(), 5, "five of seven");
    assert_eq!(
        heroes.first(),
        Some(&json!(user(&world, "hero0"))),
        "the oldest first"
    );
}

#[tokio::test]
async fn a_named_room_has_no_heroes() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &world.bob.mxid).await;
    let _name = world
        .send(
            &room,
            &alice,
            Slot::state("m.room.name", ""),
            &json!({"name": "The Room"}),
        )
        .await;

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    let summary = summary(&body, &room);
    assert_eq!(summary["m.joined_member_count"], json!(2), "counts stay");
    assert!(summary.get("m.heroes").is_none(), "heroes are left out");
}

#[tokio::test]
async fn the_summary_comes_back_only_when_it_changed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _first = world.message(&room, &alice, "one").await;
    let initial = ok_sync(&world.state, &world.alice, None, "").await;
    assert_eq!(
        summary(&initial, &room)["m.joined_member_count"],
        json!(1),
        "an initial sync has it"
    );
    let _second = world.message(&room, &alice, "two").await;
    let since = next_batch(&initial);
    let quiet = ok_sync(&world.state, &world.alice, Some(&since), "").await;
    assert!(
        summary(&quiet, &room).is_null(),
        "a message changes no count"
    );

    let _join = world.join(&room, &world.bob.mxid).await;
    let since_quiet = next_batch(&quiet);
    let body = ok_sync(&world.state, &world.alice, Some(&since_quiet), "").await;

    assert_eq!(
        summary(&body, &room)["m.joined_member_count"],
        json!(2),
        "a join changes it"
    );
}

#[tokio::test]
async fn an_unnamed_rooms_heroes_have_their_members_in_the_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let bob_join = world.join(&room, &world.bob.mxid).await;
    let _carol_join = world.join(&room, &user(&world, "carol")).await;
    let _message = world.message(&room, &alice, "hi").await;

    let body = ok_sync(&world.state, &world.alice, None, &lazy_filter(&json!({}))).await;

    assert_eq!(
        summary(&body, &room)["m.heroes"],
        json!([world.bob.mxid, user(&world, "carol")]),
        "the heroes are Bob and Carol"
    );
    assert_eq!(
        member_keys(&body, &room),
        sorted(vec![alice, world.bob.mxid.clone(), user(&world, "carol")]),
        "Alice's own member and the heroes', though none of them sent the timeline"
    );
    assert!(
        state_ids(&body, &room).contains(&bob_join),
        "the hero's current member event"
    );
}

#[tokio::test]
async fn a_named_rooms_state_has_no_hero_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &world.bob.mxid).await;
    let _name = named(&world, &room).await;
    let _message = world.message(&room, &alice, "hi").await;

    let body = ok_sync(&world.state, &world.alice, None, &lazy_filter(&json!({}))).await;

    assert_eq!(
        member_keys(&body, &room),
        vec![alice],
        "no heroes without a summary naming them"
    );
}

#[tokio::test]
async fn a_hero_the_device_has_is_not_sent_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &world.bob.mxid).await;
    let _first = world.message(&room, &alice, "one").await;
    let filter = lazy_filter(&json!({}));
    let initial = ok_sync(&world.state, &world.alice, None, &filter).await;
    assert!(
        member_keys(&initial, &room).contains(&world.bob.mxid),
        "Bob is sent at first"
    );
    let carol_join = world.join(&room, &user(&world, "carol")).await;
    let _second = world.message(&room, &alice, "two").await;

    let since = next_batch(&initial);
    let body = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;

    assert_eq!(
        summary(&body, &room)["m.heroes"],
        json!([world.bob.mxid, user(&world, "carol")]),
        "the summary changed with Carol's join"
    );
    assert_eq!(
        state_ids(&body, &room),
        vec![carol_join],
        "the new hero only, not Bob again"
    );
    let _third = world.message(&room, &alice, "three").await;
    let again = ok_sync(
        &world.state,
        &world.alice,
        Some(&next_batch(&body)),
        &filter,
    )
    .await;
    assert!(
        member_keys(&again, &room).is_empty(),
        "a sync without a summary sends no hero"
    );
}

#[tokio::test]
async fn include_redundant_members_sends_the_heroes_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _bob_join = world.join(&room, &world.bob.mxid).await;
    let _first = world.message(&room, &alice, "one").await;
    let filter = lazy_filter(&json!({"include_redundant_members": true}));
    let initial = ok_sync(&world.state, &world.alice, None, &filter).await;
    let _carol_join = world.join(&room, &user(&world, "carol")).await;
    let _second = world.message(&room, &alice, "two").await;

    let since = next_batch(&initial);
    let body = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;

    assert_eq!(
        member_keys(&body, &room),
        sorted(vec![alice, world.bob.mxid.clone(), user(&world, "carol")]),
        "Alice as the sender and both heroes, Bob again"
    );
}
