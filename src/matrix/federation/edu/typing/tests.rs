//! Tests of the `m.typing` EDU, sent and received.
//!
//! Remote typing expires 30 seconds after the EDU: a test reads the state as
//! of a later instant instead of waiting.

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use tokio::join;

use super::*;
use crate::{
    matrix::{
        ephemeral::{
            fixtures::join as join_room,
            typing::{on_typing_changed, typing_since},
        },
        federation::edu::{
            EduHandlers,
            test_world::{
                BOB, CAROL, FAILSAFE, ROOM, SERVER_A, SERVER_B, federating_state, local,
                matrix_state, queued, set_acl, world,
            },
        },
        sync::notifier::WakeReason,
    },
    test_db::test_db,
};

/// The instant `seconds` from now.
fn in_secs(seconds: i64) -> DateTime<Utc> {
    Utc::now() + TimeDelta::seconds(seconds)
}

/// The `m.typing` content for `user_id` in `room_id`.
fn content(room_id: &str, user_id: &str, typing: bool) -> Value {
    json!({ "room_id": room_id, "user_id": user_id, "typing": typing })
}

/// The EDU a server is expected to be sent.
fn expected(user_id: &str, typing: bool) -> Value {
    json!({ "edu_type": "m.typing", "content": content(ROOM, user_id, typing) })
}

/// The users of the `m.typing` event of [`ROOM`] as of `at`, `None` when `/sync` reports no change.
async fn typers_at(state: &AppState, at: DateTime<Utc>) -> Option<Value> {
    let rooms = vec![ROOM.to_owned()];
    let (events, _position) = typing_since(&state.db, &rooms, 0, at)
        .await
        .expect("the typing read succeeds");
    let (room, event) = events.into_iter().next()?;
    assert_eq!(room, ROOM, "the event is of the room asked about");
    assert_eq!(event["type"], "m.typing", "the event type");
    Some(event["content"]["user_ids"].clone())
}

/// Hands `content` of `origin` to the handler, expecting no failure.
async fn receive_ok(state: &AppState, origin: &str, content: &Value) {
    TypingHandler
        .handle_edu(state, origin, content)
        .await
        .expect("the EDU is handled");
}

/// A local user typing is queued for each other server, once, and not for this one.
#[tokio::test]
async fn a_local_typer_is_queued_to_the_other_servers() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = world(&state).await;
    join_room(db.pool(), ROOM, &local(&state, "dave")).await;

    on_typing_changed(&state, ROOM, &alice, true).await;

    for server in [SERVER_A, SERVER_B] {
        assert_eq!(
            queued(db.pool(), server).await,
            [expected(&alice, true)],
            "{server} is told once"
        );
    }
    let own = state.config.matrix.server_name.clone();
    assert!(queued(db.pool(), &own).await.is_empty(), "not this server");
}

/// A local user who stops typing is sent as `typing: false`.
#[tokio::test]
async fn a_local_user_who_stops_is_queued_as_not_typing() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = world(&state).await;

    on_typing_changed(&state, ROOM, &alice, true).await;
    on_typing_changed(&state, ROOM, &alice, false).await;

    assert_eq!(
        queued(db.pool(), SERVER_A).await,
        [expected(&alice, true), expected(&alice, false)],
        "start, then stop"
    );
}

/// Only the servers still in the room are told: a server whose members all left is not.
#[tokio::test]
async fn a_server_with_no_member_in_the_room_is_not_told() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = local(&state, "alice");
    join_room(db.pool(), ROOM, &alice).await;
    join_room(db.pool(), ROOM, BOB).await;

    on_typing_changed(&state, ROOM, &alice, true).await;

    assert_eq!(queued(db.pool(), SERVER_A).await.len(), 1, "a.test is told");
    assert!(
        queued(db.pool(), SERVER_B).await.is_empty(),
        "b.test is not"
    );
}

/// A remote user's typing is never sent on: nothing echoes back.
#[tokio::test]
async fn a_remote_typer_is_not_sent_on() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = world(&state).await;

    on_typing_changed(&state, ROOM, BOB, true).await;
    send(&state, ROOM, CAROL, false).await.expect("sent");

    for server in [SERVER_A, SERVER_B] {
        assert!(queued(db.pool(), server).await.is_empty(), "{server}");
    }
}

/// With federation off nothing is queued.
#[tokio::test]
async fn nothing_is_queued_while_federation_is_off() {
    let db = test_db().await.expect("test database slot");
    let state = matrix_state(db.pool(), false).await;
    let alice = world(&state).await;

    on_typing_changed(&state, ROOM, &alice, true).await;

    assert!(
        queued(db.pool(), SERVER_A).await.is_empty(),
        "nothing queued"
    );
}

/// A remote user's typing is stored, listed to `/sync` and expires after 30 seconds.
#[tokio::test]
async fn inbound_typing_is_stored_and_expires() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = world(&state).await;

    receive_ok(&state, SERVER_A, &content(ROOM, BOB, true)).await;

    assert_eq!(
        typers_at(&state, in_secs(20)).await,
        Some(json!([BOB])),
        "typing within 30 s"
    );
    assert_eq!(
        typers_at(&state, in_secs(40)).await,
        Some(json!([])),
        "typing has expired after 30 s"
    );
}

/// A `typing: false` EDU stops the user.
#[tokio::test]
async fn inbound_typing_false_stops_the_user() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = world(&state).await;

    receive_ok(&state, SERVER_A, &content(ROOM, BOB, true)).await;
    receive_ok(&state, SERVER_A, &content(ROOM, BOB, false)).await;

    assert_eq!(
        typers_at(&state, in_secs(1)).await,
        Some(json!([])),
        "nobody types"
    );
}

/// The registry's `m.typing` handler stores the state too.
#[tokio::test]
async fn the_default_registry_handles_typing() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = world(&state).await;

    let handled = EduHandlers::default()
        .dispatch(&state, SERVER_A, "m.typing", &content(ROOM, BOB, true))
        .await;

    assert_eq!(handled, Ok(true), "the type is known");
    assert_eq!(
        typers_at(&state, in_secs(1)).await,
        Some(json!([BOB])),
        "stored"
    );
}

/// A user not on the origin is ignored.
#[tokio::test]
async fn a_user_not_on_the_origin_is_ignored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = world(&state).await;

    receive_ok(&state, SERVER_A, &content(ROOM, CAROL, true)).await;

    assert_eq!(
        typers_at(&state, in_secs(1)).await,
        None,
        "carol is not on a.test"
    );
}

/// A user on the origin who is not joined to the room is ignored.
#[tokio::test]
async fn a_user_who_is_not_joined_is_ignored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = world(&state).await;

    receive_ok(&state, SERVER_A, &content(ROOM, "@eve:a.test", true)).await;

    assert_eq!(
        typers_at(&state, in_secs(1)).await,
        None,
        "eve never joined"
    );
}

/// A room this server has no member in is ignored.
#[tokio::test]
async fn a_room_we_are_not_in_is_ignored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = world(&state).await;
    let elsewhere = "!elsewhere:a.test";
    join_room(db.pool(), elsewhere, BOB).await;

    receive_ok(&state, SERVER_A, &content(elsewhere, BOB, true)).await;

    let rooms = vec![elsewhere.to_owned()];
    let (events, position) = typing_since(db.pool(), &rooms, 0, in_secs(1))
        .await
        .expect("the typing read succeeds");
    assert!(
        events.is_empty(),
        "nothing stored for {elsewhere}: {events:?}"
    );
    assert_eq!(position, 0, "the stream did not move");
}

/// An EDU that is not an `m.typing` content is a failure of that EDU.
#[tokio::test]
async fn a_malformed_edu_is_an_error() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;

    let result = TypingHandler
        .handle_edu(&state, SERVER_A, &json!({ "room_id": ROOM }))
        .await;

    assert!(result.is_err(), "missing fields: {result:?}");
}

/// A stored remote typing state wakes the room's waiting syncs.
#[tokio::test]
async fn inbound_typing_wakes_the_room() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = world(&state).await;
    let notifier = state
        .matrix
        .as_deref()
        .expect("Matrix is loaded")
        .notifier
        .clone();
    let rooms = vec![ROOM.to_owned()];

    let typing = content(ROOM, BOB, true);

    let (reason, ()) = join!(
        notifier.wait_for_change(&alice, &rooms, FAILSAFE),
        receive_ok(&state, SERVER_A, &typing)
    );

    assert_eq!(reason, WakeReason::Woken, "the room woke");
}

/// Typing of a server the room's ACL denies is ignored; another server's is stored.
#[tokio::test]
async fn typing_of_a_denied_server_is_ignored() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let _alice = world(&state).await;
    let acl = json!({"allow": ["*"], "deny": [SERVER_A]});
    set_acl(db.pool(), ROOM, "$acl", &acl).await;

    receive_ok(&state, SERVER_A, &content(ROOM, BOB, true)).await;
    assert_eq!(
        typers_at(&state, in_secs(1)).await,
        None,
        "a.test is denied, so bob's typing is not stored"
    );

    receive_ok(&state, SERVER_B, &content(ROOM, CAROL, true)).await;
    assert_eq!(
        typers_at(&state, in_secs(1)).await,
        Some(json!([CAROL])),
        "b.test is allowed"
    );
}

/// A local user's typing is still queued for a server the room's ACL denies.
#[tokio::test]
async fn typing_is_queued_for_a_denied_server() {
    let db = test_db().await.expect("test database slot");
    let state = federating_state(db.pool()).await;
    let alice = world(&state).await;
    let acl = json!({"allow": ["*"], "deny": [SERVER_B]});
    set_acl(db.pool(), ROOM, "$acl", &acl).await;

    on_typing_changed(&state, ROOM, &alice, true).await;

    assert_eq!(
        queued(db.pool(), SERVER_A).await,
        [expected(&alice, true)],
        "a.test is told"
    );
    assert_eq!(
        queued(db.pool(), SERVER_B).await,
        [expected(&alice, true)],
        "b.test is denied but still joined, so it is told too"
    );
}
