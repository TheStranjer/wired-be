//! Tests of accepting an invite to a room another server hosts.

use std::time::Duration;

use serde_json::json;

use super::{
    count, current_state, join,
    support::{ALICE, FakeRoom, ROOM, Rig, id_of, rig, start_mock},
};
use crate::models::{
    matrix_event::{self, NewMatrixEvent},
    matrix_invite_room_state::{self, RemoteInvite},
    matrix_room_state::{self, StateChange},
};

/// The ID of the invite the tests store.
const INVITE: &str = "$invite";

/// Stores an invite of the rig's user as an inbound `PUT /v2/invite` does.
///
/// The room's current state then holds the invite member event and nothing else.
async fn invited(rig: &Rig) {
    let user = rig.user();
    let pdu = json!({
        "type": "m.room.member",
        "state_key": user,
        "sender": ALICE,
        "room_id": ROOM,
        "content": {"membership": "invite"},
        "origin_server_ts": 1000,
        "depth": 5,
        "prev_events": [],
        "auth_events": [],
    });
    let mut conn = rig.db.pool().acquire().await.expect("a connection");
    let stored = matrix_event::insert(
        &mut conn,
        &NewMatrixEvent {
            event_id: INVITE,
            room_id: ROOM,
            kind: "m.room.member",
            state_key: Some(&user),
            sender: ALICE,
            origin_server_ts: 1000,
            depth: 5,
            topological_ordering: 5,
            json: &pdu,
            outlier: true,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        },
    )
    .await
    .expect("the invite stores");
    assert!(stored.is_some(), "the invite is a new event");
    matrix_room_state::apply_current_state_delta(
        &mut conn,
        ROOM,
        &[StateChange {
            kind: "m.room.member",
            state_key: &user,
            event_id: Some(INVITE),
        }],
    )
    .await
    .expect("the invite is the current state");
    drop(conn);
    matrix_invite_room_state::upsert(
        rig.db.pool(),
        &RemoteInvite {
            room_id: ROOM.to_owned(),
            user_id: user,
            sender: ALICE.to_owned(),
            event_id: INVITE.to_owned(),
            invite_room_state: json!([]),
        },
    )
    .await
    .expect("the invite stub stores");
}

#[tokio::test]
async fn accepting_an_invite_joins_the_room_and_replaces_the_stub_state() {
    let rig = rig().await;
    invited(&rig).await;
    let mock = rig.serving(rig.room.good_answer()).await;
    let user = rig.user();

    let joined = join(&rig, &[&mock.destination]).await;

    assert_eq!(
        joined.as_deref().ok(),
        Some(ROOM),
        "the join is not refused"
    );
    let join_requests = mock.seen_with("/send_join/");
    let sent = join_requests
        .first()
        .and_then(|seen| seen.body.clone())
        .expect("the join was sent");
    let membership = matrix_room_state::membership_of(rig.db.pool(), ROOM, &user)
        .await
        .expect("reads")
        .expect("the user has a membership");
    assert_eq!(membership.membership, "join", "the invite became a join");
    assert_eq!(
        membership.event_id,
        id_of(&sent),
        "read from the join event"
    );
    assert_eq!(
        matrix_room_state::rooms_for_user(rig.db.pool(), &user, "join")
            .await
            .expect("reads"),
        [ROOM],
        "the room is one the user has joined"
    );
    assert!(
        matrix_room_state::rooms_for_user(rig.db.pool(), &user, "invite")
            .await
            .expect("reads")
            .is_empty(),
        "and no longer one they are invited to"
    );
    let state = current_state(&rig).await;
    assert!(
        state.iter().all(|(_, _, event_id)| event_id != INVITE),
        "the invite does not survive in the current state: {state:?}"
    );
    assert!(
        state
            .iter()
            .any(|(kind, key, _)| kind == "m.room.create" && key.is_empty()),
        "the room's own state is current: {state:?}"
    );
    assert_eq!(
        matrix_invite_room_state::get(rig.db.pool(), ROOM, &user)
            .await
            .expect("reads"),
        None,
        "the stored invite is dropped"
    );
}

#[tokio::test]
async fn a_refused_join_keeps_the_invite() {
    let rig = rig().await;
    invited(&rig).await;
    let nothing = start_mock().await;

    let joined = join(&rig, &[&nothing.destination]).await;

    assert!(joined.is_err(), "a server without the room cannot join us");
    assert_eq!(
        matrix_room_state::rooms_for_user(rig.db.pool(), &rig.user(), "invite")
            .await
            .expect("reads"),
        [ROOM],
        "the user is still invited"
    );
    assert!(
        matrix_invite_room_state::get(rig.db.pool(), ROOM, &rig.user())
            .await
            .expect("reads")
            .is_some(),
        "and the stored invite stays"
    );
}

#[tokio::test]
async fn an_invite_whose_first_acceptance_failed_can_be_accepted_again() {
    let rig = rig().await;
    invited(&rig).await;
    let room = &rig.room;
    let incomplete = FakeRoom::answer(
        &[room.create.clone(), room.levels.clone(), room.rules.clone()],
        &[room.create.clone(), room.levels.clone()],
    );
    let first = rig.serving(incomplete).await;

    let failed = join(&rig, &[&first.destination]).await;

    assert!(failed.is_err(), "the first acceptance fails");
    assert_eq!(
        count(&rig, "matrix_rooms").await,
        0,
        "the failed attempt leaves no room record, so the room is not taken for one held here"
    );
    assert!(
        matrix_invite_room_state::get(rig.db.pool(), ROOM, &rig.user())
            .await
            .expect("reads")
            .is_some(),
        "the invite stays"
    );

    rig.clock.advance(Duration::from_secs(1));
    let second = rig.serving(rig.room.good_answer()).await;
    let joined = join(&rig, &[&second.destination]).await;

    assert_eq!(joined.as_deref().ok(), Some(ROOM), "the second try joins");
    assert!(
        matrix_room_state::is_joined(rig.db.pool(), ROOM, &rig.user())
            .await
            .expect("reads"),
        "the user is in the room"
    );
    assert!(
        current_state(&rig)
            .await
            .iter()
            .all(|(_, _, event_id)| event_id != INVITE),
        "and the invite is gone from the state"
    );
}
