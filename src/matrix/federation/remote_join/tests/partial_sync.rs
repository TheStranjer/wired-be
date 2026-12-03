//! Tests of `/sync` around a partial join: the room is sent again once its state completes.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::time::timeout;
use uuid::Uuid;

use super::{
    join, only_send_join,
    partial::serve_resync,
    support::{FakeRoom, Mock, REMOTE, ROOM, Rig, id_of, rig},
};
use crate::{
    matrix::{
        ephemeral::presence::PresenceState,
        events::render::Requester,
        federation::partial_state::{Resynced, resync_room},
        filter::Filter,
        sync::{
            long_poll::{Waiter, compute},
            notifier::WakeReason,
            request::SyncParams,
            response::SyncResponse,
            token::StreamToken,
        },
    },
    models::matrix_account,
    test_fixtures::local_user,
};

/// The longest a woken wait takes: a failsafe, never a delay.
const FAILSAFE: Duration = Duration::from_secs(10);

/// Gives the rig's user an account; returns its ID.
async fn account(rig: &Rig) -> Uuid {
    let user = local_user(rig.db.pool(), "bob").await;
    let wrote = matrix_account::insert_new(rig.db.pool(), user.id, "bob")
        .await
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
    user.id
}

/// One computation of the rig user's sync from `since`.
async fn sync(rig: &Rig, user: Uuid, since: Option<StreamToken>) -> SyncResponse {
    let user_id = rig.user();
    let requester = Requester {
        user_id: &user_id,
        device_id: "DEVICE1",
    };
    let params = SyncParams {
        since,
        timeout: Duration::ZERO,
        filter: Filter::default(),
        full_state: false,
        set_presence: PresenceState::Online,
    };
    compute(&rig.state, user, requester, &params)
        .await
        .expect("the sync computes")
}

/// Joins with a partial state that lacks every other member, the founder too.
///
/// The founder's join is still in the auth chain, so it is stored before the
/// join. Returns the mock and the join's ID.
async fn lone_join(rig: &Rig) -> (Arc<Mock>, String) {
    let room: &FakeRoom = &rig.room;
    let mut answer = room.partial_answer(&[REMOTE]);
    answer["state"] = json!([room.create, room.levels, room.rules]);
    let mock = rig.serving(answer).await;
    let _joined = join(rig, &[&mock.destination]).await.expect("the join");
    let sent = only_send_join(&mock).body.expect("the join is the body");
    (mock, id_of(&sent))
}

/// The `rooms.join` entry of the room.
fn entry(response: &SyncResponse) -> &Value {
    response.joined_rooms.get(ROOM).expect("the room is sent")
}

/// The IDs of the events in the `section` of the room's entry.
fn event_ids(response: &SyncResponse, section: &str) -> BTreeSet<String> {
    entry(response)[section]["events"]
        .as_array()
        .expect("a list of events")
        .iter()
        .filter_map(|event| event["event_id"].as_str().map(str::to_owned))
        .collect()
}

/// Checks that `response` has the completed room whole, with the founder and `member`.
fn assert_sent_whole(rig: &Rig, response: &SyncResponse, member: &Value, join_id: &str) {
    assert_eq!(
        entry(response)["summary"]["m.joined_member_count"],
        json!(3),
        "the joiner and two more"
    );
    let state = event_ids(response, "state");
    for event in [&rig.room.founder, member, &rig.room.create] {
        assert!(state.contains(&id_of(event)), "{event} is in the state");
    }
    assert_eq!(
        entry(response)["timeline"]["limited"],
        json!(true),
        "limited, as a newly joined room"
    );
    assert!(
        event_ids(response, "timeline").contains(join_id),
        "the timeline starts over"
    );
}

/// Joins with a partial state between two syncs; returns the mock, the join's ID and the position.
///
/// Checks that the first sync shows one member and that the next one, with
/// no event in between, does not send the room.
async fn join_then_idle(rig: &Rig, user: Uuid) -> (Arc<Mock>, String, StreamToken) {
    let start = sync(rig, user, None).await.next_batch;
    let (mock, join_id) = lone_join(rig).await;

    let joined = sync(rig, user, Some(start)).await;

    assert_eq!(
        entry(&joined)["summary"]["m.joined_member_count"],
        json!(1),
        "only the joiner is known"
    );

    let idle = sync(rig, user, Some(joined.next_batch)).await;

    assert!(
        !idle.joined_rooms.contains_key(ROOM),
        "no event and no completion: nothing to send"
    );
    (mock, join_id, idle.next_batch)
}

#[tokio::test]
async fn the_completed_room_is_sent_whole_once_and_wakes_the_wait() {
    let rig = rig().await;
    let user = account(&rig).await;
    let (mock, join_id, since) = join_then_idle(&rig, user).await;
    let member = rig.room.numbered_member(0);
    let all = std::slice::from_ref(&member);
    serve_resync(&rig, &mock, &join_id, all, all);
    let user_id = rig.user();
    let rooms = vec![ROOM.to_owned()];
    let waiter = Waiter::register(&rig.matrix().notifier, &user_id, &rooms, FAILSAFE);

    let resynced = resync_room(&rig.state, ROOM, &join_id)
        .await
        .expect("the resync completes");

    assert_eq!(
        resynced,
        Resynced::Completed {
            fetched: 1,
            reprocessed: 0
        },
        "the founder was stored already"
    );
    let reason = timeout(FAILSAFE, waiter.wake())
        .await
        .expect("the wait ends");
    assert_eq!(reason, WakeReason::Woken, "the completion wakes the sync");

    let whole = sync(&rig, user, Some(since)).await;

    assert_sent_whole(&rig, &whole, &member, &join_id);

    let later = sync(&rig, user, Some(whole.next_batch)).await;

    assert!(
        !later.joined_rooms.contains_key(ROOM),
        "the room is sent again only once"
    );
}

#[tokio::test]
async fn a_completion_that_stores_no_event_still_sends_the_room() {
    let rig = rig().await;
    let user = account(&rig).await;
    let (mock, join_id) = lone_join(&rig).await;
    serve_resync(&rig, &mock, &join_id, &[], &[]);
    let joined = sync(&rig, user, None).await;

    let resynced = resync_room(&rig.state, ROOM, &join_id)
        .await
        .expect("the resync completes");

    assert_eq!(
        resynced,
        Resynced::Completed {
            fetched: 0,
            reprocessed: 0
        },
        "every event was stored by the join"
    );
    let whole = sync(&rig, user, Some(joined.next_batch)).await;
    assert_eq!(
        entry(&whole)["summary"]["m.joined_member_count"],
        json!(2),
        "the founder is counted"
    );
    assert!(
        event_ids(&whole, "state").contains(&id_of(&rig.room.founder)),
        "though the founder's join is older than the client's position"
    );
}
