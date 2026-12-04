//! Tests of the idempotence of client transactions: concurrent retries and the order of records.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::{
    super::{
        build_and_persist, build_checked,
        tests::{
            Signed, account, call, make_room, message_count, quiet_state, send, signed, text,
            txn_count, user,
        },
    },
    persist_recorded,
};
use crate::{
    matrix::events::{
        builder::BuildRequest,
        clock::SystemEventClock,
        render::{Requester, render_events_for},
    },
    models::{
        matrix_event,
        matrix_event_txn::{self, NewTxn, TxnKey, send_scope},
    },
    state::AppState,
};

/// The failsafe around concurrent requests.
const FAILSAFE: Duration = Duration::from_secs(60);

/// A request to send `content` to `room_id` as `sender`.
const fn message<'a>(room_id: &'a str, sender: &'a str, content: &'a Value) -> BuildRequest<'a> {
    BuildRequest {
        room_id,
        sender,
        event_type: "m.room.message",
        state_key: None,
        content,
        redacts: None,
    }
}

/// The transaction `t1` of `who` at `scope`.
fn key<'a>(who: &'a Signed, scope: &'a str) -> TxnKey<'a> {
    TxnKey {
        user_id: &who.user_id,
        device_id: &who.device_id,
        scope,
        txn_id: "t1",
    }
}

/// The answers to the same request sent four times at once.
async fn four_at_once(
    state: &AppState,
    who: &Signed,
    path: &str,
    body: &Value,
) -> [(StatusCode, Value); 4] {
    let request = || call(state, "PUT", path, &who.bearer, body);
    let all = async { tokio::join!(request(), request(), request(), request()) };
    timeout(FAILSAFE, all)
        .await
        .expect("the retries finish")
        .into()
}

/// The one event ID all of `answers` give.
fn only_event_id(answers: &[(StatusCode, Value)]) -> String {
    let (status, first) = answers.first().expect("an answer");
    assert_eq!(*status, StatusCode::OK, "answered: {first}");
    for (other_status, other) in answers {
        assert_eq!((other_status, other), (status, first), "the same answer");
    }
    first["event_id"].as_str().expect("an event_id").to_owned()
}

#[tokio::test]
async fn concurrent_retries_of_a_send_store_one_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "idm_send").await;
    let room = make_room(&state, &alice).await;
    let path = format!("/v3/rooms/{room}/send/m.room.message/t1");

    let answers = four_at_once(&state, &alice, &path, &text("once")).await;

    let event_id = only_event_id(&answers);
    assert_eq!(message_count(&state, &room).await, 1, "one message");
    let stored = matrix_event::get(&state.db, &event_id)
        .await
        .expect("the read")
        .expect("the answered event is stored");
    assert_eq!(stored.json["content"]["body"], "once", "with that body");
    assert_eq!(txn_count(&state).await, 1, "one transaction");
}

#[tokio::test]
async fn concurrent_retries_of_a_redaction_store_one_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "idm_redact").await;
    let room = make_room(&state, &alice).await;
    let (_status, sent) = send(&state, &alice, &room, "m1", &text("oops")).await;
    let target = sent["event_id"].as_str().expect("an event_id");
    let path = format!("/v3/rooms/{room}/redact/{target}/r1");

    let answers = four_at_once(&state, &alice, &path, &json!({})).await;

    let event_id = only_event_id(&answers);
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT event_id FROM matrix_events
          WHERE room_id = $1 AND \"type\" = 'm.room.redaction'",
    )
    .bind(&room)
    .fetch_all(&state.db)
    .await
    .expect("the events");
    assert_eq!(stored, [event_id], "one redaction, the answered one");
    assert_eq!(txn_count(&state).await, 2, "the send and the redaction");
}

#[tokio::test]
async fn devices_sharing_a_transaction_id_at_once_each_send() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let account = account(db.pool(), "idm_devices").await;
    let phone = signed(db.pool(), &state, &account, "idm_devices", "PHONE").await;
    let laptop = signed(db.pool(), &state, &account, "idm_devices", "LAPTOP").await;
    let room = make_room(&state, &phone).await;
    let content = text("both");

    let both = async {
        tokio::join!(
            send(&state, &phone, &room, "t1", &content),
            send(&state, &laptop, &room, "t1", &content),
        )
    };
    let (from_phone, from_laptop) = timeout(FAILSAFE, both).await.expect("both finish");

    assert_eq!(from_phone.0, StatusCode::OK, "phone: {}", from_phone.1);
    assert_eq!(from_laptop.0, StatusCode::OK, "laptop: {}", from_laptop.1);
    assert_ne!(from_phone.1, from_laptop.1, "two events");
    assert_eq!(message_count(&state, &room).await, 2, "both were stored");
}

#[tokio::test]
async fn a_persisted_event_already_renders_with_its_transaction_id() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "idm_render").await;
    let room = make_room(&state, &alice).await;
    let scope = send_scope(&room, "m.room.message");
    let content = text("echo");

    let event_id = build_and_persist(
        &state,
        &SystemEventClock,
        &message(&room, &alice.user_id, &content),
        Some(&key(&alice, &scope)),
    )
    .await
    .expect("the event is sent");

    let stored = matrix_event::get(&state.db, &event_id)
        .await
        .expect("the read")
        .expect("the event is stored");
    let mut conn = state.db.acquire().await.expect("a connection");
    let requester = Requester {
        user_id: &alice.user_id,
        device_id: &alice.device_id,
    };
    let rendered = render_events_for(&mut conn, requester, &[stored], 0)
        .await
        .expect("renders");
    let event = rendered.first().expect("one event");
    assert_eq!(event["unsigned"]["transaction_id"], "t1", "{event}");
}

#[tokio::test]
async fn a_refused_event_takes_its_record_back() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "idm_host").await;
    let bob = user(db.pool(), &state, "idm_outsider").await;
    let room = make_room(&state, &alice).await;
    let scope = send_scope(&room, "m.room.message");
    let content = text("let me in");

    let refused = build_and_persist(
        &state,
        &SystemEventClock,
        &message(&room, &bob.user_id, &content),
        Some(&key(&bob, &scope)),
    )
    .await;
    let refusal = refused.expect_err("bob is not in the room");
    assert_eq!(refusal.status, StatusCode::FORBIDDEN, "{refusal:?}");
    assert_eq!(txn_count(&state).await, 0, "no record is left");

    let (status, answer) = send(&state, &bob, &room, "t1", &content).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "the endpoint: {answer}");
    assert_eq!(txn_count(&state).await, 0, "nor by the endpoint");
    assert_eq!(message_count(&state, &room).await, 0, "nothing was sent");
}

#[tokio::test]
async fn a_failed_persist_takes_its_record_back() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "idm_broken").await;
    let room = make_room(&state, &alice).await;
    let scope = send_scope(&room, "m.room.message");
    let content = text("lost");
    let mut pdu = build_checked(
        &state,
        &SystemEventClock,
        &message(&room, &alice.user_id, &content),
    )
    .await
    .expect("the event builds");
    pdu.prev_events = vec!["$unknown".to_owned()];

    let failed = persist_recorded(&state, Some(&key(&alice, &scope)), &pdu, |_outcome| {
        Ok(String::new())
    })
    .await;

    let failure = failed.expect_err("the prev event is unknown");
    assert_ne!(failure.status, StatusCode::OK, "{failure:?}");
    assert_eq!(txn_count(&state).await, 0, "no record is left");
}

#[tokio::test]
async fn a_record_left_without_its_event_does_not_answer_a_retry() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "idm_cut").await;
    let room = make_room(&state, &alice).await;
    let scope = send_scope(&room, "m.room.message");
    let written = matrix_event_txn::insert(
        &state.db,
        &NewTxn {
            user_id: &alice.user_id,
            device_id: &alice.device_id,
            txn_id: "t1",
            event_id: "$never-stored",
            inserted_at: chrono::Utc::now(),
            scope: &scope,
        },
    )
    .await
    .expect("insert");
    assert!(written, "the leftover row");

    let (status, answer) = send(&state, &alice, &room, "t1", &text("retry")).await;

    assert_eq!(status, StatusCode::OK, "sent: {answer}");
    assert_ne!(answer["event_id"], "$never-stored", "a real event");
    assert_eq!(message_count(&state, &room).await, 1, "it was stored");
}
