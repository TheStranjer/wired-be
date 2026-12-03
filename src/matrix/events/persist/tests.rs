//! Tests of [`persist_event`] over rooms built with the event builder.

use std::{sync::Arc, time::Duration};

use futures::future::{BoxFuture, ready};
use serde_json::json;
use tokio::sync::Semaphore;

use super::*;
use crate::{
    config::{Config, MatrixSigningKey},
    matrix::{
        events::{
            builder::{BuildRequest, build_create_event, build_event},
            clock::FixedEventClock,
        },
        federation::{
            backfill::Backfills,
            client::FederationClient,
            keyring::{KeyRing, KeyTransport, TransportError},
            transactions::FederationHandlers,
        },
        signing_key::ServerSigningKey,
        sync::notifier::{MatrixNotifier, WakeReason},
    },
    models::{
        matrix_federation_outbox as outbox,
        matrix_state_group::{self, StateAt},
    },
};

mod devices;
mod dispatch;
mod logs;
mod redactions;
mod relations;

/// The server name the tests sign as.
const SERVER: &str = "example.test";
/// The room creator, with power level 100.
const ALICE: &str = "@alice:example.test";
/// A second local user.
const BOB: &str = "@bob:example.test";
/// A local user who never joins.
const CAROL: &str = "@carol:example.test";
/// The instant every built event is stamped with.
const NOW: i64 = 1_700_000_000_123;
/// The fixed clock the tests build with.
const CLOCK: FixedEventClock = FixedEventClock(NOW);
/// The real-time ceiling on a wait for a wakeup: a failsafe, never a delay.
const FAILSAFE: Duration = Duration::from_secs(30);

/// The server key every test signs with.
fn key() -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_Prst".to_owned(),
        seed: [9_u8; 32],
    };
    ServerSigningKey::from_seed(SERVER, &seed).expect("the seed makes a key")
}

/// A key transport that never reaches another server.
#[derive(Debug)]
struct NoTransport;

impl KeyTransport for NoTransport {
    fn fetch_server_keys<'a>(
        &'a self,
        _server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(ready(Err(TransportError("offline".to_owned()))))
    }

    fn query_notary<'a>(
        &'a self,
        _notary: &'a str,
        _origin: &'a str,
        _key_id: &'a str,
        _minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(ready(Err(TransportError("offline".to_owned()))))
    }
}

/// An app state over `pool` with Matrix enabled.
fn app(pool: &PgPool) -> AppState {
    app_with(pool, Config::for_tests())
}

/// An app state over `pool` with Matrix enabled, configured by `config`.
fn app_with(pool: &PgPool, config: Config) -> AppState {
    let signing_key = Arc::new(key());
    let federation = FederationClient::for_tests(pool, Arc::clone(&signing_key), &config.matrix);
    AppState {
        matrix: Some(Arc::new(MatrixState {
            signing_key,
            federation,
            notifier: MatrixNotifier::new(pool),
            key_ring: KeyRing::new(pool.clone(), Arc::new(NoTransport), Vec::new()),
            state_res_permits: Semaphore::new(2),
            federation_permits: Semaphore::new(1),
            inbound: FederationHandlers::default(),
            acls: crate::matrix::federation::acl::ServerAcls::default(),
            backfills: Backfills::new(1),
            app_services: crate::matrix::appservice::AppServiceRegistry::default(),
        })),
        ..AppState::for_tests(pool.clone(), config)
    }
}

/// Persists `pdu` as a regular event and returns what happened.
async fn persist(state: &AppState, pdu: &Pdu) -> PersistOutcome {
    persist_with(state, pdu, PersistOptions::default()).await
}

/// Persists `pdu` with `opts` and returns what happened.
async fn persist_with(state: &AppState, pdu: &Pdu, opts: PersistOptions) -> PersistOutcome {
    persist_event(state, SupportedRoomVersion::V11, pdu, opts)
        .await
        .expect("the event persists")
}

/// The stream position and verdict of an outcome that stored the event.
fn stored(outcome: PersistOutcome) -> (i64, Verdict) {
    let PersistOutcome::Persisted {
        stream_ordering,
        verdict,
        ..
    } = outcome
    else {
        panic!("the event was already known");
    };
    (stream_ordering, verdict)
}

/// A room with its create event, the creator's join, power levels and join rules persisted.
struct Room {
    /// The application state over the test database.
    state: AppState,
    /// The room ID.
    id: String,
    /// The creator's join event.
    alice_join: String,
}

impl Room {
    /// Builds and persists the room's first four events.
    async fn new(pool: &PgPool) -> Self {
        Self::on(app(pool)).await
    }

    /// Builds and persists the room's first four events on `state`.
    async fn on(state: AppState) -> Self {
        let create =
            build_create_event(&key(), &CLOCK, SupportedRoomVersion::V11, ALICE, &json!({}))
                .expect("the create event builds");
        let mut room = Self {
            id: create.room_id.clone(),
            alice_join: String::new(),
            state,
        };
        room.accept(&create).await;
        let join = room
            .send(
                ALICE,
                "m.room.member",
                Some(ALICE),
                &json!({"membership": "join"}),
            )
            .await;
        room.accept(&join).await;
        room.alice_join = join.event_id;
        let power = room
            .send(
                ALICE,
                "m.room.power_levels",
                Some(""),
                &json!({"users": {ALICE: 100}}),
            )
            .await;
        room.accept(&power).await;
        let rules = room
            .send(
                ALICE,
                "m.room.join_rules",
                Some(""),
                &json!({"join_rule": "public"}),
            )
            .await;
        room.accept(&rules).await;
        room
    }

    /// Builds an event the way the server sends one: prevs and auth events from the room.
    async fn send(
        &self,
        sender: &str,
        kind: &str,
        state_key: Option<&str>,
        content: &Value,
    ) -> Pdu {
        build_event(
            &self.state,
            &CLOCK,
            &BuildRequest {
                room_id: &self.id,
                sender,
                event_type: kind,
                state_key,
                content,
                redacts: None,
            },
        )
        .await
        .expect("the event builds")
    }

    /// A plain message by `sender`.
    async fn message(&self, sender: &str, body: &str) -> Pdu {
        self.send(sender, "m.room.message", None, &json!({"body": body}))
            .await
    }

    /// Persists `pdu` and checks it was accepted; returns its stream position.
    async fn accept_at(&self, pdu: &Pdu) -> i64 {
        let (stream_ordering, verdict) = stored(persist(&self.state, pdu).await);
        assert_eq!(verdict, Verdict::Accepted, "{} is accepted", pdu.event_id);
        stream_ordering
    }

    /// Persists `pdu` and checks it was accepted.
    async fn accept(&self, pdu: &Pdu) {
        let _position = self.accept_at(pdu).await;
    }

    /// Makes `BOB` join the room.
    async fn bob_joins(&self) {
        let join = self
            .send(
                BOB,
                "m.room.member",
                Some(BOB),
                &json!({"membership": "join"}),
            )
            .await;
        self.accept(&join).await;
    }

    /// Makes the remote user `user` join the room, as if their server sent it.
    async fn remote_joins(&self, user: &str) {
        let join = self
            .send(
                user,
                "m.room.member",
                Some(user),
                &json!({"membership": "join"}),
            )
            .await;
        self.accept(&join).await;
    }

    /// The event IDs queued for `destination`, oldest first.
    async fn queued(&self, destination: &str) -> Vec<String> {
        outbox::next_batch(&self.state.db, destination, 100, 100)
            .await
            .expect("the outbox reads")
            .into_iter()
            .filter_map(|row| row.payload.as_str().map(str::to_owned))
            .collect()
    }

    /// The room's forward extremities, sorted bytewise (the database sorts by collation).
    async fn extremities(&self) -> Vec<String> {
        let mut ids = matrix_event::forward_extremities(&self.state.db, &self.id)
            .await
            .expect("the extremities read");
        ids.sort();
        ids
    }

    /// The ID of the event in a slot of the room's current state.
    async fn current(&self, kind: &str, state_key: &str) -> Option<String> {
        matrix_room_state::current_state_event(&self.state.db, &self.id, kind, state_key)
            .await
            .expect("the current state reads")
            .map(|event| event.event_id)
    }

    /// The stored row of `pdu`.
    async fn row(&self, pdu: &Pdu) -> matrix_event::MatrixEvent {
        matrix_event::get(&self.state.db, &pdu.event_id)
            .await
            .expect("the event reads")
            .expect("the event is stored")
    }

    /// The state after `pdu`, or `None` when none is recorded.
    async fn state_after(&self, pdu: &Pdu) -> Option<StateMap> {
        let mut conn = self.state.db.acquire().await.expect("a connection");
        matrix_state_group::state_for_event(&mut conn, &pdu.event_id, StateAt::After)
            .await
            .expect("the state reads")
    }
}

/// The IDs of `pdus`, sorted.
fn sorted_ids(pdus: &[&Pdu]) -> Vec<String> {
    let mut ids: Vec<String> = pdus.iter().map(|pdu| pdu.event_id.clone()).collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn a_create_join_and_message_chain_is_persisted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, "hello").await;
    let (stream_ordering, verdict) = stored(persist(&room.state, &message).await);
    assert_eq!(verdict, Verdict::Accepted, "the message passes every check");
    let row = room.row(&message).await;
    assert_eq!(
        row.stream_ordering, stream_ordering,
        "the position returned"
    );
    assert_eq!(row.topological_ordering, message.depth, "the depth");
    assert!(
        !row.outlier && !row.soft_failed && row.rejected_reason.is_none(),
        "a regular event"
    );
    assert_eq!(
        room.extremities().await,
        vec![message.event_id.clone()],
        "the message is the one extremity"
    );
    assert_eq!(
        room.current("m.room.member", ALICE).await.as_deref(),
        Some(room.alice_join.as_str()),
        "the creator's join is in the current state"
    );
    assert!(
        room.current("m.room.create", "").await.is_some(),
        "the create event is in the current state"
    );
    assert!(
        matrix_room_state::is_joined(db.pool(), &room.id, ALICE)
            .await
            .expect("membership reads"),
        "the creator is joined"
    );
    let after = room.state_after(&message).await.expect("a state after");
    assert_eq!(after.len(), 4, "create, join, power levels, join rules");
}

#[tokio::test]
async fn the_stream_positions_grow_along_the_chain() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let first = room.message(ALICE, "one").await;
    let first_position = room.accept_at(&first).await;
    let second = room.message(ALICE, "two").await;
    let second_position = room.accept_at(&second).await;
    assert!(first_position > 0, "a live position is positive");
    assert!(second_position > first_position, "later events sort later");
    assert_eq!(second.prev_events, vec![first.event_id], "a chain");
}

#[tokio::test]
async fn a_rejected_event_is_stored_but_not_in_the_current_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let before = room.extremities().await;
    let topic = room
        .send(BOB, "m.room.topic", Some(""), &json!({"topic": "bob's"}))
        .await;
    let (_position, verdict) = stored(persist(&room.state, &topic).await);
    assert!(
        matches!(verdict, Verdict::Rejected { .. }),
        "Bob never joined: {verdict:?}"
    );
    let row = room.row(&topic).await;
    assert!(row.rejected_reason.is_some(), "the reason is stored");
    assert!(!row.soft_failed, "rejected, not soft-failed");
    assert_eq!(room.current("m.room.topic", "").await, None, "no topic");
    assert_eq!(room.extremities().await, before, "not an extremity");
    let after = room.state_after(&topic).await.expect("a state after");
    assert!(
        after.values().all(|id| id.as_str() != topic.event_id),
        "the rejected event is not part of the state after it"
    );
}

#[tokio::test]
async fn a_soft_failed_event_does_not_become_an_extremity() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.bob_joins().await;
    let message = room.message(BOB, "before the ban").await;
    let ban = room
        .send(
            ALICE,
            "m.room.member",
            Some(BOB),
            &json!({"membership": "ban"}),
        )
        .await;
    room.accept(&ban).await;
    let (_position, verdict) = stored(persist(&room.state, &message).await);
    assert!(
        matches!(verdict, Verdict::SoftFailed { .. }),
        "Bob is banned now: {verdict:?}"
    );
    let row = room.row(&message).await;
    assert!(row.soft_failed, "the flag is stored");
    assert!(row.rejected_reason.is_none(), "soft-failed, not rejected");
    assert_eq!(
        room.extremities().await,
        vec![ban.event_id],
        "the ban stays the one extremity"
    );
}

#[tokio::test]
async fn two_forks_merge_and_the_current_state_is_resolved() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let left = room
        .send(ALICE, "m.room.topic", Some(""), &json!({"topic": "left"}))
        .await;
    let right = room
        .send(ALICE, "m.room.topic", Some(""), &json!({"topic": "right"}))
        .await;
    room.accept(&left).await;
    assert_eq!(
        room.current("m.room.topic", "").await.as_deref(),
        Some(left.event_id.as_str()),
        "alone, the first topic is current"
    );
    room.accept(&right).await;
    assert_eq!(
        room.extremities().await,
        sorted_ids(&[&left, &right]),
        "both forks are extremities"
    );
    let winner = room
        .current("m.room.topic", "")
        .await
        .expect("a topic is current");
    assert!(
        winner == left.event_id || winner == right.event_id,
        "the resolution picks one of the forks"
    );
    assert!(
        !room.row(&right).await.outlier,
        "the staged event is promoted"
    );
    let merge = room.message(ALICE, "merged").await;
    let mut prevs = merge.prev_events.clone();
    prevs.sort();
    assert_eq!(
        prevs,
        sorted_ids(&[&left, &right]),
        "the merge names both forks as prevs"
    );
    room.accept(&merge).await;
    assert_eq!(
        room.extremities().await,
        vec![merge.event_id.clone()],
        "the merge is the one extremity"
    );
    assert_eq!(
        room.current("m.room.topic", "").await,
        Some(winner.clone()),
        "the resolved topic stays"
    );
    let after = room.state_after(&merge).await.expect("a state after");
    assert_eq!(
        after
            .get(&(StateEventType::RoomTopic, String::new()))
            .map(|id| id.as_str().to_owned()),
        Some(winner),
        "the merge's state holds the resolution"
    );
}

#[tokio::test]
async fn forked_messages_keep_the_current_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let one = room.message(ALICE, "one").await;
    let two = room.message(ALICE, "two").await;
    room.accept(&one).await;
    room.accept(&two).await;
    assert_eq!(
        room.extremities().await,
        sorted_ids(&[&one, &two]),
        "two forks"
    );
    assert!(
        room.current("m.room.join_rules", "").await.is_some(),
        "the current state is intact"
    );
    let after_one = room.state_after(&one).await.expect("a state after");
    let after_two = room.state_after(&two).await.expect("a state after");
    assert_eq!(after_one, after_two, "messages do not change the state");
}

#[tokio::test]
async fn persisting_an_event_twice_is_a_no_op() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, "once").await;
    let position = room.accept_at(&message).await;
    let again = persist(&room.state, &message).await;
    assert_eq!(again, PersistOutcome::AlreadyKnown, "known");
    assert_eq!(
        room.row(&message).await.stream_ordering,
        position,
        "the position is unchanged"
    );
    assert_eq!(
        room.extremities().await,
        vec![message.event_id.clone()],
        "the extremities are untouched"
    );
}

#[tokio::test]
async fn two_concurrent_persists_of_one_event_store_it_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, "raced").await;
    let (first, second) = tokio::join!(
        persist(&room.state, &message),
        persist(&room.state, &message)
    );
    let persisted = [&first, &second]
        .into_iter()
        .filter(|outcome| matches!(outcome, PersistOutcome::Persisted { .. }))
        .count();
    assert_eq!(persisted, 1, "exactly one persists: {first:?} {second:?}");
    assert!(
        [first, second].contains(&PersistOutcome::AlreadyKnown),
        "the other finds it known"
    );
}

#[tokio::test]
async fn concurrent_persists_in_one_room_are_serialised() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let left = room.message(ALICE, "left").await;
    let right = room.message(ALICE, "right").await;
    let (first, second) = tokio::join!(persist(&room.state, &left), persist(&room.state, &right));
    let (first_position, first_verdict) = stored(first);
    let (second_position, second_verdict) = stored(second);
    assert_eq!(first_verdict, Verdict::Accepted, "the first is accepted");
    assert_eq!(second_verdict, Verdict::Accepted, "the second is accepted");
    assert_ne!(first_position, second_position, "distinct positions");
    assert_eq!(
        room.extremities().await,
        sorted_ids(&[&left, &right]),
        "neither write overwrote the other's extremity"
    );
}

#[tokio::test]
async fn a_backfilled_event_does_not_touch_the_current_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let before = room.extremities().await;
    let topic = room
        .send(ALICE, "m.room.topic", Some(""), &json!({"topic": "old"}))
        .await;
    let opts = PersistOptions {
        backfilled: true,
        ..PersistOptions::default()
    };
    let (position, verdict) = stored(persist_with(&room.state, &topic, opts).await);
    assert_eq!(verdict, Verdict::Accepted, "backfilled events are checked");
    assert!(
        position < 0,
        "a backfilled position is negative: {position}"
    );
    let second = room
        .send(ALICE, "m.room.topic", Some(""), &json!({"topic": "older"}))
        .await;
    let (lower, _verdict) = stored(persist_with(&room.state, &second, opts).await);
    assert!(
        lower < position,
        "each backfilled event sorts before the last"
    );
    assert_eq!(room.current("m.room.topic", "").await, None, "no topic");
    assert_eq!(room.extremities().await, before, "no new extremity");
    assert!(
        room.state_after(&topic).await.is_some(),
        "the state at the event is recorded"
    );
}

#[tokio::test]
async fn an_outlier_is_stored_apart_and_promoted_in_place() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let before = room.extremities().await;
    let message = room.message(ALICE, "held").await;
    let outlier = PersistOptions {
        outlier: true,
        ..PersistOptions::default()
    };
    let (position, verdict) = stored(persist_with(&room.state, &message, outlier).await);
    assert_eq!(
        verdict,
        Verdict::Accepted,
        "checked against its auth events"
    );
    assert!(room.row(&message).await.outlier, "stored as an outlier");
    assert!(room.state_after(&message).await.is_none(), "no state");
    assert_eq!(room.extremities().await, before, "no extremity");
    assert_eq!(
        persist_with(&room.state, &message, outlier).await,
        PersistOutcome::AlreadyKnown,
        "an outlier again is known"
    );
    let (promoted, _verdict) = stored(persist(&room.state, &message).await);
    assert_eq!(promoted, position, "the position is kept");
    assert!(!room.row(&message).await.outlier, "no longer an outlier");
    assert_eq!(
        room.extremities().await,
        vec![message.event_id.clone()],
        "now it is the extremity"
    );
}

#[tokio::test]
async fn an_outlier_from_a_non_member_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(CAROL, "not a member").await;
    let outlier = PersistOptions {
        outlier: true,
        ..PersistOptions::default()
    };
    let (_position, verdict) = stored(persist_with(&room.state, &message, outlier).await);
    assert!(
        matches!(verdict, Verdict::Rejected { .. }),
        "Carol is not joined: {verdict:?}"
    );
    let row = room.row(&message).await;
    assert!(row.outlier, "still an outlier");
    assert!(row.rejected_reason.is_some(), "the reason is stored");
}

#[tokio::test]
async fn an_event_with_an_unknown_prev_is_a_conflict() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let mut message = room.message(ALICE, "orphan").await;
    message.prev_events = vec!["$unknown".to_owned()];
    let result = persist_event(
        &room.state,
        SupportedRoomVersion::V11,
        &message,
        PersistOptions::default(),
    )
    .await;
    assert!(
        matches!(result, Err(AppError::Conflict(_))),
        "the caller may fetch the prev and retry: {result:?}"
    );
    assert!(
        matrix_event::get(&room.state.db, &message.event_id)
            .await
            .expect("the event reads")
            .is_none(),
        "nothing is stored"
    );
}

#[tokio::test]
async fn persisting_without_matrix_is_an_internal_error() {
    let state = AppState::lazy_for_tests(Config::for_tests());
    let create = build_create_event(&key(), &CLOCK, SupportedRoomVersion::V11, ALICE, &json!({}))
        .expect("the create event builds");
    let result = persist_event(
        &state,
        SupportedRoomVersion::V11,
        &create,
        PersistOptions::default(),
    )
    .await;
    assert!(matches!(result, Err(AppError::Internal(_))), "{result:?}");
}

#[tokio::test]
async fn a_persisted_message_wakes_the_rooms_local_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, "wake up").await;
    let notifier = &room.state.matrix.as_ref().expect("matrix").notifier;
    let (woken, outcome) = tokio::join!(
        notifier.wait_for_change(ALICE, &[], FAILSAFE),
        persist(&room.state, &message)
    );
    let (_position, verdict) = stored(outcome);
    assert_eq!(verdict, Verdict::Accepted, "the message is accepted");
    assert_eq!(woken, WakeReason::Woken, "the member was woken");
}

#[tokio::test]
async fn an_invite_wakes_its_target() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let invite = room
        .send(
            ALICE,
            "m.room.member",
            Some(CAROL),
            &json!({"membership": "invite"}),
        )
        .await;
    let notifier = &room.state.matrix.as_ref().expect("matrix").notifier;
    let (woken, outcome) = tokio::join!(
        notifier.wait_for_change(CAROL, &[], FAILSAFE),
        persist(&room.state, &invite)
    );
    let (_position, verdict) = stored(outcome);
    assert_eq!(verdict, Verdict::Accepted, "the invite is accepted");
    assert_eq!(woken, WakeReason::Woken, "the invited user was woken");
}

#[test]
fn only_users_of_this_server_are_local() {
    assert!(is_local(ALICE, SERVER), "a local user");
    assert!(!is_local("@alice:other.test", SERVER), "a remote user");
    assert!(!is_local("alice", SERVER), "not a user ID");
}

/// The first remote user.
const REMOTE_A: &str = "@ann:a.test";
/// A second user of the first remote server.
const REMOTE_A2: &str = "@amy:a.test";
/// A user of the second remote server.
const REMOTE_B: &str = "@ben:b.test";

#[tokio::test]
async fn a_message_is_queued_for_each_remote_server_but_not_for_ours() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.bob_joins().await;
    room.remote_joins(REMOTE_A).await;
    room.remote_joins(REMOTE_A2).await;
    room.remote_joins(REMOTE_B).await;
    assert!(
        room.queued("a.test").await.is_empty() && room.queued("b.test").await.is_empty(),
        "events of remote users and the setup are not sent"
    );
    let message = room.message(ALICE, "hello").await;
    room.accept(&message).await;
    let expected = vec![message.event_id.clone()];
    assert_eq!(room.queued("a.test").await, expected, "first remote server");
    assert_eq!(
        room.queued("b.test").await,
        expected,
        "second remote server"
    );
    assert!(room.queued(SERVER).await.is_empty(), "not our own server");
    // Complement's restricted joins: the other server must hear of this at once.
    tokio::time::timeout(Duration::from_secs(5), room.state.job_wake.notified())
        .await
        .expect("the job worker is woken, not left to its next poll");
}

#[tokio::test]
async fn a_kick_is_queued_for_the_kicked_users_server_too() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_A).await;
    room.remote_joins(REMOTE_B).await;
    let kick = room
        .send(
            ALICE,
            "m.room.member",
            Some(REMOTE_A),
            &json!({"membership": "leave"}),
        )
        .await;
    room.accept(&kick).await;
    assert!(
        !matrix_room_state::is_joined(db.pool(), &room.id, REMOTE_A)
            .await
            .expect("membership reads"),
        "the user is out of the room"
    );
    let expected = vec![kick.event_id.clone()];
    assert_eq!(
        room.queued("a.test").await,
        expected,
        "the kicked user's server"
    );
    assert_eq!(
        room.queued("b.test").await,
        expected,
        "the remaining server"
    );
    assert!(room.queued(SERVER).await.is_empty(), "not our own server");
}

#[tokio::test]
async fn an_invite_is_queued_for_the_invitees_server() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let invite = room
        .send(
            ALICE,
            "m.room.member",
            Some(REMOTE_A),
            &json!({"membership": "invite"}),
        )
        .await;
    room.accept(&invite).await;
    assert_eq!(room.queued("a.test").await, vec![invite.event_id.clone()]);
}

#[tokio::test]
async fn nothing_is_queued_while_federation_is_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.matrix.federation = false.into();
    let room = Room::on(app_with(db.pool(), config)).await;
    room.remote_joins(REMOTE_A).await;
    let message = room.message(ALICE, "hello").await;
    room.accept(&message).await;
    assert!(room.queued("a.test").await.is_empty(), "nothing queued");
}

#[tokio::test]
async fn an_outlier_is_not_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_A).await;
    let message = room.message(ALICE, "hello").await;
    let outlier = PersistOptions {
        outlier: true,
        backfilled: false,
        dispatch: Dispatch::Local,
    };
    let _outcome = persist_with(&room.state, &message, outlier).await;
    assert!(room.queued("a.test").await.is_empty(), "not sent");
}

#[tokio::test]
async fn a_backfilled_event_is_not_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_A).await;
    let message = room.message(ALICE, "old news").await;
    let backfilled = PersistOptions {
        outlier: false,
        backfilled: true,
        dispatch: Dispatch::Local,
    };
    let _outcome = persist_with(&room.state, &message, backfilled).await;
    assert!(room.queued("a.test").await.is_empty(), "not sent");
}

#[tokio::test]
async fn a_rejected_event_is_not_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_A).await;
    let message = room.message(CAROL, "I am not in the room").await;
    let (_position, verdict) = stored(persist(&room.state, &message).await);
    assert!(
        matches!(verdict, Verdict::Rejected { .. }),
        "a non-member's message is rejected: {verdict:?}"
    );
    assert!(room.queued("a.test").await.is_empty(), "not sent");
}

#[tokio::test]
async fn an_event_from_a_remote_sender_is_not_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_A).await;
    room.remote_joins(REMOTE_B).await;
    let message = room.message(REMOTE_A, "from afar").await;
    room.accept(&message).await;
    assert!(room.queued("a.test").await.is_empty(), "not echoed back");
    assert!(room.queued("b.test").await.is_empty(), "not relayed");
}

#[tokio::test]
async fn a_server_the_room_denies_is_still_sent_the_room_events() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(REMOTE_A).await;
    room.remote_joins(REMOTE_B).await;
    let acl = room
        .send(
            ALICE,
            "m.room.server_acl",
            Some(""),
            &json!({"allow": ["*"], "deny": ["b.test"]}),
        )
        .await;
    room.accept(&acl).await;
    let message = room.message(ALICE, "hello").await;
    room.accept(&message).await;
    let expected = vec![acl.event_id.clone(), message.event_id.clone()];
    assert_eq!(
        room.queued("a.test").await,
        expected,
        "the allowed server is sent the ACL and the message"
    );
    assert_eq!(
        room.queued("b.test").await,
        expected,
        "the denied server, still joined, is sent them too"
    );
}
