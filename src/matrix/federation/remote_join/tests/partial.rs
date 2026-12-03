//! Tests of joins with partial state: the quick join, the resync, the wait and the fan-out.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use serde_json::{Value, json};

use super::{
    join, only_send_join,
    support::{Mock, REMOTE, ROOM, Rig, id_of, rig},
};
use crate::{
    jobs::{AttemptInfo, JobError},
    matrix::{
        events::{
            builder::{BuildRequest, build_event},
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        federation::{
            fetch::encode,
            partial_state::{
                KIND_RESYNC, Resynced, handle_resync, queue_resync, resync_room, wait_for_replay,
                wait_for_resync,
            },
        },
    },
    models::{
        matrix_event, matrix_federation_outbox as outbox, matrix_partial_state, matrix_room_state,
        matrix_state_group::{self, StateAt},
    },
};

/// The first attempt of a job with a budget of three.
const FIRST_ATTEMPT: AttemptInfo = AttemptInfo {
    attempts: 1,
    max_attempts: 3,
};

/// How many members the large room has.
const MEMBERS: usize = 60;

/// A server that is in the room but not among its joined members.
const OTHER: &str = "other.example";

/// Joins the rig's user through a mock that leaves the members out; returns the mock and the join's ID.
async fn partial_join(rig: &Rig) -> (Arc<Mock>, String) {
    let mock = rig.serving(rig.room.partial_answer(&[REMOTE, OTHER])).await;
    let joined = join(rig, &[&mock.destination]).await.expect("the join");
    assert_eq!(joined, ROOM, "the join returns");
    let sent = only_send_join(&mock).body.expect("the join is the body");
    (mock, id_of(&sent))
}

/// The members of the large room.
fn members(rig: &Rig, count: usize) -> Vec<Value> {
    (0..count)
        .map(|index| rig.room.numbered_member(index))
        .collect()
}

/// Makes the mock answer `state_ids` and, for each of `served`, `/event/{id}`.
///
/// The state is the room's, the join and every one of `all`.
pub(super) fn serve_resync(rig: &Rig, mock: &Mock, join_id: &str, all: &[Value], served: &[Value]) {
    let mut pdu_ids: Vec<String> = rig.room.state().iter().map(id_of).collect();
    pdu_ids.push(join_id.to_owned());
    pdu_ids.extend(all.iter().map(id_of));
    let chain: Vec<String> = rig.room.chain().iter().map(id_of).collect();
    mock.answer_path(
        "/state_ids/",
        200,
        json!({"pdu_ids": pdu_ids, "auth_chain_ids": chain}),
    );
    for member in served {
        mock.answer_path(
            &format!("/event/{}", encode(&id_of(member))),
            200,
            json!({"origin": REMOTE, "origin_server_ts": 1, "pdus": [member]}),
        );
    }
}

/// The state keys of the member events in `events`.
fn state_keys(events: &[Value]) -> BTreeSet<String> {
    events
        .iter()
        .filter_map(|event| event["state_key"].as_str().map(str::to_owned))
        .collect()
}

/// Whether the room is partial.
async fn is_partial(rig: &Rig) -> bool {
    matrix_partial_state::is_partial(rig.db.pool(), ROOM)
        .await
        .expect("reads")
}

/// The users with a `join` membership row.
async fn joined(rig: &Rig) -> BTreeSet<String> {
    matrix_room_state::members(rig.db.pool(), ROOM, "join")
        .await
        .expect("reads")
        .into_iter()
        .map(|member| member.user_id)
        .collect()
}

/// Sends a message of the rig's user, as the client send endpoint does; returns its ID.
async fn send_message(rig: &Rig, body: &str) -> String {
    let content = json!({"msgtype": "m.text", "body": body});
    let pdu = build_event(
        &rig.state,
        &SystemEventClock,
        &BuildRequest {
            room_id: ROOM,
            sender: &rig.user(),
            event_type: "m.room.message",
            state_key: None,
            content: &content,
            redacts: None,
        },
    )
    .await
    .expect("the message builds");
    let outcome = persist_event(&rig.state, pdu.version, &pdu, PersistOptions::default())
        .await
        .expect("the message persists");
    assert!(
        matches!(outcome, PersistOutcome::Persisted { .. }),
        "the message was stored by this call"
    );
    pdu.event_id
}

/// The event IDs queued for `destination`.
async fn queued(rig: &Rig, destination: &str) -> Vec<String> {
    outbox::next_batch(rig.db.pool(), destination, 100, 100)
        .await
        .expect("the outbox reads")
        .into_iter()
        .filter_map(|row| row.payload.as_str().map(str::to_owned))
        .collect()
}

/// Checks that the current state and the state after each event of `after` have every member of `all`.
async fn assert_complete_everywhere(rig: &Rig, all: &[Value], after: &[&String]) {
    let wanted = state_keys(all);
    let current: BTreeSet<String> = matrix_room_state::current_state_entries(rig.db.pool(), ROOM)
        .await
        .expect("reads")
        .into_iter()
        .filter(|(kind, _, _)| kind == "m.room.member")
        .map(|(_, state_key, _)| state_key)
        .collect();
    assert!(
        wanted.is_subset(&current),
        "the current state has every member"
    );
    let mut conn = rig.db.pool().acquire().await.expect("a connection");
    for event_id in after {
        let state = matrix_state_group::state_for_event(&mut conn, event_id, StateAt::After)
            .await
            .expect("reads")
            .expect("a state is recorded");
        let keys: BTreeSet<String> = state
            .keys()
            .filter(|(kind, _)| kind.to_string() == "m.room.member")
            .map(|(_, key)| key.clone())
            .collect();
        assert!(
            wanted.is_subset(&keys),
            "the state after {event_id} has every member"
        );
    }
}

#[tokio::test]
async fn a_partial_join_returns_at_once_and_marks_the_room() {
    let rig = rig().await;

    let (mock, join_id) = partial_join(&rig).await;

    assert!(is_partial(&rig).await, "the state is partial");
    let servers: BTreeSet<String> = matrix_partial_state::servers(rig.db.pool(), ROOM)
        .await
        .expect("reads")
        .into_iter()
        .collect();
    assert_eq!(
        servers,
        BTreeSet::from([
            mock.destination.clone(),
            OTHER.to_owned(),
            REMOTE.to_owned()
        ]),
        "the servers of the answer and the resident one"
    );
    assert!(
        mock.seen_with("/state_ids/").is_empty() && mock.seen_with("/event/").is_empty(),
        "nothing else was fetched before the join returned"
    );
    let jobs: Vec<(String, Value)> = sqlx::query_as("SELECT queue, args FROM jobs WHERE kind = $1")
        .bind(KIND_RESYNC)
        .fetch_all(rig.db.pool())
        .await
        .expect("reads");
    assert_eq!(
        jobs,
        vec![(
            "matrix_background".to_owned(),
            json!({"room_id": ROOM, "event_id": join_id})
        )],
        "one resync is queued on matrix_background"
    );
    assert!(
        matrix_room_state::is_joined(rig.db.pool(), ROOM, &rig.user())
            .await
            .expect("reads"),
        "the user is in"
    );
}

#[tokio::test]
async fn a_full_answer_is_not_partial() {
    let rig = rig().await;
    let mock = rig.serving(rig.room.good_answer()).await;

    let _room = join(&rig, &[&mock.destination]).await.expect("the join");

    assert!(!is_partial(&rig).await, "the state is complete");
    let queued_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = $1")
        .bind(KIND_RESYNC)
        .fetch_one(rig.db.pool())
        .await
        .expect("reads");
    assert_eq!(queued_jobs, 0, "no resync");
}

#[tokio::test]
async fn the_resync_completes_a_large_room_and_clears_the_flag() {
    let rig = rig().await;
    let all = members(&rig, MEMBERS);
    let (mock, join_id) = partial_join(&rig).await;
    let before = joined(&rig).await;
    assert_eq!(
        before.len(),
        2,
        "alice and the user: the members are missing"
    );
    let during = send_message(&rig, "while partial").await;
    serve_resync(&rig, &mock, &join_id, &all, &all);

    let resynced = resync_room(&rig.state, ROOM, &join_id)
        .await
        .expect("the resync completes");

    assert_eq!(
        resynced,
        Resynced::Completed {
            fetched: MEMBERS,
            reprocessed: 0
        },
        "every member was fetched"
    );
    assert!(!is_partial(&rig).await, "the flag is clear");
    assert!(
        matrix_partial_state::servers(rig.db.pool(), ROOM)
            .await
            .expect("reads")
            .is_empty(),
        "the servers are forgotten"
    );
    assert_eq!(
        mock.seen_with("/event/").len(),
        MEMBERS,
        "each member was fetched once"
    );
    assert_eq!(joined(&rig).await.len(), MEMBERS + 2, "all are members");
    assert_complete_everywhere(&rig, &all, &[&join_id, &during]).await;
    let stored = matrix_event::get(rig.db.pool(), &id_of(&all[0]))
        .await
        .expect("reads")
        .expect("stored");
    assert!(stored.outlier, "a fetched member is an outlier");
    assert_eq!(stored.rejected_reason, None, "and accepted");
}

#[tokio::test]
async fn a_failed_resync_keeps_the_room_partial_and_the_retry_fetches_the_rest() {
    let rig = rig().await;
    let all = members(&rig, 3);
    let (mock, join_id) = partial_join(&rig).await;
    serve_resync(&rig, &mock, &join_id, &all, &all[..2]);
    let args = json!({"room_id": ROOM, "event_id": join_id});

    let failed = handle_resync(rig.state.clone(), FIRST_ATTEMPT, args.clone()).await;

    assert!(
        matches!(failed, Err(JobError::Retry(_))),
        "the job retries: {failed:?}"
    );
    assert!(is_partial(&rig).await, "still partial");
    for member in &all[..2] {
        assert!(
            matrix_event::get(rig.db.pool(), &id_of(member))
                .await
                .expect("reads")
                .is_some(),
            "what was fetched is kept"
        );
    }
    serve_resync(&rig, &mock, &join_id, &all, &all[2..]);

    let retried = handle_resync(rig.state.clone(), FIRST_ATTEMPT, args).await;

    assert_eq!(retried, Ok(()), "the retry completes");
    assert!(!is_partial(&rig).await, "complete");
    assert_eq!(
        joined(&rig).await.len(),
        5,
        "alice, the user and three more"
    );
}

#[tokio::test]
async fn resyncing_a_complete_room_changes_nothing() {
    let rig = rig().await;
    let mock = rig.serving(rig.room.good_answer()).await;
    let _room = join(&rig, &[&mock.destination]).await.expect("the join");
    let join_id = id_of(&only_send_join(&mock).body.expect("the join"));

    let resynced = resync_room(&rig.state, ROOM, &join_id).await.expect("runs");

    assert_eq!(resynced, Resynced::NotPartial, "nothing to do");
    assert!(
        mock.seen_with("/state_ids/").is_empty(),
        "no server was asked"
    );
}

#[tokio::test]
async fn a_resync_is_queued_once_per_room() {
    let rig = rig().await;
    let (_mock, join_id) = partial_join(&rig).await;

    queue_resync(&rig.state, ROOM, &join_id)
        .await
        .expect("queues");

    let queued_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = $1")
        .bind(KIND_RESYNC)
        .fetch_one(rig.db.pool())
        .await
        .expect("reads");
    assert_eq!(queued_jobs, 1, "the second is the same job");
}

#[tokio::test]
async fn a_waiter_gives_up_at_its_limit_and_stops_when_the_resync_ends() {
    let rig = rig().await;
    let all = members(&rig, 2);
    let (mock, join_id) = partial_join(&rig).await;
    serve_resync(&rig, &mock, &join_id, &all, &all);

    let user = rig.user();
    let gave_up = wait_for_resync(&rig.state, &user, ROOM, Duration::ZERO).await;
    let (waited, resynced) = tokio::join!(
        wait_for_resync(&rig.state, &user, ROOM, Duration::from_secs(30)),
        resync_room(&rig.state, ROOM, &join_id)
    );

    assert!(!gave_up, "no time to wait: the state is still partial");
    assert!(resynced.is_ok(), "the resync ran");
    assert!(waited, "the waiter saw the state complete");
    assert!(
        wait_for_resync(&rig.state, &user, ROOM, Duration::from_secs(30)).await,
        "a complete room needs no wait"
    );
}

#[tokio::test]
async fn fan_out_goes_to_the_servers_in_the_room_while_partial_and_only_the_joined_after() {
    let rig = rig().await;
    let all = members(&rig, 2);
    let (mock, join_id) = partial_join(&rig).await;

    let during = send_message(&rig, "while partial").await;

    let for_other = queued(&rig, OTHER).await;
    assert!(
        !for_other.contains(&join_id),
        "the resident server sends our join, not us: it did not reach {OTHER}"
    );
    assert!(for_other.contains(&during), "the message reached {OTHER}");
    assert!(
        queued(&rig, REMOTE).await.contains(&during),
        "and the joined server"
    );
    serve_resync(&rig, &mock, &join_id, &all, &all);
    let finished = resync_room(&rig.state, ROOM, &join_id)
        .await
        .expect("the resync completes");
    assert!(
        matches!(finished, Resynced::Completed { .. }),
        "the resync ran"
    );

    let after = send_message(&rig, "after the resync").await;

    assert!(
        !queued(&rig, OTHER).await.contains(&after),
        "{OTHER} has no member, so it is not sent to once the state is complete"
    );
    assert!(
        queued(&rig, REMOTE).await.contains(&after),
        "a joined server still is"
    );
}

#[tokio::test]
async fn a_replay_waiter_also_waits_for_the_held_back_events() {
    let rig = rig().await;
    let (_mock, _join_id) = partial_join(&rig).await;
    let user = rig.user();
    let held = json!({"type": "m.room.power_levels"});
    matrix_partial_state::queue_pdu(rig.db.pool(), ROOM, REMOTE, &held)
        .await
        .expect("holds the event back");
    let mut conn = rig.db.pool().acquire().await.expect("a connection");
    matrix_partial_state::finish(&mut conn, ROOM)
        .await
        .expect("the flag clears");
    drop(conn);

    let resync_done = wait_for_resync(&rig.state, &user, ROOM, Duration::from_secs(30)).await;
    let replay_early = wait_for_replay(&rig.state, &user, ROOM, Duration::ZERO).await;
    let id = matrix_partial_state::pending(rig.db.pool(), ROOM)
        .await
        .expect("reads")
        .first()
        .map(|item| item.id)
        .expect("the event is held");
    matrix_partial_state::forget_pending(rig.db.pool(), id)
        .await
        .expect("forgets");
    let replay_done = wait_for_replay(&rig.state, &user, ROOM, Duration::from_secs(30)).await;

    assert!(resync_done, "the state is complete");
    assert!(!replay_early, "an event is still held back");
    assert!(replay_done, "nothing is held back any more");
}
