//! Tests of the typing state, the `/sync` read and the sweep.
//!
//! The clock is always an argument: a test moves it, it never sleeps.

use std::sync::Arc;

use tokio::time::timeout;

use super::*;
use crate::{
    jobs::{JobError, scheduler::periodic_jobs},
    matrix::{
        state_handle::MatrixState,
        sync::{notifier::WakeReason, token::StreamPositions},
    },
    protocols::{adapter::ProtocolAdapter as _, matrix::Matrix},
    test_support::app_state,
};

/// A room the tests share.
const ROOM: &str = "!room:test";
/// Another room.
const OTHER_ROOM: &str = "!other:test";
/// The first typer.
const ALICE: &str = "@alice:test";
/// The second typer.
const BOB: &str = "@bob:test";
/// The first attempt of a job with a budget of three.
const FIRST_ATTEMPT: AttemptInfo = AttemptInfo {
    attempts: 1,
    max_attempts: 3,
};
/// The real-time ceiling on a test that waits for a wakeup: a failsafe only.
const FAILSAFE: Duration = Duration::from_secs(30);

/// The instant every test starts at.
fn t0() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).expect("a valid timestamp")
}

/// The instant `seconds` after [`t0`].
fn after(seconds: i64) -> DateTime<Utc> {
    t0() + TimeDelta::seconds(seconds)
}

/// Seconds as a [`Duration`].
const fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// The rooms every read asks about.
fn both_rooms() -> Vec<String> {
    vec![ROOM.to_owned(), OTHER_ROOM.to_owned()]
}

/// The `m.typing` event listing `users`.
fn event(users: &[&str]) -> Value {
    json!({ "type": "m.typing", "content": { "user_ids": users } })
}

/// Marks `user` typing in `room` for `seconds` from `now`, expecting no failure.
async fn start(db: &PgPool, room: &str, user: &str, seconds: u64, now: DateTime<Utc>) -> bool {
    start_typing(db, room, user, secs(seconds), now)
        .await
        .expect("typing starts")
}

/// [`start`], for a first start, which must be a change.
async fn begin(db: &PgPool, room: &str, user: &str, seconds: u64, now: DateTime<Utc>) {
    let changed = start(db, room, user, seconds, now).await;
    assert!(changed, "{user} was not typing in {room}");
}

/// The typing events since `since` as of `now` for both rooms.
async fn read(db: &PgPool, since: u64, now: DateTime<Utc>) -> TypingUpdate {
    typing_since(db, &both_rooms(), since, now)
        .await
        .expect("the read succeeds")
}

/// The current typing position.
async fn position(db: &PgPool) -> u64 {
    read(db, 0, t0()).await.1
}

/// The state with a Matrix notifier, over `db`.
async fn matrix_state(db: &PgPool) -> AppState {
    let state = app_state(db);
    let matrix = MatrixState::load(db, &state.config.matrix, &state.http_client)
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..state
    }
}

#[test]
fn the_timeout_is_raised_to_the_floor_and_capped() {
    assert_eq!(expiry(t0(), secs(10)), after(10), "an ordinary timeout");
    assert_eq!(expiry(t0(), secs(30)), after(30), "the cap itself");
    assert_eq!(expiry(t0(), secs(300)), after(30), "above the cap");
    assert_eq!(expiry(t0(), Duration::ZERO), after(1), "below the floor");
    assert_eq!(
        expiry(t0(), Duration::from_millis(30_001)),
        after(30),
        "just above the cap"
    );
}

#[tokio::test]
async fn the_federation_hook_without_matrix_does_nothing() {
    let state = crate::test_support::lazy_state();
    on_typing_changed(&state, ROOM, ALICE, true).await;
    on_typing_changed(&state, ROOM, ALICE, false).await;
}

#[tokio::test]
async fn a_user_who_starts_typing_is_listed() {
    let db = crate::test_db::test_db().await.expect("test database slot");

    assert!(start(db.pool(), ROOM, ALICE, 10, t0()).await, "a change");

    let (events, new_position) = read(db.pool(), 0, after(1)).await;
    assert_eq!(events, [(ROOM.to_owned(), event(&[ALICE]))], "alice types");
    assert!(new_position > 0, "the position moved off zero");
}

#[tokio::test]
async fn typers_are_listed_in_the_order_they_started() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    begin(db.pool(), ROOM, BOB, 10, t0()).await;
    begin(db.pool(), ROOM, ALICE, 10, after(1)).await;

    let (events, _position) = read(db.pool(), 0, after(2)).await;

    assert_eq!(
        events,
        [(ROOM.to_owned(), event(&[BOB, ALICE]))],
        "bob first"
    );
}

#[tokio::test]
async fn a_user_who_stops_typing_is_dropped_and_the_room_still_reported() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    begin(db.pool(), ROOM, ALICE, 10, t0()).await;
    begin(db.pool(), ROOM, BOB, 10, t0()).await;
    let seen = position(db.pool()).await;

    let stopped = stop_typing(db.pool(), ROOM, ALICE, after(1))
        .await
        .expect("typing stops");

    assert!(stopped, "a change");
    let (events, new_position) = read(db.pool(), seen, after(1)).await;
    assert_eq!(events, [(ROOM.to_owned(), event(&[BOB]))], "only bob types");
    assert!(new_position > seen, "the stop took a new position");

    let stopped_again = stop_typing(db.pool(), ROOM, BOB, after(2)).await;
    assert!(stopped_again.expect("typing stops"), "bob stops too");
    let (quiet, _position) = read(db.pool(), new_position, after(2)).await;
    assert_eq!(quiet, [(ROOM.to_owned(), event(&[]))], "an empty room");
}

#[tokio::test]
async fn stopping_when_not_typing_changes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let before = position(db.pool()).await;

    let changed = stop_typing(db.pool(), ROOM, ALICE, t0()).await;

    assert!(!changed.expect("the statement runs"), "no row, no change");
    assert_eq!(position(db.pool()).await, before, "the position is still");
}

#[tokio::test]
async fn a_timeout_ends_typing_at_read_time_by_the_injected_clock() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    begin(db.pool(), ROOM, ALICE, 10, t0()).await;

    let (live, _live_position) = read(db.pool(), 0, after(9)).await;
    assert_eq!(live, [(ROOM.to_owned(), event(&[ALICE]))], "still typing");

    let (expired, _expired_position) = read(db.pool(), 0, after(10)).await;
    assert_eq!(
        expired,
        [(ROOM.to_owned(), event(&[]))],
        "not typing once the timeout is reached"
    );
}

#[tokio::test]
async fn a_timeout_is_capped_at_thirty_seconds() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    begin(db.pool(), ROOM, ALICE, 3_600, t0()).await;

    let (live, _live_position) = read(db.pool(), 0, after(29)).await;
    assert_eq!(live, [(ROOM.to_owned(), event(&[ALICE]))], "typing at 29 s");
    let (expired, _expired_position) = read(db.pool(), 0, after(30)).await;
    assert_eq!(expired, [(ROOM.to_owned(), event(&[]))], "over at 30 s");
}

#[tokio::test]
async fn refreshing_the_timer_is_not_a_change_but_extends_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    assert!(start(db.pool(), ROOM, ALICE, 10, t0()).await, "first start");
    let seen = position(db.pool()).await;

    let changed = start(db.pool(), ROOM, ALICE, 30, after(8)).await;

    assert!(!changed, "already typing: only the timer moved");
    assert_eq!(position(db.pool()).await, seen, "no new position");
    let (events, _position) = read(db.pool(), 0, after(20)).await;
    assert_eq!(
        events,
        [(ROOM.to_owned(), event(&[ALICE]))],
        "the longer timer is in force"
    );
}

#[tokio::test]
async fn starting_again_after_expiry_is_a_change() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    begin(db.pool(), ROOM, ALICE, 5, t0()).await;
    let seen = position(db.pool()).await;

    let changed = start(db.pool(), ROOM, ALICE, 5, after(60)).await;

    assert!(changed, "the old timeout had run out");
    assert!(position(db.pool()).await > seen, "a new position");
}

#[tokio::test]
async fn the_read_returns_only_changes_after_the_position_in_asked_rooms() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    begin(db.pool(), ROOM, ALICE, 30, t0()).await;
    let seen = position(db.pool()).await;
    begin(db.pool(), OTHER_ROOM, BOB, 30, t0()).await;

    let (events, new_position) = read(db.pool(), seen, after(1)).await;
    assert_eq!(
        events,
        [(OTHER_ROOM.to_owned(), event(&[BOB]))],
        "only the room that changed since"
    );
    assert!(new_position > seen, "the position advanced");

    let (nothing, same) = read(db.pool(), new_position, after(1)).await;
    assert!(nothing.is_empty(), "nothing is new at the current position");
    assert_eq!(same, new_position, "the position stays");

    let (only_first, _position) = typing_since(db.pool(), &[ROOM.to_owned()], 0, after(1))
        .await
        .expect("the read succeeds");
    assert_eq!(
        only_first,
        [(ROOM.to_owned(), event(&[ALICE]))],
        "rooms that were not asked about are left out"
    );
}

#[tokio::test]
async fn the_position_never_goes_below_the_one_given() {
    let db = crate::test_db::test_db().await.expect("test database slot");

    let (events, new_position) = read(db.pool(), 1_000_000, t0()).await;

    assert!(events.is_empty(), "no changes");
    assert_eq!(new_position, 1_000_000, "the given position is kept");
}

#[tokio::test]
async fn the_sync_token_reads_its_typing_position_from_the_table() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let empty = StreamPositions::current(db.pool()).await.expect("reads");
    assert_eq!(empty.typing, 0, "empty table");

    begin(db.pool(), ROOM, ALICE, 10, t0()).await;

    let token = StreamPositions::current(db.pool()).await.expect("reads");
    assert_eq!(token.typing, position(db.pool()).await, "the table's max");
    assert!(token.typing > 0, "past zero");
}

#[tokio::test]
async fn the_sweep_records_timeouts_as_changes_and_names_the_rooms() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    begin(db.pool(), ROOM, ALICE, 10, t0()).await;
    begin(db.pool(), ROOM, BOB, 10, t0()).await;
    begin(db.pool(), OTHER_ROOM, ALICE, 30, t0()).await;
    let seen = position(db.pool()).await;
    let (before, _position) = read(db.pool(), seen, after(11)).await;
    assert!(before.is_empty(), "a timeout alone is not yet a change");

    let swept = sweep(db.pool(), after(11)).await.expect("the sweep runs");

    assert_eq!(swept.rooms, [ROOM.to_owned()], "the room, once");
    assert_eq!(swept.pruned, 0, "nothing old to delete");
    let (events, new_position) = read(db.pool(), seen, after(11)).await;
    assert_eq!(events, [(ROOM.to_owned(), event(&[]))], "the room is quiet");
    assert!(new_position > seen, "the sweep took a new position");

    let again = sweep(db.pool(), after(12)).await.expect("the sweep runs");
    assert_eq!(again, Swept::default(), "a second pass finds nothing");
}

#[tokio::test]
async fn the_sweep_leaves_live_typers_alone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    begin(db.pool(), ROOM, ALICE, 30, t0()).await;
    let seen = position(db.pool()).await;

    let swept = sweep(db.pool(), after(10)).await.expect("the sweep runs");

    assert_eq!(swept, Swept::default(), "nothing expired");
    assert_eq!(position(db.pool()).await, seen, "no new position");
    let (events, _position) = read(db.pool(), 0, after(10)).await;
    assert_eq!(events, [(ROOM.to_owned(), event(&[ALICE]))], "still typing");
}

#[tokio::test]
async fn the_sweep_deletes_change_records_only_after_the_retention() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    begin(db.pool(), ROOM, ALICE, 30, t0()).await;
    let stopped = stop_typing(db.pool(), ROOM, ALICE, t0()).await;
    assert!(stopped.expect("typing stops"), "alice's record is made");
    begin(db.pool(), ROOM, BOB, 30, t0()).await;
    let retention = i64::try_from(TOMBSTONE_RETENTION.as_secs()).expect("fits");

    let early = sweep(db.pool(), after(retention - 1)).await;
    assert_eq!(early.expect("the sweep runs").pruned, 0, "too soon");
    let due = sweep(db.pool(), after(retention)).await;
    assert_eq!(due.expect("the sweep runs").pruned, 1, "alice's record");

    let (events, _position) = read(db.pool(), 0, after(retention)).await;
    assert_eq!(
        events,
        [(ROOM.to_owned(), event(&[]))],
        "bob's row expired, and alice's record is gone"
    );
}

#[test]
fn the_sweep_job_is_scheduled_every_minute_and_registered_by_the_adapter() {
    let scheduled = periodic_jobs()
        .into_iter()
        .find(|job| job.kind == KIND_SWEEP)
        .expect("the sweep is on the periodic schedule");
    assert_eq!(scheduled, sweep_job(), "from the entry here");
    assert_eq!(scheduled.queue, "matrix_background", "on its queue");
    assert_eq!(scheduled.every, secs(60), "every minute");
    assert!(
        Matrix
            .job_handlers()
            .iter()
            .any(|&(kind, _)| kind == KIND_SWEEP),
        "the adapter registers the handler"
    );
}

#[tokio::test]
async fn the_sweep_job_wakes_the_rooms_it_changed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let notifier = state
        .matrix
        .as_deref()
        .expect("the state has Matrix")
        .notifier
        .clone();
    // A timeout in the past by the real clock the job reads.
    begin(
        db.pool(),
        ROOM,
        ALICE,
        1,
        Utc::now() - TimeDelta::seconds(120),
    )
    .await;
    let waiter = tokio::spawn(async move {
        notifier
            .wait_for_change(BOB, &[ROOM.to_owned()], Duration::from_secs(60))
            .await
    });
    tokio::task::yield_now().await;

    let outcome = handle_sweep(state, FIRST_ATTEMPT, json!({})).await;

    assert_eq!(outcome, Ok(()), "the job succeeds");
    let reason = timeout(FAILSAFE, waiter).await.expect("in time");
    assert_eq!(reason.expect("joined"), WakeReason::Woken, "the room woke");
    let (events, _position) = read(db.pool(), 0, Utc::now()).await;
    assert_eq!(
        events,
        [(ROOM.to_owned(), event(&[]))],
        "alice is not typing"
    );
}

#[tokio::test]
async fn the_sweep_job_retries_when_the_database_fails() {
    let state = crate::test_support::broken_state().await;

    let outcome = handle_sweep(state, FIRST_ATTEMPT, json!({})).await;

    assert!(
        matches!(&outcome, Err(JobError::Retry(text)) if text.contains("matrix typing sweep failed")),
        "a database failure is retryable, not {outcome:?}"
    );
}
