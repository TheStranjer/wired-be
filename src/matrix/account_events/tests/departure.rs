//! Tests of the departure job: deactivation and deletion.

use serde_json::Value;

use super::{
    AccountEvent, fire, invite, join_room, make_room, member, member_events, membership_of, queued,
    quiet_state, run,
};
use crate::{
    matrix::account_events::{KIND_DEPART, handle_depart},
    models::{matrix_account, matrix_device, matrix_profile},
    state::AppState,
};

/// How many access tokens `user_id` holds.
async fn tokens_of(state: &AppState, user_id: uuid::Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM oauth_tokens WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(&state.db)
        .await
        .expect("the tokens count")
}

/// The content of the member event the membership of `user_id` in `room_id` was read from.
async fn current_member_content(state: &AppState, room_id: &str, user_id: &str) -> Value {
    let row = membership_of(state, room_id, user_id)
        .await
        .expect("a membership");
    sqlx::query_scalar::<_, Value>(
        "SELECT json -> 'content' FROM matrix_events WHERE event_id = $1",
    )
    .bind(row.event_id)
    .fetch_one(&state.db)
    .await
    .expect("the member event reads")
}

/// The membership of `user_id` in `room_id`, as a word.
async fn state_in(state: &AppState, room_id: &str, user_id: &str) -> Option<String> {
    membership_of(state, room_id, user_id)
        .await
        .map(|row| row.membership)
}

#[tokio::test]
async fn deactivation_leaves_rooms_rejects_invites_and_deletes_devices() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (alice, alice_row) = member(&state, "ae_dep_a").await;
    let (bob, _bob_row) = member(&state, "ae_dep_b").await;
    let own = make_room(&state, &alice).await;
    let bobs = make_room(&state, &bob).await;
    join_room(&state, &alice, &bobs).await;
    let invited_to = make_room(&state, &bob).await;
    invite(&state, &bob, &invited_to, &alice).await;
    assert_eq!(
        state_in(&state, &invited_to, &alice.user_id)
            .await
            .as_deref(),
        Some("invite"),
        "alice starts invited"
    );

    fire(&state, &alice_row, AccountEvent::Deactivated).await;
    let jobs = queued(db.pool(), KIND_DEPART).await;
    assert_eq!(jobs.len(), 1, "one departure job");
    assert_eq!(
        state_in(&state, &own, &alice.user_id).await.as_deref(),
        Some("join"),
        "nothing happens inline"
    );
    run(handle_depart, &state, jobs.first().expect("a job").clone())
        .await
        .expect("the job runs");

    for room in [&own, &bobs, &invited_to] {
        assert_eq!(
            state_in(&state, room, &alice.user_id).await.as_deref(),
            Some("leave"),
            "alice left {room}"
        );
    }
    assert_eq!(
        current_member_content(&state, &bobs, &alice.user_id).await,
        serde_json::json!({"membership": "leave"}),
        "the leave event carries no displayname or avatar"
    );
    assert_eq!(
        state_in(&state, &bobs, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is untouched"
    );
    let devices = matrix_device::list_for_user(&state.db, alice_row.id)
        .await
        .expect("devices read");
    assert!(devices.is_empty(), "every device is gone");
    assert_eq!(tokens_of(&state, alice_row.id).await, 0, "and its token");
    let account = matrix_account::get(&state.db, alice_row.id)
        .await
        .expect("the account reads")
        .expect("the account exists");
    assert!(account.deactivated_at.is_some(), "deactivated");
    assert!(!account.erased, "a deactivation does not erase");
}

#[tokio::test]
async fn deletion_erases_and_is_safe_to_run_twice() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (alice, alice_row) = member(&state, "ae_del_a").await;
    let (bob, _bob_row) = member(&state, "ae_del_b").await;
    let room = make_room(&state, &bob).await;
    join_room(&state, &alice, &room).await;
    let invited_to = make_room(&state, &bob).await;
    invite(&state, &bob, &invited_to, &alice).await;
    matrix_profile::set_avatar_mxc(&state.db, alice_row.id, "mxc://test.example/mine")
        .await
        .expect("an avatar");

    // The users.delete job retries the hook, so it fires and queues twice.
    fire(&state, &alice_row, AccountEvent::Deleted).await;
    fire(&state, &alice_row, AccountEvent::Deleted).await;
    let jobs = queued(db.pool(), KIND_DEPART).await;
    assert_eq!(jobs.len(), 2, "one job per hook call");
    assert_eq!(
        jobs.first().expect("a job")["erase"],
        serde_json::json!(true),
        "the deletion erases"
    );
    let first = jobs.first().expect("a job").clone();
    let second = jobs.get(1).expect("a second job").clone();

    run(handle_depart, &state, first.clone())
        .await
        .expect("the first run");
    let events = member_events(&state, &room, &alice.user_id).await;
    let invite_events = member_events(&state, &invited_to, &alice.user_id).await;
    run(handle_depart, &state, second)
        .await
        .expect("the second run");
    run(handle_depart, &state, first)
        .await
        .expect("a third run");

    for target in [&room, &invited_to] {
        assert_eq!(
            state_in(&state, target, &alice.user_id).await.as_deref(),
            Some("leave"),
            "alice is out of {target}"
        );
    }
    assert_eq!(
        member_events(&state, &room, &alice.user_id).await,
        events,
        "a repeat sends no further leave"
    );
    assert_eq!(
        member_events(&state, &invited_to, &alice.user_id).await,
        invite_events,
        "a repeat rejects no invite twice"
    );
    assert_eq!(
        current_member_content(&state, &room, &alice.user_id).await,
        serde_json::json!({"membership": "leave"}),
        "no profile in the leave"
    );
    let account = matrix_account::get(&state.db, alice_row.id)
        .await
        .expect("the account reads")
        .expect("the account exists");
    assert!(account.erased, "erased");
    assert!(account.deactivated_at.is_some(), "deactivated");
    assert_eq!(
        matrix_profile::get(&state.db, alice_row.id)
            .await
            .expect("the profile reads"),
        None,
        "the profile is gone"
    );
    assert!(
        matrix_device::list_for_user(&state.db, alice_row.id)
            .await
            .expect("devices read")
            .is_empty(),
        "no devices"
    );
}

#[tokio::test]
async fn deleting_a_deactivated_account_erases_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (alice, alice_row) = member(&state, "ae_dep_then_del").await;
    let room = make_room(&state, &alice).await;
    fire(&state, &alice_row, AccountEvent::Deactivated).await;
    fire(&state, &alice_row, AccountEvent::Deleted).await;
    let jobs = queued(db.pool(), KIND_DEPART).await;

    for job in jobs {
        run(handle_depart, &state, job).await.expect("the job runs");
    }

    let account = matrix_account::get(&state.db, alice_row.id)
        .await
        .expect("the account reads")
        .expect("the account exists");
    assert!(account.erased, "erased by the deletion");
    assert_eq!(
        state_in(&state, &room, &alice.user_id).await.as_deref(),
        Some("leave"),
        "left"
    );
}

#[tokio::test]
async fn reactivation_clears_the_flag_without_rejoining() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (alice, alice_row) = member(&state, "ae_react").await;
    let room = make_room(&state, &alice).await;
    fire(&state, &alice_row, AccountEvent::Deactivated).await;
    let job = queued(db.pool(), KIND_DEPART)
        .await
        .first()
        .expect("a job")
        .clone();
    run(handle_depart, &state, job).await.expect("the job runs");

    fire(&state, &alice_row, AccountEvent::Reactivated).await;

    let account = matrix_account::get(&state.db, alice_row.id)
        .await
        .expect("the account reads")
        .expect("the account exists");
    assert_eq!(account.deactivated_at, None, "reactivated");
    assert_eq!(
        state_in(&state, &room, &alice.user_id).await.as_deref(),
        Some("leave"),
        "the room is not rejoined"
    );
}

#[tokio::test]
async fn reactivation_does_not_undo_an_erasure() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (_alice, alice_row) = member(&state, "ae_react_erased").await;
    fire(&state, &alice_row, AccountEvent::Deleted).await;
    let job = queued(db.pool(), KIND_DEPART)
        .await
        .first()
        .expect("a job")
        .clone();
    run(handle_depart, &state, job).await.expect("the job runs");

    fire(&state, &alice_row, AccountEvent::Reactivated).await;

    let account = matrix_account::get(&state.db, alice_row.id)
        .await
        .expect("the account reads")
        .expect("the account exists");
    assert!(
        account.deactivated_at.is_some(),
        "an erased account stays out"
    );
    assert!(account.erased, "still erased");
}
