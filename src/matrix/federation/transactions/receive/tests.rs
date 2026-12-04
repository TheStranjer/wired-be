//! Tests of the receiving PDU handler over a room with a mock origin.

mod gaps;
mod partial;
mod pushed;
mod support;

use futures::FutureExt as _;
use ruma::events::StateEventType;
use serde_json::{Value, json};

use self::support::{
    ALICE, BOB, MESSAGE, REMOTE, ROOM, Rig, Spec, VERSION, event, insert_room, persist_accepted,
    raw,
};
use super::RoomLocks;
use crate::{
    matrix::{
        events::builder::Pdu, federation::transactions::pdu::PduOutcome, media::test_rig::key_of,
        room_version::event_id_for, signing::to_canonical_object, state::StateMap,
    },
    models::{
        matrix_account, matrix_push_action,
        matrix_state_group::{self, StateAt},
    },
    test_fixtures::local_user,
};

/// The type of a membership event.
const MEMBER: &str = "m.room.member";

/// The state before `pdu`, or `None` when none is recorded.
async fn state_before(rig: &Rig, pdu: &Pdu) -> Option<StateMap> {
    let mut conn = rig.state.db.acquire().await.expect("a connection");
    matrix_state_group::state_for_event(&mut conn, &pdu.event_id, StateAt::Before)
        .await
        .expect("the state reads")
}

/// A message in order is accepted and becomes the room's extremity, with nothing fetched.
#[tokio::test]
async fn an_in_order_message_is_accepted() {
    let rig = Rig::new().await;
    let message = rig.message("hello", &[&rig.room.bob_join]);

    let outcome = rig.handle(&message).await;

    assert_eq!(
        outcome,
        PduOutcome {
            event_id: message.event_id.clone(),
            result: Ok(()),
        },
        "accepted under its own ID"
    );
    let row = rig
        .row(&message.event_id)
        .await
        .expect("the message is stored");
    assert!(!row.outlier, "a regular event");
    assert!(row.rejected_reason.is_none(), "not rejected");
    assert!(!row.soft_failed, "not soft-failed");
    assert_eq!(
        rig.extremities().await,
        vec![message.event_id.clone()],
        "the message is the one extremity"
    );
    assert!(rig.mock.seen().is_empty(), "nothing was fetched");
}

/// The same PDU delivered twice is accepted twice and stored once.
#[tokio::test]
async fn a_pdu_delivered_twice_is_accepted_twice() {
    let rig = Rig::new().await;
    let message = rig.message("hello", &[&rig.room.bob_join]);

    let first = rig.handle(&message).await;
    let second = rig.handle(&message).await;

    assert_eq!(first.result, Ok(()), "the first delivery");
    assert_eq!(second, first, "the second is the same answer");
    assert_eq!(
        rig.extremities().await,
        vec![message.event_id.clone()],
        "still the one extremity"
    );
}

/// The event ID of the raw PDU `raw`, in the test room's version.
fn id_of(raw: &Value) -> String {
    let object = to_canonical_object(raw).expect("the PDU is an object");
    event_id_for(&object, VERSION).expect("the PDU is named")
}

/// A PDU of a room this server does not know is left out of the answer, as Synapse does.
#[tokio::test]
async fn a_pdu_of_an_unknown_room_is_left_out() {
    let rig = Rig::new().await;
    let message = rig.message("hello", &[&rig.room.bob_join]);
    let mut stray = raw(&message);
    stray["room_id"] = json!("!nowhere:remote.test");

    let outcome = rig.handle_raw(&stray).await;

    assert_eq!(outcome, None, "left out of the answer");
    assert!(rig.row(&id_of(&stray)).await.is_none(), "not stored");
    assert!(rig.mock.seen().is_empty(), "nothing was fetched");
}

/// A PDU of a room this server knows but has no member in is left out of the answer.
#[tokio::test]
async fn a_pdu_of_a_room_this_server_left_is_left_out() {
    let rig = Rig::new().await;
    insert_room(&rig.state, "!empty:remote.test").await;
    let message = rig.message("hello", &[&rig.room.bob_join]);
    let mut stray = raw(&message);
    stray["room_id"] = json!("!empty:remote.test");

    let outcome = rig.handle_raw(&stray).await;

    assert_eq!(outcome, None, "no local member: left out");
    assert!(rig.row(&id_of(&stray)).await.is_none(), "not stored");
}

/// A PDU of a room whose version this server does not support is left out of the answer.
#[tokio::test]
async fn a_pdu_of_a_room_of_an_unsupported_version_is_left_out() {
    let rig = Rig::new().await;
    sqlx::query("UPDATE matrix_rooms SET room_version = 'org.test.unknown' WHERE room_id = $1")
        .bind(ROOM)
        .execute(&rig.state.db)
        .await
        .map(drop)
        .expect("the version updates");
    let message = rig.message("hello", &[&rig.room.bob_join]);

    let outcome = rig.handle_raw(&raw(&message)).await;

    assert_eq!(outcome, None, "left out of the answer");
    assert!(rig.row(&message.event_id).await.is_none(), "not stored");
    assert!(rig.mock.seen().is_empty(), "nothing was fetched");
}

/// A PDU that fails the format checks is refused and not stored.
#[tokio::test]
async fn a_malformed_pdu_is_refused() {
    let rig = Rig::new().await;
    let message = rig.message("hello", &[&rig.room.bob_join]);
    let mut broken = raw(&message);
    broken["depth"] = json!(-4);

    let outcome = rig
        .handle_raw(&broken)
        .await
        .expect("the PDU has an event ID");

    let reason = outcome.result.expect_err("a negative depth is refused");
    assert!(
        reason.contains("depth"),
        "the reason names the field: {reason}"
    );
    assert!(rig.row(&outcome.event_id).await.is_none(), "not stored");
}

/// A PDU signed with the wrong key is dropped.
#[tokio::test]
async fn a_bad_signature_is_dropped() {
    let rig = Rig::new().await;
    let content = json!({"msgtype": "m.text", "body": "forged"});
    let spec = rig.alice(MESSAGE, None, content, &[&rig.room.bob_join]);
    let forged = event(&key_of(REMOTE, 99), &spec);

    let outcome = rig.handle(&forged).await;

    let reason = outcome.result.expect_err("the forgery is dropped");
    assert!(reason.contains("signatures"), "the reason: {reason}");
    assert!(rig.row(&forged.event_id).await.is_none(), "not stored");
}

/// A PDU whose content was changed after signing is stored redacted, under its own ID.
#[tokio::test]
async fn a_hash_mismatch_is_stored_redacted() {
    let rig = Rig::new().await;
    let message = rig.message("original", &[&rig.room.bob_join]);
    let mut tampered = raw(&message);
    tampered["content"]["body"] = json!("changed");

    let outcome = rig
        .handle_raw(&tampered)
        .await
        .expect("the PDU has an event ID");

    assert_eq!(
        outcome,
        PduOutcome {
            event_id: message.event_id.clone(),
            result: Ok(()),
        },
        "accepted, named as it was signed"
    );
    let row = rig.row(&message.event_id).await.expect("stored");
    assert_eq!(row.json["content"], json!({}), "the content is redacted");
}

/// A gap of a few events is filled with `get_missing_events`, oldest first.
#[tokio::test]
async fn a_gap_is_filled_through_get_missing_events() {
    let rig = Rig::new().await;
    let first = rig.message("one", &[&rig.room.bob_join]);
    let second = rig.message("two", &[&first]);
    let third = rig.message("three", &[&second]);
    rig.serve_missing(&[&second, &first]);

    let outcome = rig.handle(&third).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
    for pdu in [&first, &second, &third] {
        let row = rig.row(&pdu.event_id).await.expect("stored");
        assert!(!row.outlier, "{} is a regular event", pdu.event_id);
        assert!(
            row.rejected_reason.is_none(),
            "{} is not rejected",
            pdu.event_id
        );
    }
    assert_eq!(
        rig.extremities().await,
        vec![third.event_id.clone()],
        "the chain ends in the PDU"
    );
    let seen = rig.mock.seen();
    assert_eq!(seen.len(), 1, "one request");
    let request = seen.first().expect("a request");
    assert_eq!(request.method, "POST", "get_missing_events is a POST");
    let body = request.body.clone().expect("a body");
    assert_eq!(
        body["latest_events"],
        json!([third.event_id]),
        "up to the PDU"
    );
    assert_eq!(
        body["earliest_events"],
        json!([rig.room.bob_join.event_id]),
        "from what this server has"
    );
    assert_eq!(body["limit"], json!(10), "ten events at most");
}

/// A fetched event whose own prev is unknown gets the room state there, and the pushed PDU is stored.
#[tokio::test]
async fn a_fetched_event_gets_the_state_and_the_pushed_pdu_is_stored() {
    let rig = Rig::new().await;
    let r = &rig.room;
    let topic_spec = rig.alice(
        "m.room.topic",
        Some(""),
        json!({"topic": "news"}),
        &[&r.bob_join],
    );
    let topic = event(&rig.remote, &topic_spec);
    let second = rig.message("two", &[&topic]);
    let third = rig.message("three", &[&second]);
    rig.serve_missing(&[&second]);
    rig.serve_state_ids(
        &topic,
        &[
            &r.create,
            &r.alice_join,
            &r.levels,
            &r.rules,
            &r.local_join,
            &r.bob_join,
        ],
        &[],
    );
    rig.serve_event(&topic);

    let outcome = rig.handle(&third).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
    let fetched = rig.row(&topic.event_id).await.expect("the topic is stored");
    assert!(fetched.outlier, "the missing prev came in as an outlier");
    for pdu in [&second, &third] {
        let row = rig.row(&pdu.event_id).await.expect("stored");
        assert!(!row.outlier, "{} is a regular event", pdu.event_id);
        assert!(
            row.rejected_reason.is_none(),
            "{} is not rejected",
            pdu.event_id
        );
    }
    let before = state_before(&rig, &second)
        .await
        .expect("a state is stored");
    let key = (StateEventType::from("m.room.topic"), String::new());
    assert_eq!(
        before.get(&key).map(|id| id.as_str().to_owned()),
        Some(topic.event_id.clone()),
        "the state before the fetched event has the topic"
    );
    let methods: Vec<String> = rig
        .mock
        .seen()
        .into_iter()
        .map(|seen| seen.method)
        .collect();
    assert_eq!(
        methods,
        ["POST", "GET", "GET"],
        "missing events, then the state ids and the prev of the fetched event"
    );
    let extremities = rig.extremities().await;
    assert!(
        extremities.contains(&third.event_id),
        "the chain ends in the pushed PDU: {extremities:?}"
    );
    assert!(
        !extremities.contains(&second.event_id),
        "the fetched event is followed by the pushed PDU: {extremities:?}"
    );
}

/// A pushed PDU whose gap cannot be fetched is refused, stores nothing, and is answered `{}`.
#[tokio::test]
async fn an_unfetchable_gap_is_refused() {
    let rig = Rig::new().await;
    let first = rig.message("one", &[&rig.room.bob_join]);
    let second = rig.message("two", &[&first]);

    let outcome = rig.handle(&second).await;

    assert_eq!(outcome.result, Ok(()), "refused after the checks: {{}}");
    assert!(rig.row(&second.event_id).await.is_none(), "not stored");
    assert_eq!(
        rig.extremities().await,
        vec![rig.room.bob_join.event_id.clone()],
        "the room did not move"
    );
    let seen = rig.mock.seen();
    assert_eq!(seen.len(), 1, "get_missing_events alone: {seen:?}");
    assert!(
        seen.iter().all(|request| request.method == "POST"),
        "no state was asked for: {seen:?}"
    );
}

/// An auth event this server lacks is fetched, with its chain, and stored as an outlier.
#[tokio::test]
async fn a_missing_auth_event_is_fetched() {
    let rig = Rig::new().await;
    let r = &rig.room;
    let renamed = event(
        &rig.remote,
        &Spec::new(
            ALICE,
            MEMBER,
            Some(ALICE),
            json!({"membership": "join", "displayname": "Alice"}),
        )
        .after(&[&r.bob_join])
        .authorised_by(&[&r.create, &r.levels, &r.rules, &r.alice_join]),
    );
    let spec = Spec::new(
        ALICE,
        MESSAGE,
        None,
        json!({"msgtype": "m.text", "body": "hi"}),
    )
    .after(&[&r.bob_join])
    .authorised_by(&[&r.create, &r.levels, &renamed]);
    let message = event(&rig.remote, &spec);
    rig.serve_auth(&message, &[&r.create, &r.alice_join, &r.levels, &renamed]);

    let outcome = rig.handle(&message).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
    let auth = rig
        .row(&renamed.event_id)
        .await
        .expect("the auth event is stored");
    assert!(auth.outlier, "fetched as an outlier");
    let stored = rig.row(&message.event_id).await.expect("stored");
    assert!(!stored.outlier, "the PDU is a regular event");
    let seen = rig.mock.seen();
    assert_eq!(seen.len(), 1, "one request");
    assert!(
        seen.first()
            .is_some_and(|request| request.uri.contains("event_auth")),
        "the auth chain was asked for"
    );
}

/// A PDU of a user banned in the current state, sent from before the ban, is soft-failed.
#[tokio::test]
async fn a_pdu_of_a_banned_sender_is_soft_failed() {
    let rig = Rig::new().await;
    let r = &rig.room;
    let ban = event(
        &rig.remote,
        &Spec::new(ALICE, MEMBER, Some(BOB), json!({"membership": "ban"}))
            .after(&[&r.bob_join])
            .authorised_by(&[&r.create, &r.levels, &r.alice_join, &r.bob_join]),
    );
    persist_accepted(&rig.state, &ban).await;
    let late = rig.bob_message("too late", &[&r.bob_join]);

    let outcome = rig.handle(&late).await;

    assert_eq!(outcome.result, Ok(()), "a soft-failed PDU is not an error");
    let row = rig.row(&late.event_id).await.expect("stored");
    assert!(row.soft_failed, "soft-failed");
    assert!(row.rejected_reason.is_none(), "not rejected");
    assert_eq!(
        rig.extremities().await,
        vec![ban.event_id.clone()],
        "the ban stays the one extremity"
    );
}

/// The lock of a room is held by one at a time, and other rooms are free.
#[tokio::test]
async fn a_room_is_locked_by_one_at_a_time() {
    let locks = RoomLocks::default();
    let held = locks.lock(ROOM).await;

    assert!(
        locks.lock(ROOM).now_or_never().is_none(),
        "the room is locked"
    );
    assert!(
        locks.lock("!other:remote.test").now_or_never().is_some(),
        "another room is free"
    );
    drop(held);
    assert!(
        locks.lock(ROOM).now_or_never().is_some(),
        "the room is free again"
    );
}

/// Persists a server ACL event with `content` that follows the room's last event.
async fn set_acl(rig: &Rig, content: Value) -> Pdu {
    let spec = rig.alice(
        "m.room.server_acl",
        Some(""),
        content,
        &[&rig.room.bob_join],
    );
    let acl = event(&rig.remote, &spec);
    persist_accepted(&rig.state, &acl).await;
    acl
}

/// A PDU of a server the room's ACL denies is dropped as `server ACL`, and not stored.
#[tokio::test]
async fn a_pdu_of_a_denied_server_is_dropped() {
    let rig = Rig::new().await;
    let acl = set_acl(&rig, json!({"allow": ["*"], "deny": ["*"]})).await;
    let message = rig.bob_message("hello", &[&acl]);

    let outcome = rig.handle(&message).await;

    assert_eq!(
        outcome,
        PduOutcome {
            event_id: message.event_id.clone(),
            result: Err("server ACL".to_owned()),
        },
        "refused under its own ID"
    );
    assert!(
        rig.row(&message.event_id).await.is_none(),
        "a dropped PDU is not stored"
    );
    assert!(rig.mock.seen().is_empty(), "nothing was fetched for it");
}

/// A PDU of a server the room's ACL does not deny is handled as usual.
#[tokio::test]
async fn a_pdu_of_a_server_the_acl_allows_is_accepted() {
    let rig = Rig::new().await;
    let acl = set_acl(&rig, json!({"allow": ["*"], "deny": ["evil.test"]})).await;
    let message = rig.bob_message("hello", &[&acl]);

    let outcome = rig.handle(&message).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
    assert!(
        rig.row(&message.event_id).await.is_some(),
        "the message is stored"
    );
}

/// A room without an ACL event lets every server's PDUs in.
#[tokio::test]
async fn a_room_without_an_acl_takes_every_pdu() {
    let rig = Rig::new().await;
    let message = rig.message("hello", &[&rig.room.bob_join]);

    let outcome = rig.handle(&message).await;

    assert_eq!(outcome.result, Ok(()), "accepted with no ACL in the room");
}

/// A message from another server is counted for a local member as soon as it is stored.
#[tokio::test]
async fn a_received_message_is_stored_with_the_local_members_push_actions() {
    let rig = Rig::new().await;
    let user = local_user(&rig.state.db, "local").await;
    let claimed = matrix_account::insert_new(&rig.state.db, user.id, "local")
        .await
        .expect("the claim writes");
    assert!(claimed, "the localpart was free");
    let message = rig.message("hello", &[&rig.room.bob_join]);

    let outcome = rig.handle(&message).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
    let local = format!("@local:{}", rig.state.config.matrix.server_name);
    let counts = matrix_push_action::unread_counts(&rig.state.db, &local, &[ROOM.to_owned()])
        .await
        .expect("the counts read");
    let totals: Vec<(i64, i64)> = counts
        .iter()
        .map(|row| (row.notification_count, row.highlight_count))
        .collect();
    assert_eq!(totals, [(1, 0)], "one notification, no job run");
}
