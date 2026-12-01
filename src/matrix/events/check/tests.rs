//! Tests of [`check_event`] over a small room stored in the test database.

use serde_json::{Value, json};

use super::*;
use crate::models::{
    matrix_event::{self, NewMatrixEvent},
    matrix_room_state::StateChange,
};

/// The room's founder, with power level 100.
const ALICE: &str = "@alice:example.test";
/// A joined member with the default power level.
const BOB: &str = "@bob:example.test";
/// A user who never joined.
const CAROL: &str = "@carol:example.test";
/// The room every test uses.
const ROOM: &str = "!room:example.test";
/// The ID of the event under test, which is never stored.
const MESSAGE: &str = "$message";

/// The room's state slots and the event name that fills each.
const BASE: [(&str, &str, &str); 5] = [
    ("m.room.create", "", "create"),
    ("m.room.member", ALICE, "alice_join"),
    ("m.room.power_levels", "", "power_levels"),
    ("m.room.join_rules", "", "join_rules"),
    ("m.room.member", BOB, "bob_join"),
];

/// The event ID the tests give `name`.
fn eid(name: &str) -> OwnedEventId {
    OwnedEventId::try_from(format!("${name}").as_str()).expect("a valid event id")
}

/// An event to store.
struct Spec<'a> {
    /// The event ID without its `$`.
    name: &'a str,
    /// The event type.
    kind: &'a str,
    /// The state key, for a state event.
    state_key: Option<&'a str>,
    /// The sending user.
    sender: &'a str,
    /// The event content.
    content: Value,
    /// The `auth_events` (names).
    auth: &'a [&'a str],
}

/// The PDU of `spec`, with the room and the `auth_events` given.
fn pdu_of(spec: &Spec<'_>) -> Value {
    let auth: Vec<String> = spec.auth.iter().map(|name| format!("${name}")).collect();
    let mut pdu = json!({
        "type": spec.kind,
        "sender": spec.sender,
        "content": spec.content,
        "origin_server_ts": 1000,
        "depth": 1,
        "prev_events": ["$bob_join"],
        "auth_events": auth,
        "room_id": ROOM,
    });
    if let Some(state_key) = spec.state_key {
        pdu["state_key"] = json!(state_key);
    }
    pdu
}

/// Stores `spec` as a plain event.
async fn put(pool: &PgPool, spec: Spec<'_>) {
    let pdu = pdu_of(&spec);
    let event_id = format!("${}", spec.name);
    let auth: Vec<String> = spec.auth.iter().map(|name| format!("${name}")).collect();
    let mut conn = pool.acquire().await.expect("a connection");
    let stored = matrix_event::insert(
        &mut conn,
        &NewMatrixEvent {
            event_id: &event_id,
            room_id: ROOM,
            kind: spec.kind,
            state_key: spec.state_key,
            sender: spec.sender,
            origin_server_ts: 1000,
            depth: 1,
            topological_ordering: 1,
            json: &pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &auth,
        },
    )
    .await
    .expect("the event stores");
    assert!(stored.is_some(), "{event_id} is a new event");
}

/// The power levels: Alice at 100, everyone else at the defaults.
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

/// Stores the room's events and makes [`BASE`] its current state.
///
/// Returns that state too, which is the state before a message by Bob.
async fn room(pool: &PgPool) -> StateMap {
    let joined = json!({ "membership": "join" });
    let events = [
        Spec {
            name: "create",
            kind: "m.room.create",
            state_key: Some(""),
            sender: ALICE,
            content: json!({ "room_version": "11" }),
            auth: &[],
        },
        Spec {
            name: "alice_join",
            kind: "m.room.member",
            state_key: Some(ALICE),
            sender: ALICE,
            content: joined.clone(),
            auth: &["create"],
        },
        Spec {
            name: "power_levels",
            kind: "m.room.power_levels",
            state_key: Some(""),
            sender: ALICE,
            content: levels(),
            auth: &["create", "alice_join"],
        },
        Spec {
            name: "join_rules",
            kind: "m.room.join_rules",
            state_key: Some(""),
            sender: ALICE,
            content: json!({ "join_rule": "public" }),
            auth: &["create", "power_levels", "alice_join"],
        },
        Spec {
            name: "bob_join",
            kind: "m.room.member",
            state_key: Some(BOB),
            sender: BOB,
            content: joined,
            auth: &["create", "power_levels", "join_rules"],
        },
    ];
    for spec in events {
        put(pool, spec).await;
    }
    set_current(pool, &BASE).await;
    BASE.iter()
        .map(|(kind, state_key, name)| {
            (
                (StateEventType::from(*kind), (*state_key).to_owned()),
                eid(name),
            )
        })
        .collect()
}

/// Makes `slots` (type, state key, event name) the room's current state.
async fn set_current(pool: &PgPool, slots: &[(&str, &str, &str)]) {
    let ids: Vec<String> = slots
        .iter()
        .map(|(_, _, name)| format!("${name}"))
        .collect();
    let changes: Vec<StateChange<'_>> = slots
        .iter()
        .zip(&ids)
        .map(|((kind, state_key, _), id)| StateChange {
            kind,
            state_key,
            event_id: Some(id.as_str()),
        })
        .collect();
    let mut conn = pool.acquire().await.expect("a connection");
    matrix_room_state::apply_current_state_delta(&mut conn, ROOM, &changes)
        .await
        .expect("the current state is set");
}

/// A message by `sender` naming `auth` (event names) as its `auth_events`.
fn message(sender: &str, auth: &[&str]) -> Value {
    pdu_of(&Spec {
        name: "message",
        kind: "m.room.message",
        state_key: None,
        sender,
        content: json!({ "body": "hi" }),
        auth,
    })
}

/// Checks `pdu` in a room version 11 with `state_before` as the state before it.
async fn run(
    pool: &PgPool,
    pdu: &Value,
    outlier: bool,
    state_before: &StateMap,
) -> AppResult<Verdict> {
    let context = EventContext {
        state_before: state_before.clone(),
        state_before_group: None,
        prev_state_groups: Vec::new(),
    };
    let incoming = IncomingPdu {
        event_id: MESSAGE,
        json: pdu,
        outlier,
    };
    check_event(pool, SupportedRoomVersion::V11, &incoming, &context).await
}

/// The auth events a message by Bob needs.
const BOB_AUTH: [&str; 3] = ["create", "power_levels", "bob_join"];

/// The reason of a rejection, or a failure of the test.
fn rejection(verdict: &Verdict) -> &str {
    match verdict {
        Verdict::Rejected { reason } => reason,
        Verdict::Accepted | Verdict::SoftFailed { .. } => {
            panic!("expected a rejection, got {verdict:?}")
        }
    }
}

#[tokio::test]
async fn an_ordinary_message_is_accepted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    let verdict = run(db.pool(), &message(BOB, &BOB_AUTH), false, &state)
        .await
        .expect("the checks run");
    assert_eq!(verdict, Verdict::Accepted, "nothing fails");
}

#[tokio::test]
async fn the_create_event_is_accepted_in_an_empty_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut create = pdu_of(&Spec {
        name: "create",
        kind: "m.room.create",
        state_key: Some(""),
        sender: ALICE,
        content: json!({ "room_version": "11" }),
        auth: &[],
    });
    create["prev_events"] = json!([]);
    let verdict = run(db.pool(), &create, false, &StateMap::new())
        .await
        .expect("the checks run");
    assert_eq!(verdict, Verdict::Accepted, "nothing fails");
}

#[tokio::test]
async fn a_sender_who_is_not_joined_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    let pdu = message(CAROL, &["create", "power_levels"]);
    let verdict = run(db.pool(), &pdu, false, &state)
        .await
        .expect("the checks run");
    assert!(
        rejection(&verdict).contains("membership"),
        "the reason names the membership: {verdict:?}"
    );
}

#[tokio::test]
async fn a_failure_against_the_state_before_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut state = room(db.pool()).await;
    let _gone: Option<OwnedEventId> = state.remove(&(StateEventType::RoomMember, BOB.to_owned()));
    let verdict = run(db.pool(), &message(BOB, &BOB_AUTH), false, &state)
        .await
        .expect("the checks run");
    assert!(
        rejection(&verdict).contains("membership"),
        "check 2 rejects it: {verdict:?}"
    );
}

/// Bob is banned in the current state, which the event's server had not seen.
async fn ban_bob(pool: &PgPool) {
    put(
        pool,
        Spec {
            name: "bob_ban",
            kind: "m.room.member",
            state_key: Some(BOB),
            sender: ALICE,
            content: json!({ "membership": "ban" }),
            auth: &["create", "power_levels", "alice_join", "bob_join"],
        },
    )
    .await;
    set_current(pool, &[("m.room.member", BOB, "bob_ban")]).await;
}

#[tokio::test]
async fn a_banned_sender_the_servers_had_not_seen_is_soft_failed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    ban_bob(db.pool()).await;
    let verdict = run(db.pool(), &message(BOB, &BOB_AUTH), false, &state)
        .await
        .expect("the checks run");
    assert!(
        matches!(&verdict, Verdict::SoftFailed { reason } if reason.contains("membership")),
        "check 3 soft-fails it: {verdict:?}"
    );
}

#[tokio::test]
async fn an_outlier_skips_the_current_state_check() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    ban_bob(db.pool()).await;
    let verdict = run(db.pool(), &message(BOB, &BOB_AUTH), true, &state)
        .await
        .expect("the checks run");
    assert_eq!(verdict, Verdict::Accepted, "no check 3 for an outlier");
}

/// Empties the room's current state, as it is on a server that has none yet.
async fn empty_current(pool: &PgPool) {
    let emptied: Vec<StateChange<'_>> = BASE
        .iter()
        .map(|(kind, state_key, _)| StateChange {
            kind,
            state_key,
            event_id: None,
        })
        .collect();
    let mut conn = pool.acquire().await.expect("a connection");
    matrix_room_state::apply_current_state_delta(&mut conn, ROOM, &emptied)
        .await
        .expect("the current state is emptied");
}

#[tokio::test]
async fn a_current_state_holding_only_an_invite_cannot_soft_fail_an_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    empty_current(db.pool()).await;
    put(
        db.pool(),
        Spec {
            name: "bob_invite",
            kind: "m.room.member",
            state_key: Some(BOB),
            sender: ALICE,
            content: json!({ "membership": "invite" }),
            auth: &["create", "power_levels", "alice_join"],
        },
    )
    .await;
    set_current(db.pool(), &[("m.room.member", BOB, "bob_invite")]).await;
    let verdict = run(db.pool(), &message(BOB, &BOB_AUTH), false, &state)
        .await
        .expect("the checks run");
    assert_eq!(
        verdict,
        Verdict::Accepted,
        "an invite stub is no state to be stale against"
    );
}

#[tokio::test]
async fn a_room_without_current_state_cannot_soft_fail_an_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    empty_current(db.pool()).await;
    let verdict = run(db.pool(), &message(BOB, &BOB_AUTH), false, &state)
        .await
        .expect("the checks run");
    assert_eq!(
        verdict,
        Verdict::Accepted,
        "there is no current state to be stale against"
    );
}

#[tokio::test]
async fn a_missing_auth_event_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    let pdu = message(BOB, &["create", "power_levels", "bob_join", "ghost"]);
    let verdict = run(db.pool(), &pdu, false, &state)
        .await
        .expect("the checks run");
    assert_eq!(
        verdict,
        Verdict::Rejected {
            reason: "missing auth event $ghost".to_owned()
        },
        "the missing event is named"
    );
}

#[tokio::test]
async fn an_extra_auth_event_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    put(
        db.pool(),
        Spec {
            name: "topic",
            kind: "m.room.topic",
            state_key: Some(""),
            sender: ALICE,
            content: json!({ "topic": "x" }),
            auth: &["create", "power_levels", "alice_join"],
        },
    )
    .await;
    let pdu = message(BOB, &["create", "power_levels", "bob_join", "topic"]);
    let verdict = run(db.pool(), &pdu, false, &state)
        .await
        .expect("the checks run");
    assert!(
        rejection(&verdict).contains("unexpected auth event"),
        "the extra event is named: {verdict:?}"
    );
}

#[tokio::test]
async fn a_duplicate_auth_event_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    let pdu = message(BOB, &["create", "power_levels", "bob_join", "bob_join"]);
    let verdict = run(db.pool(), &pdu, false, &state)
        .await
        .expect("the checks run");
    assert!(
        rejection(&verdict).contains("duplicate auth event"),
        "the repeat is named: {verdict:?}"
    );
}

#[tokio::test]
async fn a_malformed_pdu_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    let verdict = run(
        db.pool(),
        &json!({ "type": "m.room.message" }),
        false,
        &state,
    )
    .await
    .expect("the checks run");
    assert!(
        rejection(&verdict).contains("malformed event"),
        "the PDU cannot be read: {verdict:?}"
    );
}

#[tokio::test]
async fn an_unreadable_stored_auth_event_is_an_error_not_a_verdict() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = room(db.pool()).await;
    let broken = json!({});
    let mut conn = db.pool().acquire().await.expect("a connection");
    let stored = matrix_event::insert(
        &mut conn,
        &NewMatrixEvent {
            event_id: "$broken",
            room_id: ROOM,
            kind: "m.room.member",
            state_key: Some(CAROL),
            sender: CAROL,
            origin_server_ts: 1,
            depth: 1,
            topological_ordering: 1,
            json: &broken,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        },
    )
    .await
    .expect("the event stores");
    assert!(stored.is_some(), "the broken event is new");
    let pdu = message(BOB, &["create", "power_levels", "bob_join", "broken"]);
    let outcome = run(db.pool(), &pdu, false, &state).await;
    assert!(
        matches!(outcome, Err(AppError::Internal(_))),
        "the event is not blamed for a stored event it cannot read: {outcome:?}"
    );
}

#[test]
fn verdicts_report_their_outcome_and_reason() {
    assert_eq!(Verdict::Accepted.outcome(), "accepted", "outcome");
    assert_eq!(Verdict::Accepted.reason(), None, "no reason");
    let rejected = Verdict::Rejected {
        reason: "no".to_owned(),
    };
    assert_eq!(
        (rejected.outcome(), rejected.reason()),
        ("rejected", Some("no")),
        "rejected"
    );
    let soft = Verdict::SoftFailed {
        reason: "late".to_owned(),
    };
    assert_eq!(
        (soft.outcome(), soft.reason()),
        ("soft_failed", Some("late")),
        "soft"
    );
}
