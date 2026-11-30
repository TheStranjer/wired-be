//! Tests of who may read and write room state, and of the member event rule.

use axum::http::StatusCode;
use serde_json::json;

use super::{
    Signed, bring_in, count_of, enc, get, make_room, put, quiet_state, send_as, signed, slot_path,
};
use crate::{models::matrix_room_state, state::AppState};

/// A room `bob` joined and left before `alice` changed the topic and named it.
///
/// The topic was `Before` when bob left. Returns the room and bob's leave event.
async fn room_bob_left(state: &AppState, alice: &Signed, bob: &Signed) -> (String, String) {
    let room = make_room(state, alice, &json!({"topic": "Before"})).await;
    bring_in(state, &room, alice, bob).await;
    let leave = send_as(
        state,
        &room,
        &bob.user_id,
        ("m.room.member", bob.user_id.as_str()),
        &json!({"membership": "leave"}),
    )
    .await;
    let topic = send_as(
        state,
        &room,
        &alice.user_id,
        ("m.room.topic", ""),
        &json!({"topic": "After"}),
    )
    .await;
    let name = send_as(
        state,
        &room,
        &alice.user_id,
        ("m.room.name", ""),
        &json!({"name": "Late"}),
    )
    .await;
    assert_ne!(topic, name, "two later events");
    (room, leave)
}

#[tokio::test]
async fn a_former_member_reads_slots_as_they_were_when_they_left() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_alice").await;
    let bob = signed(db.pool(), &state, "st_bob").await;
    let (room, _) = room_bob_left(&state, &alice, &bob).await;
    let topic = slot_path(&room, "m.room.topic", "");

    let seen = get(&state, &topic, &bob, StatusCode::OK).await;
    assert_eq!(seen["topic"], "Before", "the topic as of the leave");
    let name = slot_path(&room, "m.room.name", "");
    let missing = get(&state, &name, &bob, StatusCode::NOT_FOUND).await;
    assert_eq!(missing["errcode"], "M_NOT_FOUND", "a later event is unseen");
    let current = get(&state, &topic, &alice, StatusCode::OK).await;
    assert_eq!(current["topic"], "After", "alice sees the present");
}

#[tokio::test]
async fn a_former_member_lists_the_state_as_it_was_when_they_left() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_lister").await;
    let bob = signed(db.pool(), &state, "st_leaver").await;
    let (room, leave) = room_bob_left(&state, &alice, &bob).await;
    let list_uri = format!("/v3/rooms/{}/state", enc(&room));

    let list = get(&state, &list_uri, &bob, StatusCode::OK).await;

    let events = list.as_array().expect("an array");
    let own = events
        .iter()
        .find(|event| event["state_key"] == bob.user_id.as_str())
        .expect("bob's own member event is listed");
    assert_eq!(
        own["event_id"],
        leave.as_str(),
        "the leave is the last word"
    );
    assert_eq!(own["content"]["membership"], "leave");
    assert!(
        events.iter().all(|event| event["type"] != "m.room.name"),
        "the later name is unlisted: {list}"
    );
    let topic = events
        .iter()
        .find(|event| event["type"] == "m.room.topic")
        .expect("the topic is listed");
    assert_eq!(topic["content"]["topic"], "Before");
}

#[tokio::test]
async fn a_former_member_cannot_write() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_owner").await;
    let bob = signed(db.pool(), &state, "st_gone").await;
    let (room, _) = room_bob_left(&state, &alice, &bob).await;
    let topic = slot_path(&room, "m.room.topic", "");

    let refused = put(
        &state,
        &topic,
        &bob,
        &json!({"topic": "Mine"}),
        StatusCode::FORBIDDEN,
    )
    .await;

    assert_eq!(refused["errcode"], "M_FORBIDDEN");
}

#[tokio::test]
async fn a_non_member_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_host").await;
    let carol = signed(db.pool(), &state, "st_carol").await;
    let room = make_room(&state, &alice, &json!({"topic": "Private"})).await;
    let topic = slot_path(&room, "m.room.topic", "");

    let read = get(&state, &topic, &carol, StatusCode::FORBIDDEN).await;
    assert_eq!(read["errcode"], "M_FORBIDDEN");
    let list = format!("/v3/rooms/{}/state", enc(&room));
    let _listed = get(&state, &list, &carol, StatusCode::FORBIDDEN).await;
    let hello = json!({"topic": "Hi"});
    let written = put(&state, &topic, &carol, &hello, StatusCode::FORBIDDEN).await;
    assert_eq!(written["errcode"], "M_FORBIDDEN");
    assert_eq!(
        count_of(&state, &room, "m.room.topic").await,
        1,
        "nothing sent"
    );
    let unknown = slot_path("!nope:home.test", "m.room.topic", "");
    let _refused = get(&state, &unknown, &carol, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn world_readable_rooms_open_their_state_to_everyone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_open").await;
    let dave = signed(db.pool(), &state, "st_dave").await;
    let body = json!({
        "preset": "public_chat",
        "topic": "Open",
        "initial_state": [{
            "type": "m.room.history_visibility",
            "state_key": "",
            "content": {"history_visibility": "world_readable"},
        }],
    });
    let room = make_room(&state, &alice, &body).await;
    let topic = slot_path(&room, "m.room.topic", "");

    let read = get(&state, &topic, &dave, StatusCode::OK).await;
    assert_eq!(read["topic"], "Open", "a stranger reads");
    let list = format!("/v3/rooms/{}/state", enc(&room));
    let _listed = get(&state, &list, &dave, StatusCode::OK).await;
    let hello = json!({"topic": "Hi"});
    let _written = put(&state, &topic, &dave, &hello, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn member_events_are_refused_unless_they_are_a_profile_change() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_prof").await;
    let bob = signed(db.pool(), &state, "st_other").await;
    let room = make_room(&state, &alice, &json!({})).await;
    bring_in(&state, &room, &alice, &bob).await;
    let own = slot_path(&room, "m.room.member", &alice.user_id);

    for (uri, content, why) in [
        (
            slot_path(&room, "m.room.member", &bob.user_id),
            json!({"membership": "leave"}),
            "kicking someone",
        ),
        (
            slot_path(&room, "m.room.member", "@new:home.test"),
            json!({"membership": "invite"}),
            "inviting someone",
        ),
        (own.clone(), json!({"membership": "leave"}), "leaving"),
        (own.clone(), json!({"membership": "ban"}), "banning oneself"),
        (
            own.clone(),
            json!({"membership": "join", "reason": "x"}),
            "adding a non-profile field",
        ),
    ] {
        let refused = put(&state, &uri, &alice, &content, StatusCode::FORBIDDEN).await;
        assert_eq!(refused["errcode"], "M_FORBIDDEN", "{why}");
    }
    let current = matrix_room_state::membership_of(&state.db, &room, &bob.user_id)
        .await
        .expect("the membership reads")
        .expect("bob has a row");
    assert_eq!(current.membership, "join", "nothing changed for bob");

    let profile = json!({"membership": "join", "displayname": "Alice"});
    let _done = put(&state, &own, &alice, &profile, StatusCode::OK).await;
    let read = get(&state, &own, &alice, StatusCode::OK).await;
    assert_eq!(read, profile, "the display name is set");
}

#[tokio::test]
async fn a_rejected_event_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_power").await;
    let bob = signed(db.pool(), &state, "st_weak").await;
    let room = make_room(&state, &alice, &json!({})).await;
    bring_in(&state, &room, &alice, &bob).await;
    let uri = slot_path(&room, "m.room.name", "");

    let refused = put(
        &state,
        &uri,
        &bob,
        &json!({"name": "Coup"}),
        StatusCode::FORBIDDEN,
    )
    .await;

    assert_eq!(refused["errcode"], "M_FORBIDDEN");
    let name = matrix_room_state::current_state_event(&state.db, &room, "m.room.name", "")
        .await
        .expect("the slot reads");
    assert!(name.is_none(), "the name was not set");
}

#[tokio::test]
async fn the_empty_state_key_has_three_spellings() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_empty").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let bare = format!("/v3/rooms/{}/state/m.room.topic", enc(&room));
    let slash = format!("{bare}/");
    let one = json!({"topic": "One"});
    let two = json!({"topic": "Two"});

    let _first = put(&state, &slash, &alice, &one, StatusCode::OK).await;
    let seen = get(&state, &bare, &alice, StatusCode::OK).await;
    assert_eq!(seen, one, "GET without a slash reads what PUT with one set");
    let second = put(&state, &bare, &alice, &two, StatusCode::OK).await;
    let seen_again = get(&state, &slash, &alice, StatusCode::OK).await;
    assert_eq!(seen_again, two, "GET with a slash reads the bare PUT");
    let repeat = put(&state, &slash, &alice, &two, StatusCode::OK).await;
    assert_eq!(
        repeat["event_id"], second["event_id"],
        "the same slot as the bare path"
    );
}

#[tokio::test]
async fn a_body_that_is_not_an_object_is_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_bad").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let uri = slot_path(&room, "m.room.topic", "");

    let body = put(
        &state,
        &uri,
        &alice,
        &json!(["not", "an", "object"]),
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(body["errcode"], "M_BAD_JSON");
}
