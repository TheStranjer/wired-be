//! Tests of the events a room with partial state holds back, and of their reprocessing.

use serde_json::json;

use super::{
    MEMBER,
    support::{MESSAGE, ROOM, Rig, Spec, event},
};
use crate::{
    matrix::{
        events::builder::Pdu,
        federation::partial_state::{Resynced, resync_room},
    },
    models::{matrix_partial_state, matrix_room_state},
};

/// A user whose join the room's partial state does not hold.
const CAROL: &str = "@carol:remote.test";

/// Carol's join and her message after the room's last event, with the join served as an auth event.
struct Scene {
    /// Carol's join: stored by nobody yet.
    join: Pdu,
    /// Her message; its auth events name her join.
    message: Pdu,
}

/// Builds the scene on `rig`: the mock serves the auth chain of the message.
fn scene(rig: &Rig) -> Scene {
    let room = &rig.room;
    let join = event(
        &rig.remote,
        &Spec::new(CAROL, MEMBER, Some(CAROL), json!({"membership": "join"}))
            .after(&[&room.rules])
            .authorised_by(&[&room.create, &room.levels, &room.rules]),
    );
    let content = json!({"msgtype": "m.text", "body": "hi"});
    let message = event(
        &rig.remote,
        &Spec::new(CAROL, MESSAGE, None, content)
            .after(&[&room.bob_join])
            .authorised_by(&[&room.create, &room.levels, &join]),
    );
    rig.serve_auth(&message, &[&room.create, &room.levels, &join]);
    Scene { join, message }
}

/// Marks the rig's room partial, naming the mock's server as in the room.
async fn make_partial(rig: &Rig) {
    matrix_partial_state::mark(&rig.state.db, ROOM, std::slice::from_ref(&rig.origin))
        .await
        .expect("the room is marked");
}

/// Makes the mock answer `state_ids` at the local join with the room's state plus Carol's join.
fn serve_complete_state(rig: &Rig, carol_join: &Pdu) {
    let room = &rig.room;
    rig.serve_state_ids(
        &room.local_join,
        &[
            &room.create,
            &room.alice_join,
            &room.levels,
            &room.rules,
            &room.local_join,
            carol_join,
        ],
        &[&room.create, &room.alice_join, &room.levels],
    );
}

/// In a complete room, the message of a user the state lacks is rejected.
#[tokio::test]
async fn without_partial_state_the_message_of_an_unknown_member_is_rejected() {
    let rig = Rig::new().await;
    let scene = scene(&rig);

    let outcome = rig.handle(&scene.message).await;

    assert_eq!(outcome.result, Ok(()), "a rejection is answered {{}}");
    let row = rig.row(&scene.message.event_id).await.expect("stored");
    assert!(row.rejected_reason.is_some(), "stored as rejected");
}

/// In a partial room the same message is queued, not stored, and the sender is told it is in.
#[tokio::test]
async fn in_a_partial_room_the_message_is_held_back_not_rejected() {
    let rig = Rig::new().await;
    make_partial(&rig).await;
    let scene = scene(&rig);

    let outcome = rig.handle(&scene.message).await;

    assert_eq!(outcome.result, Ok(()), "the sender is told it is accepted");
    assert!(
        rig.row(&scene.message.event_id).await.is_none(),
        "nothing is stored for it"
    );
    let held = matrix_partial_state::pending(&rig.state.db, ROOM)
        .await
        .expect("reads");
    assert_eq!(held.len(), 1, "one event is held");
    assert_eq!(
        held.first().map(|item| item.origin.as_str()),
        Some(rig.origin.as_str()),
        "with the server that sent it"
    );
}

/// A good message in a partial room is persisted at once, not held.
#[tokio::test]
async fn in_a_partial_room_a_message_the_rules_allow_is_stored() {
    let rig = Rig::new().await;
    make_partial(&rig).await;
    let message = rig.message("hello", &[&rig.room.bob_join]);

    let outcome = rig.handle(&message).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
    let row = rig.row(&message.event_id).await.expect("stored");
    assert!(
        !row.outlier && row.rejected_reason.is_none(),
        "an ordinary event"
    );
    assert!(
        matrix_partial_state::pending(&rig.state.db, ROOM)
            .await
            .expect("reads")
            .is_empty(),
        "nothing is held"
    );
}

/// The resync completes the state, then the held message goes through and is accepted.
#[tokio::test]
async fn the_held_message_is_reprocessed_once_the_state_is_complete() {
    let rig = Rig::new().await;
    make_partial(&rig).await;
    let scene = scene(&rig);
    let held = rig.handle(&scene.message).await;
    assert_eq!(held.result, Ok(()), "held");
    serve_complete_state(&rig, &scene.join);

    let resynced = resync_room(&rig.state, ROOM, &rig.room.local_join.event_id)
        .await
        .expect("the resync completes");

    assert_eq!(
        resynced,
        Resynced::Completed {
            fetched: 0,
            reprocessed: 1
        },
        "the join was fetched with the auth events already; the held message went through"
    );
    let row = rig.row(&scene.message.event_id).await.expect("stored now");
    assert!(!row.outlier, "an ordinary event");
    assert_eq!(row.rejected_reason, None, "accepted: Carol is a member now");
    assert!(
        matrix_partial_state::pending(&rig.state.db, ROOM)
            .await
            .expect("reads")
            .is_empty(),
        "nothing is held any more"
    );
    assert!(
        !matrix_partial_state::is_partial(&rig.state.db, ROOM)
            .await
            .expect("reads"),
        "the state is complete"
    );
    assert!(
        matrix_room_state::is_joined(&rig.state.db, ROOM, CAROL)
            .await
            .expect("reads"),
        "Carol is in the member list"
    );
}
