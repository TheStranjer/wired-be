//! Tests of state resolution over forks stored in the test database.
//!
//! Each test builds a small room, forks it, and walks the algorithm of
//! `fragments/v2-state-res.md` (v2.1 in the v12 page) by hand in comments:
//! the expected states are what the spec derives, not what the code returns.

use std::time::Duration;

use ruma::UserId;
use serde_json::{Value, json};

use super::*;
use crate::{
    matrix::state::authorize::{AuthTarget, auth_events_for},
    models::matrix_event::NewMatrixEvent,
};

/// The room's founder, its only creator, with power level 100 before v12.
const ALICE: &str = "@alice:example.test";
/// An ordinary member.
const BOB: &str = "@bob:example.test";
/// The room ID of the room versions before 12.
const ROOM: &str = "!room:example.test";
/// `m.room.create`.
const CREATE: &str = "m.room.create";
/// `m.room.member`.
const MEMBER: &str = "m.room.member";
/// `m.room.power_levels`.
const POWER: &str = "m.room.power_levels";
/// `m.room.join_rules`.
const JOIN_RULES: &str = "m.room.join_rules";
/// `m.room.topic`.
const TOPIC: &str = "m.room.topic";

/// The event ID the tests give `name`.
fn eid(name: &str) -> OwnedEventId {
    OwnedEventId::try_from(format!("${name}").as_str()).expect("a valid event id")
}

/// The state key `(kind, state_key)`.
fn key(kind: &str, state_key: &str) -> StateKey {
    (StateEventType::from(kind), state_key.to_owned())
}

/// `state` with `(kind, state_key)` naming the event `name`.
fn with(mut state: StateMap, kind: &str, state_key: &str, name: &str) -> StateMap {
    let _old: Option<OwnedEventId> = state.insert(key(kind, state_key), eid(name));
    state
}

/// The content of the room's `m.room.create` event.
fn create_content(version: SupportedRoomVersion) -> Value {
    match version {
        SupportedRoomVersion::V10 => json!({ "room_version": "10", "creator": ALICE }),
        SupportedRoomVersion::V11 | SupportedRoomVersion::V12 => {
            json!({ "room_version": version.as_str() })
        }
    }
}

/// An `m.room.member` content with this membership.
fn member(membership: &str) -> Value {
    json!({ "membership": membership })
}

/// An `m.room.power_levels` content: the defaults, `users` and the `extra` keys on top.
///
/// Before v12 the founder is listed at 100; from v12 creators are not listed.
fn levels(version: SupportedRoomVersion, users: &[(&str, i64)], extra: &Value) -> Value {
    let mut listed = serde_json::Map::new();
    if !version.creates_room_id_from_hash() {
        let _old: Option<Value> = listed.insert(ALICE.to_owned(), json!(100));
    }
    for (user, level) in users {
        let _old: Option<Value> = listed.insert((*user).to_owned(), json!(level));
    }
    let mut content = json!({
        "users": listed,
        "users_default": 0,
        "events_default": 0,
        "state_default": 50,
        "ban": 50,
        "kick": 50,
        "invite": 0,
        "redact": 50,
        "events": {},
    });
    if let Some(overrides) = extra.as_object() {
        for (name, value) in overrides {
            content[name] = value.clone();
        }
    }
    content
}

/// A state event to store.
struct Spec<'a> {
    /// The event ID without its `$`.
    name: &'a str,
    /// The event type.
    kind: &'a str,
    /// The state key.
    state_key: &'a str,
    /// The sending user.
    sender: &'a str,
    /// The event content.
    content: Value,
    /// The origin timestamp.
    ts: i64,
    /// The `prev_events`.
    prev: Vec<String>,
}

impl<'a> Spec<'a> {
    /// A state event with the empty state key, at timestamp 1, with no parents.
    const fn new(name: &'a str, kind: &'a str, sender: &'a str, content: Value) -> Self {
        Self {
            name,
            kind,
            state_key: "",
            sender,
            content,
            ts: 1,
            prev: Vec::new(),
        }
    }

    /// The same event with this state key.
    const fn keyed(mut self, state_key: &'a str) -> Self {
        self.state_key = state_key;
        self
    }

    /// The same event at timestamp `ts`.
    const fn at(mut self, ts: i64) -> Self {
        self.ts = ts;
        self
    }

    /// The same event with the events `prev` (names) as its parents.
    fn after(mut self, prev: &[&str]) -> Self {
        self.prev = prev.iter().map(|name| format!("${name}")).collect();
        self
    }
}

/// A room stored in the test database, event by event.
struct Dag<'a> {
    /// The database the events go to.
    pool: &'a PgPool,
    /// The room version.
    version: SupportedRoomVersion,
    /// The room ID the events carry.
    room: String,
    /// How many events were stored; the next one's depth.
    count: i64,
}

impl<'a> Dag<'a> {
    /// An empty room of `version`; a v12 room ID is the create event's ID.
    fn new(pool: &'a PgPool, version: SupportedRoomVersion) -> Self {
        let room = if version.creates_room_id_from_hash() {
            "!create".to_owned()
        } else {
            ROOM.to_owned()
        };
        Self {
            pool,
            version,
            room,
            count: 0,
        }
    }

    /// Stores `spec` with the auth events `state` selects for it, then applies it to `state`.
    async fn put(&mut self, state: &mut StateMap, spec: Spec<'_>) {
        self.count += 1;
        let sender = UserId::parse(spec.sender).expect("a valid user id");
        let target = AuthTarget {
            event_type: spec.kind,
            sender: &sender,
            state_key: Some(spec.state_key),
            content: &spec.content,
        };
        let auth: Vec<String> = auth_events_for(self.version, &target, state)
            .expect("auth events are selected")
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect();
        let event_id = format!("${}", spec.name);
        let mut pdu = json!({
            "type": spec.kind,
            "sender": spec.sender,
            "state_key": spec.state_key,
            "content": spec.content,
            "origin_server_ts": spec.ts,
            "depth": self.count,
            "prev_events": spec.prev,
            "auth_events": auth,
        });
        if !(spec.kind == CREATE && self.version.creates_room_id_from_hash()) {
            pdu["room_id"] = json!(self.room);
        }
        let mut conn = self.pool.acquire().await.expect("a connection");
        let stored = matrix_event::insert(
            &mut conn,
            &NewMatrixEvent {
                event_id: &event_id,
                room_id: &self.room,
                kind: spec.kind,
                state_key: Some(spec.state_key),
                sender: spec.sender,
                origin_server_ts: spec.ts,
                depth: self.count,
                topological_ordering: self.count,
                json: &pdu,
                outlier: false,
                rejected_reason: None,
                soft_failed: false,
                prev_events: &spec.prev,
                auth_events: &auth,
            },
        )
        .await
        .expect("the event stores");
        assert!(stored.is_some(), "{event_id} is a new event");
        let _old: Option<OwnedEventId> = state.insert(
            (StateEventType::from(spec.kind), spec.state_key.to_owned()),
            eid(spec.name),
        );
    }

    /// The room every fork starts from, with the power levels `power`.
    ///
    /// `create`, Alice's join, `pl` (the power levels), `jr` (public join
    /// rules) and Bob's join, in that order.
    async fn base(&mut self, power: Value) -> StateMap {
        let mut state = StateMap::new();
        let create = Spec::new("create", CREATE, ALICE, create_content(self.version));
        self.put(&mut state, create).await;
        let join = Spec::new("alice_join", MEMBER, ALICE, member("join"))
            .keyed(ALICE)
            .at(2)
            .after(&["create"]);
        self.put(&mut state, join).await;
        let pl = Spec::new("pl", POWER, ALICE, power)
            .at(3)
            .after(&["alice_join"]);
        self.put(&mut state, pl).await;
        let rules = Spec::new("jr", JOIN_RULES, ALICE, json!({ "join_rule": "public" }))
            .at(4)
            .after(&["pl"]);
        self.put(&mut state, rules).await;
        let bob = Spec::new("bob_join", MEMBER, BOB, member("join"))
            .keyed(BOB)
            .at(5)
            .after(&["jr"]);
        self.put(&mut state, bob).await;
        state
    }

    /// Resolves `states` of this room, with two permits and a time limit.
    async fn resolve(&self, states: Vec<StateMap>) -> StateMap {
        let permits = Semaphore::new(2);
        tokio::time::timeout(
            Duration::from_secs(60),
            resolve_state(self.pool, &permits, self.version, &self.room, states),
        )
        .await
        .expect("the resolution finishes in time")
        .expect("the resolution succeeds")
    }
}

/// A topic event by `sender`.
fn topic<'a>(name: &'a str, sender: &'a str, text: &str, ts: i64) -> Spec<'a> {
    Spec::new(name, TOPIC, sender, json!({ "topic": text }))
        .at(ts)
        .after(&["bob_join"])
}

#[tokio::test]
async fn forks_setting_different_topics_resolve_to_the_later_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut dag = Dag::new(db.pool(), SupportedRoomVersion::V11);
    let base = dag
        .base(levels(SupportedRoomVersion::V11, &[], &json!({})))
        .await;
    let mut fork_a = base.clone();
    dag.put(&mut fork_a, topic("topic_a", ALICE, "A", 10)).await;
    let mut fork_b = base.clone();
    dag.put(&mut fork_b, topic("topic_b", ALICE, "B", 20)).await;

    // S_A = base + topic_a and S_B = base + topic_b, so the only conflicted key
    // is (m.room.topic, "") with {topic_a, topic_b}; everything else is the
    // unconflicted state map. The auth difference is {topic_a, topic_b} (the
    // other events are in both chains), so the full conflicted set is the
    // same two events.
    // Step 1: neither is a power event, so X is empty and step 2 leaves the
    // partially resolved state equal to the unconflicted map (v11).
    // Step 3: both events cite `pl` in their auth events, which is the
    // mainline's head in the partial state: mainline position 0 for both. The
    // tie is broken by origin_server_ts, so the order is [topic_a (10),
    // topic_b (20)].
    // Step 4: Alice (100 >= state_default 50, joined) may set either topic,
    // both pass, and the later one applied replaces the earlier: topic_b.
    // Step 5: the topic key is conflicted, so nothing overrides it.
    let expected = with(base, TOPIC, "", "topic_b");
    assert_eq!(
        dag.resolve(vec![fork_a.clone(), fork_b.clone()]).await,
        expected,
        "the later topic wins"
    );
    assert_eq!(
        dag.resolve(vec![fork_b, fork_a]).await,
        expected,
        "the order of the input states does not matter"
    );
}

/// The power levels of the power-level conflicts: Bob at 50 may change them.
fn shared_levels(users: &[(&str, i64)], users_default: i64) -> Value {
    levels(
        SupportedRoomVersion::V11,
        users,
        &json!({ "events": { "m.room.power_levels": 50 }, "users_default": users_default }),
    )
}

#[tokio::test]
async fn a_power_level_conflict_goes_to_the_higher_power_sender() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut dag = Dag::new(db.pool(), SupportedRoomVersion::V11);
    let base = dag.base(shared_levels(&[(BOB, 50)], 0)).await;
    let mut fork_a = base.clone();
    // Alice (100) demotes Bob to 0.
    let demote = Spec::new("pl_a", POWER, ALICE, shared_levels(&[(BOB, 0)], 0))
        .at(10)
        .after(&["bob_join"]);
    dag.put(&mut fork_a, demote).await;
    let mut fork_b = base.clone();
    // Bob (50, enough for m.room.power_levels) sets users_default to 10.
    let raise = Spec::new("pl_b", POWER, BOB, shared_levels(&[(BOB, 50)], 10))
        .at(20)
        .after(&["bob_join"]);
    dag.put(&mut fork_b, raise).await;

    // The conflicted key is (m.room.power_levels, "") with {pl_a, pl_b}; both
    // are power events and neither is in the other's auth chain, so
    // X = {pl_a, pl_b}.
    // Step 1 order: the reverse topological power ordering puts the sender
    // with the greater power level first. Read from `pl` (their auth event),
    // Alice has 100 and Bob 50, so the order is [pl_a, pl_b] even though pl_b
    // is newer.
    // Step 2 (from the unconflicted map, whose power levels are `pl`): pl_a is
    // allowed (Alice may lower Bob's entry, 50 < 100) and becomes the power
    // levels. pl_b is checked against pl_a, where Bob has level 0 and
    // m.room.power_levels needs 50: denied, ignored.
    // Steps 3-4: nothing remains. Step 5: the key is conflicted.
    let expected = with(base, POWER, "", "pl_a");
    assert_eq!(
        dag.resolve(vec![fork_a, fork_b]).await,
        expected,
        "Alice's demotion stands and Bob's change is dropped"
    );
}

#[tokio::test]
async fn a_lower_power_event_applied_later_still_wins_when_allowed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut dag = Dag::new(db.pool(), SupportedRoomVersion::V11);
    let base = dag.base(shared_levels(&[(BOB, 50)], 0)).await;
    let mut fork_a = base.clone();
    // Alice sets users_default to 20 and leaves Bob at 50.
    let alice = Spec::new("pl_a", POWER, ALICE, shared_levels(&[(BOB, 50)], 20))
        .at(20)
        .after(&["bob_join"]);
    dag.put(&mut fork_a, alice).await;
    let mut fork_b = base.clone();
    // Bob sets users_default to 10, older than Alice's event.
    let bob = Spec::new("pl_b", POWER, BOB, shared_levels(&[(BOB, 50)], 10))
        .at(10)
        .after(&["bob_join"]);
    dag.put(&mut fork_b, bob).await;

    // Same conflict as the demotion case, so the order is again [pl_a, pl_b]
    // (Alice's power 100 beats Bob's 50, whatever the timestamps say).
    // Step 2: pl_a is allowed and becomes the power levels (users_default 20).
    // pl_b is then checked against pl_a: Bob is still 50, which meets the
    // m.room.power_levels requirement, the entries he changes (users_default
    // 20 -> 10) are not above his level, so it is allowed and replaces pl_a.
    // Being applied last is what wins, not the sender's power.
    let expected = with(base, POWER, "", "pl_b");
    assert_eq!(
        dag.resolve(vec![fork_a, fork_b]).await,
        expected,
        "the later-applied event wins"
    );
}

#[tokio::test]
async fn a_ban_racing_a_state_event_by_the_banned_user_wins() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut dag = Dag::new(db.pool(), SupportedRoomVersion::V11);
    // Anyone may set the topic, so Bob's topic is valid when he sends it.
    let power = levels(
        SupportedRoomVersion::V11,
        &[],
        &json!({ "events": { "m.room.topic": 0 } }),
    );
    let base = dag.base(power).await;
    let mut fork_a = base.clone();
    let ban = Spec::new("ban", MEMBER, ALICE, member("ban"))
        .keyed(BOB)
        .at(10)
        .after(&["bob_join"]);
    dag.put(&mut fork_a, ban).await;
    let mut fork_b = base.clone();
    dag.put(&mut fork_b, topic("topic_b", BOB, "hello", 5))
        .await;

    // S_A = base + ban, S_B = base + topic_b. Conflicted keys:
    // (m.room.member, Bob) with {ban, bob_join}, and (m.room.topic, "") with
    // {topic_b} (S_A lacks the key). The auth difference is {ban, topic_b}
    // (bob_join is in both chains: it is in S_B and an auth event of the ban),
    // so the full conflicted set is {ban, bob_join, topic_b}.
    // Step 1: `ban` is a power event (a ban whose sender is not its target);
    // X also gains the part of its auth chain that is in the full conflicted
    // set, bob_join. The topological order has bob_join before the ban that
    // cites it: [bob_join, ban].
    // Step 2, from the unconflicted map (create, Alice's join, pl, jr): Bob's
    // join is allowed (public room); then Alice's ban of the joined Bob is
    // allowed (ban level 50 <= 100, above Bob's 0). Bob is now banned.
    // Step 3-4: topic_b is checked against that state, where Bob is not
    // joined: denied, dropped. Step 5: the member key is conflicted.
    // Result: the base state with Bob banned and no topic.
    let expected = with(base, MEMBER, BOB, "ban");
    assert_eq!(
        dag.resolve(vec![fork_a, fork_b]).await,
        expected,
        "the ban stands and the racing topic is dropped"
    );
}

#[tokio::test]
async fn a_v12_resolution_orders_by_mainline_from_an_empty_start() {
    let v12 = SupportedRoomVersion::V12;
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut dag = Dag::new(db.pool(), v12);
    // Alice created the room: a creator has unlimited power and is not listed.
    let base = dag.base(levels(v12, &[(BOB, 50)], &json!({}))).await;
    let mut fork_a = base.clone();
    let new_levels = Spec::new(
        "pl_a",
        POWER,
        ALICE,
        levels(v12, &[(BOB, 50)], &json!({ "users_default": 5 })),
    )
    .at(10)
    .after(&["bob_join"]);
    dag.put(&mut fork_a, new_levels).await;
    // topic_a is authorised by the new power levels, but is the older event.
    dag.put(
        &mut fork_a,
        topic("topic_a", ALICE, "A", 11).after(&["pl_a"]),
    )
    .await;
    let mut fork_b = base.clone();
    dag.put(&mut fork_b, topic("topic_b", ALICE, "B", 30)).await;

    // S_A = base + pl_a + topic_a (pl_a cites pl); S_B = base + topic_b (cites pl).
    // Conflicted keys: (power_levels, "") with {pl_a, pl} and (topic, "") with
    // {topic_a, topic_b}. The auth difference is {pl_a, topic_a, topic_b}.
    // The v12 conflicted state subgraph is the events on auth paths between
    // conflicted ones: topic_a -> pl_a -> pl, topic_b -> pl; all conflicted
    // already, so the full conflicted set is {pl_a, pl, topic_a, topic_b}.
    // Step 1: the power events are pl_a and pl; pl is in pl_a's auth chain, so
    // the order is [pl, pl_a].
    // Step 2 (v12: from an EMPTY state): pl is allowed (Alice, a creator, may
    // set the first power levels), then pl_a (a creator may change them).
    // The partial state holds pl_a.
    // Step 3: the mainline of pl_a is [pl_a, pl]. topic_a cites pl_a, so its
    // mainline position is 0; topic_b cites pl, position 1. A greater position
    // sorts first, so the order is [topic_b, topic_a], although topic_b has
    // the greater timestamp (30 vs 11).
    // Step 4: Alice may set both; topic_a is applied last and wins.
    // Step 5: no conflicted key is unconflicted.
    // Result: pl_a and topic_a, the rest as in the base.
    let expected = with(with(base, POWER, "", "pl_a"), TOPIC, "", "topic_a");
    assert_eq!(
        dag.resolve(vec![fork_a, fork_b]).await,
        expected,
        "v2.1 resolves by mainline position, not by the newer timestamp"
    );
}

/// Resolves `states` with no permit to take, failing the test if it waits.
async fn resolve_without_permits(
    pool: &PgPool,
    states: Vec<StateMap>,
) -> Result<StateMap, ResolveError> {
    let permits = Semaphore::new(0);
    tokio::time::timeout(
        Duration::from_secs(5),
        resolve_state(pool, &permits, SupportedRoomVersion::V11, ROOM, states),
    )
    .await
    .expect("agreement needs no permit, so it must not wait for one")
}

#[tokio::test]
async fn agreement_short_circuits_without_events_or_permits() {
    // None of these events is stored and no permit is available: only a
    // short circuit can answer.
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = with(with(StateMap::new(), CREATE, "", "c"), TOPIC, "", "t");
    let none = resolve_without_permits(db.pool(), Vec::new())
        .await
        .expect("no states resolve");
    assert!(none.is_empty(), "zero states give the empty state");
    let one = resolve_without_permits(db.pool(), vec![state.clone()])
        .await
        .expect("one state resolves");
    assert_eq!(one, state, "one state is returned as is");
    let same =
        resolve_without_permits(db.pool(), vec![state.clone(), state.clone(), state.clone()])
            .await
            .expect("equal states resolve");
    assert_eq!(same, state, "states that agree on every key resolve to it");
}

#[tokio::test]
async fn a_conflicted_event_that_is_not_stored_is_an_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let states = vec![
        with(StateMap::new(), TOPIC, "", "x"),
        with(StateMap::new(), TOPIC, "", "y"),
    ];
    let permits = Semaphore::new(1);
    let outcome = resolve_state(db.pool(), &permits, SupportedRoomVersion::V11, ROOM, states).await;
    assert!(
        matches!(&outcome, Err(ResolveError::Missing(id)) if *id == eid("x")),
        "the first unknown event is named: {outcome:?}"
    );
    assert_eq!(permits.available_permits(), 1, "the permit is given back");
}

#[tokio::test]
async fn an_unreadable_stored_event_is_an_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut conn = db.pool().acquire().await.expect("a connection");
    for name in ["bad_a", "bad_b"] {
        let event_id = format!("${name}");
        let stored = matrix_event::insert(
            &mut conn,
            &NewMatrixEvent {
                event_id: &event_id,
                room_id: ROOM,
                kind: TOPIC,
                state_key: Some(""),
                sender: ALICE,
                origin_server_ts: 1,
                depth: 1,
                topological_ordering: 1,
                json: &json!({}),
                outlier: false,
                rejected_reason: None,
                soft_failed: false,
                prev_events: &[],
                auth_events: &[],
            },
        )
        .await
        .expect("the event stores");
        assert!(stored.is_some(), "{event_id} is a new event");
    }
    let states = vec![
        with(StateMap::new(), TOPIC, "", "bad_a"),
        with(StateMap::new(), TOPIC, "", "bad_b"),
    ];
    let permits = Semaphore::new(1);
    let outcome = resolve_state(db.pool(), &permits, SupportedRoomVersion::V11, ROOM, states).await;
    assert!(
        matches!(&outcome, Err(ResolveError::Unreadable { event_id, .. }) if event_id == "$bad_a"),
        "the unreadable event is named: {outcome:?}"
    );
}

#[tokio::test]
async fn a_closed_limiter_is_an_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let states = vec![
        with(StateMap::new(), TOPIC, "", "x"),
        with(StateMap::new(), TOPIC, "", "y"),
    ];
    let permits = Semaphore::new(1);
    permits.close();
    let outcome = resolve_state(db.pool(), &permits, SupportedRoomVersion::V11, ROOM, states).await;
    assert!(
        matches!(outcome, Err(ResolveError::Closed)),
        "no permit can be taken from a closed limiter"
    );
}

#[test]
fn conflicts_are_the_keys_the_states_disagree_on() {
    let a = with(with(StateMap::new(), CREATE, "", "c"), TOPIC, "", "t1");
    let b = with(with(StateMap::new(), CREATE, "", "c"), TOPIC, "", "t2");
    let c = with(StateMap::new(), CREATE, "", "c");
    let conflicted = conflicted_values(&[a.clone(), b]);
    assert_eq!(
        conflicted.keys().collect::<Vec<_>>(),
        vec![&key(TOPIC, "")],
        "only the topic differs"
    );
    assert_eq!(
        conflicted.get(&key(TOPIC, "")),
        Some(&BTreeSet::from([eid("t1"), eid("t2")])),
        "both values are kept"
    );
    let missing = conflicted_values(&[a.clone(), c]);
    assert_eq!(
        missing.get(&key(TOPIC, "")),
        Some(&BTreeSet::from([eid("t1")])),
        "a key some state lacks is conflicted"
    );
    assert!(
        conflicted_values(&[a.clone(), a]).is_empty(),
        "equal states agree"
    );
    assert!(conflicted_values(&[]).is_empty(), "no states, no conflicts");
}

#[test]
fn the_auth_difference_is_what_not_every_chain_holds() {
    let chains = vec![
        HashSet::from([eid("a"), eid("b")]),
        HashSet::from([eid("b"), eid("c")]),
    ];
    assert_eq!(
        difference_of(&chains),
        HashSet::from([eid("a"), eid("c")]),
        "b is in both"
    );
    assert!(difference_of(&[]).is_empty(), "no chains, no difference");
}

#[test]
fn errors_describe_themselves() {
    let missing = ResolveError::Missing(eid("x"));
    assert!(missing.to_string().contains("$x"), "names the event");
    assert!(missing.source().is_none(), "no source for a missing event");
    let chain = ResolveError::from(AuthWalkError::TooLarge {
        room_id: ROOM.to_owned(),
        limit: 5,
    });
    assert!(chain.to_string().contains("exceeds 5 events"), "{chain}");
    assert!(chain.source().is_some(), "the chain failure is the source");
    let unreadable = ResolveError::Unreadable {
        event_id: "$e".to_owned(),
        reason: "bad".to_owned(),
    };
    assert!(unreadable.to_string().contains("$e"), "{unreadable}");
    for error in [
        ResolveError::Unsupported("no v2".to_owned()),
        ResolveError::Store("down".to_owned()),
        ResolveError::Ruma("refused".to_owned()),
        ResolveError::Closed,
    ] {
        assert!(!error.to_string().is_empty(), "every error has a message");
        assert!(error.source().is_none(), "no source for {error}");
    }
}
