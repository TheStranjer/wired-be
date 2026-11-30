//! Tests of [`compute_context`] and [`state_after`] over rooms stored in the test database.

use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::models::matrix_event::NewMatrixEvent;

/// The room's founder, with power level 100.
const ALICE: &str = "@alice:example.test";
/// The room every test uses.
const ROOM: &str = "!room:example.test";

/// The event ID the tests give `name`.
fn eid(name: &str) -> OwnedEventId {
    OwnedEventId::try_from(format!("${name}").as_str()).expect("a valid event id")
}

/// The state key `(kind, state_key)`.
fn key(kind: &str, state_key: &str) -> (StateEventType, String) {
    (StateEventType::from(kind), state_key.to_owned())
}

/// `state` with `(kind, state_key)` naming the event `name`.
fn with(mut state: StateMap, kind: &str, state_key: &str, name: &str) -> StateMap {
    let _old: Option<OwnedEventId> = state.insert(key(kind, state_key), eid(name));
    state
}

/// An event to store.
struct Spec<'a> {
    /// The event ID without its `$`.
    name: &'a str,
    /// The event type.
    kind: &'a str,
    /// The state key, for a state event.
    state_key: Option<&'a str>,
    /// The event content.
    content: Value,
    /// The origin timestamp, which is also the depth.
    ts: i64,
    /// The `prev_events` (names).
    prev: &'a [&'a str],
    /// The `auth_events` (names).
    auth: &'a [&'a str],
    /// Whether the event is an outlier.
    outlier: bool,
    /// Why the event is rejected, if it is.
    rejected: Option<&'a str>,
}

impl<'a> Spec<'a> {
    /// A state event by Alice with the empty state key.
    const fn state(name: &'a str, kind: &'a str, content: Value, ts: i64) -> Self {
        Self {
            name,
            kind,
            state_key: Some(""),
            content,
            ts,
            prev: &[],
            auth: &[],
            outlier: false,
            rejected: None,
        }
    }

    /// A plain message by Alice.
    fn message(name: &'a str, ts: i64) -> Self {
        let mut spec = Self::state(name, "m.room.message", json!({ "body": "hi" }), ts);
        spec.state_key = None;
        spec
    }

    /// The same event with the parents `prev` and the auth events `auth`.
    const fn linked(mut self, prev: &'a [&'a str], auth: &'a [&'a str]) -> Self {
        self.prev = prev;
        self.auth = auth;
        self
    }

    /// The same event with this state key.
    const fn keyed(mut self, state_key: &'a str) -> Self {
        self.state_key = Some(state_key);
        self
    }

    /// The same event as an outlier.
    const fn outlier(mut self) -> Self {
        self.outlier = true;
        self
    }

    /// The same event, rejected.
    const fn rejected(mut self) -> Self {
        self.rejected = Some("auth_error");
        self
    }
}

/// Stores `spec` in the test room.
async fn put(pool: &PgPool, spec: Spec<'_>) {
    let ids = |names: &[&str]| -> Vec<String> { names.iter().map(|n| format!("${n}")).collect() };
    let prev = ids(spec.prev);
    let auth = ids(spec.auth);
    let event_id = format!("${}", spec.name);
    let mut pdu = json!({
        "type": spec.kind,
        "sender": ALICE,
        "content": spec.content,
        "origin_server_ts": spec.ts,
        "depth": spec.ts,
        "prev_events": prev,
        "auth_events": auth,
        "room_id": ROOM,
    });
    if let Some(state_key) = spec.state_key {
        pdu["state_key"] = json!(state_key);
    }
    let mut conn = pool.acquire().await.expect("a connection");
    let stored = matrix_event::insert(
        &mut conn,
        &NewMatrixEvent {
            event_id: &event_id,
            room_id: ROOM,
            kind: spec.kind,
            state_key: spec.state_key,
            sender: ALICE,
            origin_server_ts: spec.ts,
            depth: spec.ts,
            topological_ordering: spec.ts,
            json: &pdu,
            outlier: spec.outlier,
            rejected_reason: spec.rejected,
            soft_failed: false,
            prev_events: &prev,
            auth_events: &auth,
        },
    )
    .await
    .expect("the event stores");
    assert!(stored.is_some(), "{event_id} is a new event");
}

/// Stores `state` as a group and records it as the state after event `name`.
///
/// Returns the group.
async fn record(pool: &PgPool, name: &str, state: &StateMap) -> i64 {
    let mut conn = pool.acquire().await.expect("a connection");
    let group = matrix_state_group::store_delta(&mut conn, ROOM, None, state)
        .await
        .expect("the group stores");
    matrix_state_group::set_event_state(pool, &format!("${name}"), group, group)
        .await
        .expect("the state is recorded");
    group
}

/// The power levels content: Alice at 100, everything else at the defaults.
fn levels() -> Value {
    json!({
        "users": { ALICE: 100 },
        "users_default": 0,
        "events_default": 0,
        "state_default": 50,
        "ban": 50,
        "kick": 50,
        "invite": 0,
        "redact": 50,
        "events": {},
    })
}

/// Stores `create`, Alice's join, `pl` and `jr`; returns the state after them.
async fn base(pool: &PgPool) -> StateMap {
    let create = Spec::state(
        "create",
        "m.room.create",
        json!({ "room_version": "11" }),
        1,
    );
    put(pool, create).await;
    let join = Spec::state(
        "alice_join",
        "m.room.member",
        json!({ "membership": "join" }),
        2,
    )
    .keyed(ALICE)
    .linked(&["create"], &["create"]);
    put(pool, join).await;
    let pl = Spec::state("pl", "m.room.power_levels", levels(), 3)
        .linked(&["alice_join"], &["create", "alice_join"]);
    put(pool, pl).await;
    let rules = Spec::state(
        "jr",
        "m.room.join_rules",
        json!({ "join_rule": "public" }),
        4,
    )
    .linked(&["pl"], &["create", "pl", "alice_join"]);
    put(pool, rules).await;
    let state = with(StateMap::new(), "m.room.create", "", "create");
    let state = with(state, "m.room.member", ALICE, "alice_join");
    let state = with(state, "m.room.power_levels", "", "pl");
    with(state, "m.room.join_rules", "", "jr")
}

/// Stores a topic event `name` by Alice after `jr`; returns the state after it.
async fn topic(pool: &PgPool, base: &StateMap, name: &str, ts: i64) -> StateMap {
    let spec = Spec::state(name, "m.room.topic", json!({ "topic": name }), ts)
        .linked(&["jr"], &["create", "pl", "alice_join"]);
    put(pool, spec).await;
    with(base.clone(), "m.room.topic", "", name)
}

/// Runs [`compute_context`] over `prevs` in the test room (room version 11).
async fn compute(pool: &PgPool, prevs: &[&str]) -> Result<EventContext, ContextError> {
    let permits = Semaphore::new(2);
    let prevs: Vec<String> = prevs.iter().map(|id| (*id).to_owned()).collect();
    tokio::time::timeout(
        Duration::from_secs(60),
        compute_context(pool, &permits, SupportedRoomVersion::V11, ROOM, &prevs),
    )
    .await
    .expect("the computation finishes in time")
}

#[tokio::test]
async fn the_create_event_has_an_empty_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let context = compute(db.pool(), &[]).await.expect("the context computes");
    assert_eq!(
        context,
        EventContext {
            state_before: StateMap::new(),
            state_before_group: None,
            prev_state_groups: Vec::new(),
        }
    );
}

#[tokio::test]
async fn one_prev_reuses_its_state_after_group() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = base(db.pool()).await;
    let group = record(db.pool(), "jr", &state).await;
    let context = compute(db.pool(), &["$jr"])
        .await
        .expect("the context computes");
    assert_eq!(context.state_before, state);
    assert_eq!(context.state_before_group, Some(group), "no new group");
    assert_eq!(context.prev_state_groups, vec![group]);
}

#[tokio::test]
async fn prevs_sharing_a_group_reuse_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = base(db.pool()).await;
    let group = record(db.pool(), "jr", &state).await;
    for name in ["m1", "m2"] {
        put(
            db.pool(),
            Spec::message(name, 10).linked(&["jr"], &["create", "pl", "alice_join"]),
        )
        .await;
        matrix_state_group::set_event_state(db.pool(), &format!("${name}"), group, group)
            .await
            .expect("the state is recorded");
    }
    let context = compute(db.pool(), &["$m1", "$m2", "$m1"])
        .await
        .expect("the context computes");
    assert_eq!(context.state_before, state);
    assert_eq!(context.state_before_group, Some(group));
    assert_eq!(context.prev_state_groups, vec![group], "one distinct group");
}

#[tokio::test]
async fn forked_prevs_are_resolved_without_a_group() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let base_state = base(db.pool()).await;
    let state_a = topic(db.pool(), &base_state, "topic_a", 10).await;
    let state_b = topic(db.pool(), &base_state, "topic_b", 20).await;
    let group_a = record(db.pool(), "topic_a", &state_a).await;
    let group_b = record(db.pool(), "topic_b", &state_b).await;

    // The only conflicted key is (m.room.topic, "") with {topic_a, topic_b}.
    // Neither is a power event; both cite `pl` as their power levels, so they
    // sit at the same mainline position and are ordered by origin_server_ts:
    // [topic_a (10), topic_b (20)]. Alice (100 >= state_default 50) may set
    // either, so both pass and the later one applied, topic_b, wins.
    let expected = with(base_state, "m.room.topic", "", "topic_b");
    let context = compute(db.pool(), &["$topic_a", "$topic_b"])
        .await
        .expect("the context computes");
    assert_eq!(context.state_before, expected);
    assert_eq!(context.state_before_group, None, "the write step stores it");
    let mut groups = vec![group_a, group_b];
    groups.sort_unstable();
    assert_eq!(context.prev_state_groups, groups);
}

#[tokio::test]
async fn an_unknown_prev_is_reported() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = base(db.pool()).await;
    let _group = record(db.pool(), "jr", &state).await;
    let error = compute(db.pool(), &["$jr", "$ghost"])
        .await
        .expect_err("a prev is missing");
    assert!(
        matches!(&error, ContextError::MissingPrevState { event_ids } if event_ids == &["$ghost"]),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn outliers_and_rejected_events_without_state_are_reported() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = base(db.pool()).await;
    let _group = record(db.pool(), "jr", &state).await;
    let linked = |spec: Spec<'static>| spec.linked(&["jr"], &["create", "pl", "alice_join"]);
    put(db.pool(), linked(Spec::message("outlier", 10).outlier())).await;
    put(db.pool(), linked(Spec::message("rejected", 11).rejected())).await;
    let error = compute(db.pool(), &["$rejected", "$jr", "$outlier"])
        .await
        .expect_err("two prevs are missing");
    assert!(
        matches!(
            &error,
            ContextError::MissingPrevState { event_ids } if event_ids == &["$outlier", "$rejected"]
        ),
        "unexpected error: {error}"
    );
    assert!(
        error.to_string().contains("$outlier, $rejected"),
        "the message names both: {error}"
    );
}

#[tokio::test]
async fn an_outlier_with_recorded_state_is_still_missing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = base(db.pool()).await;
    put(
        db.pool(),
        Spec::message("outlier", 10)
            .linked(&["jr"], &["create", "pl", "alice_join"])
            .outlier(),
    )
    .await;
    let _group = record(db.pool(), "outlier", &state).await;
    let error = compute(db.pool(), &["$outlier"])
        .await
        .expect_err("outliers have no usable state");
    assert!(matches!(error, ContextError::MissingPrevState { .. }));
}

#[tokio::test]
async fn a_rejected_prev_with_state_is_usable() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = base(db.pool()).await;
    put(
        db.pool(),
        Spec::message("rejected", 10)
            .linked(&["jr"], &["create", "pl", "alice_join"])
            .rejected(),
    )
    .await;
    let group = record(db.pool(), "rejected", &state).await;
    let context = compute(db.pool(), &["$rejected"])
        .await
        .expect("the context computes");
    assert_eq!(context.state_before_group, Some(group));
    assert_eq!(context.state_before, state);
}

#[test]
fn state_after_a_state_event_adds_it() {
    let before = with(StateMap::new(), "m.room.topic", "", "old");
    let context = EventContext {
        state_before: before.clone(),
        state_before_group: Some(1),
        prev_state_groups: vec![1],
    };
    let replaced = state_after(&context, &eid("new"), "m.room.topic", Some(""));
    assert_eq!(replaced, with(before.clone(), "m.room.topic", "", "new"));
    let added = state_after(&context, &eid("bob_join"), "m.room.member", Some("@bob:x"));
    assert_eq!(
        added,
        with(before, "m.room.member", "@bob:x", "bob_join"),
        "a new key is added beside the old ones"
    );
}

#[test]
fn state_after_a_non_state_event_is_the_state_before() {
    let before = with(StateMap::new(), "m.room.topic", "", "old");
    let context = EventContext {
        state_before: before.clone(),
        state_before_group: None,
        prev_state_groups: Vec::new(),
    };
    let after = state_after(&context, &eid("msg"), "m.room.message", None);
    assert_eq!(after, before);
}
