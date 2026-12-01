//! Tests of a join that fails once and is tried again.
//!
//! The first `send_join` answer leaves out the founder's join, which the power
//! levels and the join rules name as an auth event. Those events are stored
//! rejected for lack of data, and the join is refused. The second answer is
//! complete: everything the first attempt rejected must be checked afresh.

use std::time::Duration;

use serde_json::{Value, json};

use super::{
    count, join,
    support::{CAROL, FakeRoom, REMOTE, ROOM, Rig, Spec, id_of, rig, signed},
};
use crate::models::{matrix_event, matrix_partial_state, matrix_room_state};

/// The room's state and chain without the founder's join.
fn incomplete(room: &FakeRoom) -> Value {
    FakeRoom::answer(
        &[room.create.clone(), room.levels.clone(), room.rules.clone()],
        &[room.create.clone(), room.levels.clone()],
    )
}

/// Makes the next attempt's join event a different one: time has passed.
fn later(rig: &Rig) {
    rig.clock.advance(Duration::from_secs(1));
}

/// The stored rejection of `event`: `None` when it is accepted; fails the test when it is not stored.
async fn rejection(rig: &Rig, event: &Value) -> Option<String> {
    matrix_event::get(rig.db.pool(), &id_of(event))
        .await
        .expect("reads")
        .expect("the event is stored")
        .rejected_reason
}

#[tokio::test]
async fn a_join_whose_first_answer_missed_an_auth_event_works_the_second_time() {
    let rig = rig().await;
    let room = &rig.room;
    let first = rig.serving(incomplete(room)).await;

    let failed = join(&rig, &[&first.destination]).await;

    assert!(failed.is_err(), "the incomplete answer cannot be joined on");
    assert!(
        rejection(&rig, &room.levels)
            .await
            .is_some_and(|reason| reason.starts_with("missing auth event")),
        "the power levels were rejected for the missing event"
    );
    assert_eq!(
        count(&rig, "matrix_rooms").await,
        0,
        "no record of a room nothing was joined to"
    );

    later(&rig);
    let second = rig.serving(room.good_answer()).await;
    let joined = join(&rig, &[&second.destination]).await;

    assert_eq!(joined.as_deref().ok(), Some(ROOM), "the second try joins");
    for event in room.state() {
        assert_eq!(
            rejection(&rig, &event).await,
            None,
            "{} is accepted now",
            event["type"]
        );
    }
    assert_eq!(count(&rig, "matrix_rooms").await, 1, "the room is recorded");
    assert!(
        matrix_room_state::is_joined(rig.db.pool(), ROOM, &rig.user())
            .await
            .expect("reads"),
        "the user is joined"
    );
}

#[tokio::test]
async fn an_event_rejected_for_a_real_reason_stays_rejected() {
    let rig = rig().await;
    let room = &rig.room;
    let stranger = signed(
        &Spec {
            kind: "m.room.topic",
            state_key: "",
            sender: CAROL,
            content: json!({"topic": "not mine to set"}),
            depth: 5,
            prev: &[id_of(&room.rules)],
            auth: &[
                id_of(&room.create),
                id_of(&room.levels),
                id_of(&room.founder),
            ],
        },
        &room.key,
    );
    let first = rig.serving(incomplete(room)).await;
    let failed = join(&rig, &[&first.destination]).await;
    assert!(failed.is_err(), "the first answer fails");

    later(&rig);
    let mut state = room.state();
    state.push(stranger.clone());
    let second = rig.serving(FakeRoom::answer(&state, &room.chain())).await;
    let joined = join(&rig, &[&second.destination]).await;

    assert_eq!(joined.as_deref().ok(), Some(ROOM), "the join works");
    assert_eq!(rejection(&rig, &room.levels).await, None, "levels accepted");
    let reason = rejection(&rig, &stranger).await;
    assert!(
        reason
            .as_deref()
            .is_some_and(|text| !text.starts_with("missing auth event")),
        "the topic of a non-member is rejected for its own sake: {reason:?}"
    );
}

#[tokio::test]
async fn a_failed_partial_join_leaves_no_partial_room_behind() {
    let rig = rig().await;
    let room = &rig.room;
    let answer = json!({
        "origin": REMOTE,
        "state": [room.create, room.levels, room.rules],
        "auth_chain": [room.create, room.levels],
        "members_omitted": true,
        "servers_in_room": [REMOTE],
    });
    let mock = rig.serving(answer).await;

    let failed = join(&rig, &[&mock.destination]).await;

    assert!(failed.is_err(), "the join fails");
    assert_eq!(count(&rig, "matrix_rooms").await, 0, "no room record");
    assert!(
        !matrix_partial_state::is_partial(rig.db.pool(), ROOM)
            .await
            .expect("reads"),
        "no partial flag"
    );
    assert!(
        matrix_partial_state::servers(rig.db.pool(), ROOM)
            .await
            .expect("reads")
            .is_empty(),
        "no servers noted"
    );
}
