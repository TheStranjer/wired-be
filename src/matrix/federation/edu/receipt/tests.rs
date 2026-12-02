//! Tests of the `m.receipt` EDU, sent and received.

use serde_json::{Value, json};
use tokio::join;

use super::*;
use crate::{
    matrix::{
        ephemeral::{
            fixtures::{join as join_room, store_event},
            receipts::{receipts_since, set_receipt},
        },
        federation::edu::{
            EduHandlers,
            test_world::{
                BOB, CAROL, FAILSAFE, ROOM, SERVER_A, SERVER_B, federating_state, matrix_state,
                queued, set_acl, world,
            },
        },
        sync::notifier::WakeReason,
    },
    models::matrix_receipt::{FULLY_READ, READ_PRIVATE},
    test_db::test_db,
};

/// The time the receipts of the tests carry.
const TS: i64 = 1_700_000_000_123;

/// The room's world, plus the events `$e1`, `$e2` and `$e3`, oldest first; Alice's user ID.
async fn room_with_events(state: &AppState) -> String {
    let alice = world(state).await;
    for event_id in ["$e1", "$e2", "$e3"] {
        store_event(&state.db, ROOM, event_id).await;
    }
    alice
}

/// A request for `user_id` to mark `event_id` read as `receipt_type` in [`ROOM`].
const fn request<'a>(
    user_id: &'a str,
    receipt_type: &'a str,
    event_id: &'a str,
) -> ReceiptRequest<'a> {
    ReceiptRequest {
        room_id: ROOM,
        user_id,
        receipt_type,
        event_id,
        thread_id: None,
    }
}

/// The `content` of an EDU with `user_id`'s `receipt` in [`ROOM`] under `receipt_type`.
fn content(receipt_type: &str, user_id: &str, receipt: &Value) -> Value {
    json!({ ROOM: { receipt_type: { user_id: receipt } } })
}

/// A receipt of `event_ids` at [`TS`].
fn read(event_ids: &[&str]) -> Value {
    json!({ "event_ids": event_ids, "data": { "ts": TS } })
}

/// Hands `content` of `origin` to the handler, expecting no failure.
async fn receive_ok(state: &AppState, origin: &str, content: &Value) {
    ReceiptHandler
        .handle_edu(state, origin, content)
        .await
        .expect("the EDU is handled");
}

/// What a viewer reads of [`ROOM`]'s receipts: the `content` of its one `m.receipt` event.
///
/// `None` when the room has no receipt at all.
async fn stored(state: &AppState) -> Option<Value> {
    let rooms = vec![ROOM.to_owned()];
    let (events, _position) = receipts_since(&state.db, "@viewer:test.example", &rooms, 0)
        .await
        .expect("receipts are read");
    let event = events.get(ROOM)?.first()?;
    Some(event["content"].clone())
}

/// A public receipt is queued for each other server, in the spec's shape.
#[tokio::test]
async fn a_public_receipt_is_queued_to_the_other_servers() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = room_with_events(&state).await;

    send(&state, &request(&alice, READ, "$e2"), TS)
        .await
        .expect("sent");

    let expected = json!({
        "edu_type": "m.receipt",
        "content": {
            ROOM: { "m.read": { alice.as_str(): {
                "event_ids": ["$e2"],
                "data": { "ts": TS },
            } } },
        },
    });
    for server in [SERVER_A, SERVER_B] {
        assert_eq!(
            queued(db.pool(), server).await,
            std::slice::from_ref(&expected),
            "{server}"
        );
    }
    let own = state.config.matrix.server_name.clone();
    assert!(queued(db.pool(), &own).await.is_empty(), "not this server");
}

/// A threaded receipt carries its `thread_id`.
#[tokio::test]
async fn a_thread_receipt_names_its_thread() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = room_with_events(&state).await;
    let threaded = ReceiptRequest {
        thread_id: Some("$root"),
        ..request(&alice, READ, "$e2")
    };

    send(&state, &threaded, TS).await.expect("sent");

    let sent = queued(db.pool(), SERVER_A).await;
    let data = &sent.first().expect("one EDU")["content"][ROOM]["m.read"][alice.as_str()]["data"];
    assert_eq!(*data, json!({ "ts": TS, "thread_id": "$root" }), "the data");
}

/// Setting a receipt through the client path queues it; moving backwards does not.
#[tokio::test]
async fn setting_a_receipt_queues_it_once() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = room_with_events(&state).await;

    set_receipt(&state, &request(&alice, READ, "$e2"))
        .await
        .expect("set");
    set_receipt(&state, &request(&alice, READ, "$e1"))
        .await
        .expect("set backwards: accepted, changes nothing");

    let sent = queued(db.pool(), SERVER_A).await;
    assert_eq!(sent.len(), 1, "only the move forward is sent: {sent:?}");
    let first = sent.first().expect("one EDU");
    assert_eq!(
        first["content"][ROOM]["m.read"][alice.as_str()]["event_ids"],
        json!(["$e2"]),
        "the event"
    );
}

/// Private receipts and the fully-read marker are never sent.
#[tokio::test]
async fn private_receipts_are_not_sent() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = room_with_events(&state).await;

    set_receipt(&state, &request(&alice, READ_PRIVATE, "$e2"))
        .await
        .expect("set");
    set_receipt(&state, &request(&alice, FULLY_READ, "$e2"))
        .await
        .expect("set");
    send(&state, &request(&alice, READ_PRIVATE, "$e3"), TS)
        .await
        .expect("sent");

    for server in [SERVER_A, SERVER_B] {
        assert!(queued(db.pool(), server).await.is_empty(), "{server}");
    }
}

/// A remote user's receipt is not sent on.
#[tokio::test]
async fn a_remote_receipt_is_not_sent_on() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;

    send(&state, &request(BOB, READ, "$e2"), TS)
        .await
        .expect("sent");

    for server in [SERVER_A, SERVER_B] {
        assert!(queued(db.pool(), server).await.is_empty(), "{server}");
    }
}

/// With federation off nothing is queued, and the receipt is still stored.
#[tokio::test]
async fn nothing_is_queued_while_federation_is_off() {
    let db = test_db().await.expect("test database slot");
    let state = matrix_state(db.pool(), false).await;
    let alice = room_with_events(&state).await;

    set_receipt(&state, &request(&alice, READ, "$e2"))
        .await
        .expect("set");

    assert!(
        queued(db.pool(), SERVER_A).await.is_empty(),
        "nothing queued"
    );
    assert!(stored(&state).await.is_some(), "the receipt is stored");
}

/// A remote user's receipt is stored, and shows up in the room's `m.receipt` event.
#[tokio::test]
async fn inbound_receipts_are_stored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;

    receive_ok(&state, SERVER_A, &content("m.read", BOB, &read(&["$e2"]))).await;

    let stored = stored(&state).await.expect("a receipt");
    assert_eq!(
        stored["$e2"]["m.read"][BOB],
        json!({ "ts": TS }),
        "{stored}"
    );
}

/// A threaded receipt is stored with its thread.
#[tokio::test]
async fn an_inbound_thread_receipt_keeps_its_thread() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;
    let receipt = json!({ "event_ids": ["$e2"], "data": { "ts": TS, "thread_id": "$root" } });

    receive_ok(&state, SERVER_A, &content("m.read", BOB, &receipt)).await;

    let stored = stored(&state).await.expect("a receipt");
    assert_eq!(
        stored["$e2"]["m.read"][BOB],
        json!({ "ts": TS, "thread_id": "$root" }),
        "{stored}"
    );
}

/// An inbound receipt never moves a user's receipt backwards.
#[tokio::test]
async fn inbound_receipts_never_move_backwards() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;

    receive_ok(&state, SERVER_A, &content("m.read", BOB, &read(&["$e2"]))).await;
    receive_ok(&state, SERVER_A, &content("m.read", BOB, &read(&["$e1"]))).await;

    let stored = stored(&state).await.expect("a receipt");
    assert!(
        stored["$e2"]["m.read"][BOB].is_object(),
        "stays on $e2: {stored}"
    );
    assert!(stored.get("$e1").is_none(), "never on $e1: {stored}");

    receive_ok(&state, SERVER_A, &content("m.read", BOB, &read(&["$e3"]))).await;

    let moved = stored_now(&state).await;
    assert!(moved["$e3"]["m.read"][BOB].is_object(), "moves on: {moved}");
    assert!(moved.get("$e2").is_none(), "left $e2: {moved}");
}

/// The newest of several events in one receipt wins.
#[tokio::test]
async fn the_newest_event_of_a_receipt_wins() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;

    receive_ok(
        &state,
        SERVER_A,
        &content("m.read", BOB, &read(&["$e3", "$e1"])),
    )
    .await;

    let stored = stored_now(&state).await;
    assert!(stored["$e3"]["m.read"][BOB].is_object(), "on $e3: {stored}");
    assert!(stored.get("$e1").is_none(), "not on $e1: {stored}");
}

/// The stored receipts, expecting there are some.
async fn stored_now(state: &AppState) -> Value {
    stored(state).await.expect("a receipt")
}

/// Users on the origin are stored, others in the same EDU are ignored.
#[tokio::test]
async fn a_user_not_on_the_origin_is_ignored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;
    let both = json!({ ROOM: { "m.read": { BOB: read(&["$e2"]), CAROL: read(&["$e3"]) } } });

    receive_ok(&state, SERVER_A, &both).await;

    let stored = stored_now(&state).await;
    assert!(
        stored["$e2"]["m.read"][BOB].is_object(),
        "bob is stored: {stored}"
    );
    assert!(stored.get("$e3").is_none(), "carol is on b.test: {stored}");
}

/// A user who is not joined to the room is ignored.
#[tokio::test]
async fn a_user_who_is_not_joined_is_ignored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;

    receive_ok(
        &state,
        SERVER_A,
        &content("m.read", "@eve:a.test", &read(&["$e2"])),
    )
    .await;

    assert_eq!(stored(&state).await, None, "eve never joined");
}

/// A room this server has no member in is ignored.
#[tokio::test]
async fn a_room_we_are_not_in_is_ignored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;
    let elsewhere = "!elsewhere:a.test";
    join_room(db.pool(), elsewhere, BOB).await;
    let receipts = json!({ elsewhere: { "m.read": { BOB: read(&["$e2"]) } } });

    receive_ok(&state, SERVER_A, &receipts).await;

    let rooms = vec![elsewhere.to_owned()];
    let (events, position) = receipts_since(&state.db, BOB, &rooms, 0)
        .await
        .expect("receipts are read");
    assert!(
        events.is_empty(),
        "nothing stored for {elsewhere}: {events:?}"
    );
    assert_eq!(position, 0, "the stream did not move");
}

/// Only public read receipts are taken from another server.
#[tokio::test]
async fn private_receipts_from_another_server_are_ignored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;

    receive_ok(
        &state,
        SERVER_A,
        &content(READ_PRIVATE, BOB, &read(&["$e2"])),
    )
    .await;
    receive_ok(&state, SERVER_A, &content(FULLY_READ, BOB, &read(&["$e2"]))).await;

    assert_eq!(stored(&state).await, None, "nothing stored");
}

/// A malformed EDU fails, and a malformed receipt inside a good EDU is skipped.
#[tokio::test]
async fn malformed_content_is_not_stored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;

    let failed = ReceiptHandler
        .handle_edu(&state, SERVER_A, &json!([1, 2]))
        .await;
    assert!(failed.is_err(), "not an object: {failed:?}");

    receive_ok(
        &state,
        SERVER_A,
        &content("m.read", BOB, &json!({ "event_ids": "$e2" })),
    )
    .await;
    assert_eq!(stored(&state).await, None, "the bad receipt is skipped");
}

/// The registry's `m.receipt` handler stores the receipt too.
#[tokio::test]
async fn the_default_registry_handles_receipts() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;

    let handled = EduHandlers::default()
        .dispatch(
            &state,
            SERVER_A,
            "m.receipt",
            &content("m.read", BOB, &read(&["$e2"])),
        )
        .await;

    assert_eq!(handled, Ok(true), "the type is known");
    assert!(stored(&state).await.is_some(), "stored");
}

/// A stored remote receipt wakes the room's waiting syncs.
#[tokio::test]
async fn inbound_receipts_wake_the_room() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = room_with_events(&state).await;
    let notifier = state
        .matrix
        .as_deref()
        .expect("Matrix is loaded")
        .notifier
        .clone();
    let rooms = vec![ROOM.to_owned()];

    let receipt = content("m.read", BOB, &read(&["$e2"]));

    let (reason, ()) = join!(
        notifier.wait_for_change(&alice, &rooms, FAILSAFE),
        receive_ok(&state, SERVER_A, &receipt)
    );

    assert_eq!(reason, WakeReason::Woken, "the room woke");
}

/// Receipts of a server the room's ACL denies are ignored; another server's are stored.
#[tokio::test]
async fn receipts_of_a_denied_server_are_ignored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = room_with_events(&state).await;
    let acl = json!({"allow": ["*"], "deny": [SERVER_A]});
    set_acl(db.pool(), ROOM, "$acl", &acl).await;

    receive_ok(&state, SERVER_A, &content("m.read", BOB, &read(&["$e2"]))).await;
    assert!(
        stored(&state).await.is_none(),
        "a.test is denied, so bob's receipt is not stored"
    );

    receive_ok(&state, SERVER_B, &content("m.read", CAROL, &read(&["$e3"]))).await;
    let kept = stored(&state).await.expect("a receipt");
    assert_eq!(
        kept["$e3"]["m.read"][CAROL],
        json!({ "ts": TS }),
        "b.test is allowed: {kept}"
    );
}

/// A local receipt is still queued for a server the room's ACL denies.
#[tokio::test]
async fn a_receipt_is_queued_for_a_denied_server() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = room_with_events(&state).await;
    let acl = json!({"allow": ["*"], "deny": [SERVER_B]});
    set_acl(db.pool(), ROOM, "$acl", &acl).await;

    send(&state, &request(&alice, READ, "$e2"), TS)
        .await
        .expect("sent");

    assert_eq!(queued(db.pool(), SERVER_A).await.len(), 1, "a.test is told");
    assert_eq!(
        queued(db.pool(), SERVER_B).await.len(),
        1,
        "b.test is denied but still joined, so it is told too"
    );
}
