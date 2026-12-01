//! Tests of the profile fan-out.

use super::{
    AccountEvent, fire, join_room, make_room, member, member_events, membership_of, queued,
    quiet_state, rename, run,
};
use crate::{
    matrix::account_events::{KIND_PROFILE_FANOUT, handle_profile_fanout},
    models::{matrix_account, matrix_profile},
    state::AppState,
};

/// The display name `user_id` has in `room_id`'s member event.
async fn shown_name(state: &AppState, room_id: &str, user_id: &str) -> Option<String> {
    membership_of(state, room_id, user_id)
        .await
        .and_then(|row| row.display_name)
}

#[tokio::test]
async fn a_profile_change_sends_a_member_event_to_every_joined_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (alice, alice_row) = member(&state, "ae_prof_a").await;
    let (bob, _bob_row) = member(&state, "ae_prof_b").await;
    let own = make_room(&state, &alice).await;
    let joined = make_room(&state, &bob).await;
    join_room(&state, &alice, &joined).await;
    let other = make_room(&state, &bob).await;
    let renamed = rename(&state, &alice_row, "Alice Renamed").await;

    fire(&state, &renamed, AccountEvent::ProfileChanged).await;
    let jobs = queued(db.pool(), KIND_PROFILE_FANOUT).await;
    assert_eq!(jobs.len(), 1, "one job, not one send inline");
    assert_ne!(
        shown_name(&state, &joined, &alice.user_id).await.as_deref(),
        Some("Alice Renamed"),
        "nothing is sent before the job runs"
    );
    let events_before = member_events(&state, &joined, &alice.user_id).await;
    let first = jobs.first().expect("a job").clone();
    run(handle_profile_fanout, &state, first.clone())
        .await
        .expect("the job runs");

    for room in [&own, &joined] {
        assert_eq!(
            shown_name(&state, room, &alice.user_id).await.as_deref(),
            Some("Alice Renamed"),
            "the new name is in {room}"
        );
        assert_eq!(
            membership_of(&state, room, &alice.user_id)
                .await
                .map(|row| row.membership)
                .as_deref(),
            Some("join"),
            "still joined to {room}"
        );
    }
    assert_eq!(
        member_events(&state, &joined, &alice.user_id).await,
        events_before + 1,
        "one new member event in the room"
    );
    assert!(
        membership_of(&state, &other, &alice.user_id)
            .await
            .is_none(),
        "no event in a room alice is not in"
    );

    run(handle_profile_fanout, &state, first)
        .await
        .expect("the job runs again");
    assert_eq!(
        member_events(&state, &joined, &alice.user_id).await,
        events_before + 1,
        "a second run finds the profile in place and sends nothing"
    );
}

#[tokio::test]
async fn a_new_avatar_is_sent_with_the_name() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (alice, alice_row) = member(&state, "ae_prof_av").await;
    let room = make_room(&state, &alice).await;
    matrix_profile::set_avatar_mxc(&state.db, alice_row.id, "mxc://test.example/avatar")
        .await
        .expect("the avatar is stored");

    fire(&state, &alice_row, AccountEvent::ProfileChanged).await;
    let jobs = queued(db.pool(), KIND_PROFILE_FANOUT).await;
    run(
        handle_profile_fanout,
        &state,
        jobs.first().expect("a job").clone(),
    )
    .await
    .expect("the job runs");

    let row = membership_of(&state, &room, &alice.user_id)
        .await
        .expect("a membership");
    assert_eq!(
        row.avatar_url.as_deref(),
        Some("mxc://test.example/avatar"),
        "the avatar is in the member event"
    );
    assert_eq!(row.membership, "join", "same membership");
}

#[tokio::test]
async fn rooms_are_sent_in_batches_of_twenty() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (alice, alice_row) = member(&state, "ae_prof_many").await;
    let mut rooms = Vec::new();
    for _ in 0..21 {
        rooms.push(make_room(&state, &alice).await);
    }
    rooms.sort();
    let renamed = rename(&state, &alice_row, "Many Rooms").await;
    fire(&state, &renamed, AccountEvent::ProfileChanged).await;
    let first = queued(db.pool(), KIND_PROFILE_FANOUT)
        .await
        .first()
        .expect("a job")
        .clone();

    run(handle_profile_fanout, &state, first)
        .await
        .expect("the first run");

    let mut updated = Vec::new();
    for room in &rooms {
        if shown_name(&state, room, &alice.user_id).await.as_deref() == Some("Many Rooms") {
            updated.push(room.clone());
        }
    }
    assert_eq!(updated.len(), 20, "one run sends to twenty rooms");
    assert_eq!(
        updated,
        rooms.iter().take(20).cloned().collect::<Vec<_>>(),
        "the first twenty in room-ID order"
    );
    let all = queued(db.pool(), KIND_PROFILE_FANOUT).await;
    assert_eq!(all.len(), 2, "the rest is handed to a new job");
    let next = all.get(1).expect("the second job").clone();
    assert_eq!(
        next["after"],
        serde_json::json!(rooms.get(19).expect("twenty rooms")),
        "it starts after the last room done"
    );

    run(handle_profile_fanout, &state, next)
        .await
        .expect("the second run");

    let last = rooms.last().expect("a last room");
    assert_eq!(
        shown_name(&state, last, &alice.user_id).await.as_deref(),
        Some("Many Rooms"),
        "the twenty-first room is updated by the second run"
    );
    assert_eq!(
        queued(db.pool(), KIND_PROFILE_FANOUT).await.len(),
        2,
        "nothing is left to hand on"
    );
}

#[tokio::test]
async fn a_deactivated_account_sends_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (alice, alice_row) = member(&state, "ae_prof_gone").await;
    let room = make_room(&state, &alice).await;
    let renamed = rename(&state, &alice_row, "Too Late").await;
    fire(&state, &renamed, AccountEvent::ProfileChanged).await;
    let job = queued(db.pool(), KIND_PROFILE_FANOUT)
        .await
        .first()
        .expect("a job")
        .clone();
    let marked = matrix_account::deactivate(&state.db, alice_row.id, false)
        .await
        .expect("the account is deactivated");
    assert!(marked, "the account has a row");
    let events = member_events(&state, &room, &alice.user_id).await;

    run(handle_profile_fanout, &state, job)
        .await
        .expect("the job runs");

    assert_eq!(
        member_events(&state, &room, &alice.user_id).await,
        events,
        "no member event for a deactivated account"
    );
}

#[tokio::test]
async fn a_deactivated_account_queues_no_fanout() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (_alice, alice_row) = member(&state, "ae_prof_off").await;
    let marked = matrix_account::deactivate(&state.db, alice_row.id, false)
        .await
        .expect("the account is deactivated");
    assert!(marked, "the account has a row");

    fire(&state, &alice_row, AccountEvent::ProfileChanged).await;

    assert!(
        queued(db.pool(), KIND_PROFILE_FANOUT).await.is_empty(),
        "no job"
    );
}
