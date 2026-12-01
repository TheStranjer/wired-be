//! Tests of the redactions [`persist_event`] applies.

use super::*;
use crate::{
    matrix::{
        events::{
            client_format::{EventRef, SerializeContext, to_client_event},
            redaction::REDACTION,
        },
        signing::to_canonical_object,
    },
    models::matrix_redaction,
};

/// A user of another server.
const EVE: &str = "@eve:other.test";

/// A redaction of `target` by `sender`, built for the room.
async fn redaction(room: &Room, sender: &str, target: &str) -> Pdu {
    build_event(
        &room.state,
        &CLOCK,
        &BuildRequest {
            room_id: &room.id,
            sender,
            event_type: REDACTION,
            state_key: None,
            content: &json!({"reason": "spam"}),
            redacts: Some(target),
        },
    )
    .await
    .expect("the redaction builds")
}

/// The redaction that marks the stored event `event_id`, if any.
async fn redacted_by(room: &Room, event_id: &str) -> Option<String> {
    matrix_event::get(&room.state.db, event_id)
        .await
        .expect("the event reads")
        .expect("the event is stored")
        .redacted_by
}

/// Gives `user` the power level `level` in the room, as Alice.
async fn give_power(room: &Room, user: &str, level: i64) {
    let levels = room
        .send(
            ALICE,
            "m.room.power_levels",
            Some(""),
            &json!({"users": {ALICE: 100, user: level}}),
        )
        .await;
    room.accept(&levels).await;
}

/// The PDU as plain JSON.
fn json_of(pdu: &Pdu) -> Value {
    serde_json::to_value(&pdu.json).expect("the PDU is JSON")
}

/// Persists `pdu` into a room of version `version` and checks it was accepted.
async fn accept_in(state: &AppState, version: SupportedRoomVersion, pdu: &Pdu) {
    let outcome = persist_event(state, version, pdu, PersistOptions::default())
        .await
        .expect("the event persists");
    let (_position, verdict) = stored(outcome);
    assert_eq!(verdict, Verdict::Accepted, "{} is accepted", pdu.event_id);
}

#[tokio::test]
async fn a_user_redacts_their_own_message() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, "oops").await;
    room.accept(&message).await;

    let redact = redaction(&room, ALICE, &message.event_id).await;
    room.accept(&redact).await;

    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        Some(redact.event_id.clone()),
        "the message is marked"
    );
    assert_eq!(redacted_by(&room, &redact.event_id).await, None, "itself");
}

#[tokio::test]
async fn a_redaction_by_a_user_of_the_same_server_applies() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.bob_joins().await;
    let message = room.message(ALICE, "hello").await;
    room.accept(&message).await;

    let redact = redaction(&room, BOB, &message.event_id).await;
    room.accept(&redact).await;

    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        Some(redact.event_id),
        "the same server's rule"
    );
}

#[tokio::test]
async fn a_redaction_from_another_server_needs_power() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(EVE).await;
    let message = room.message(ALICE, "hello").await;
    room.accept(&message).await;

    let without = redaction(&room, EVE, &message.event_id).await;
    room.accept(&without).await;
    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        None,
        "no power, no effect"
    );

    give_power(&room, EVE, 50).await;
    let with = redaction(&room, EVE, &message.event_id).await;
    room.accept(&with).await;
    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        Some(with.event_id),
        "level 50 reaches the default redact level"
    );
}

#[tokio::test]
async fn the_rooms_redact_level_is_the_bar() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(EVE).await;
    let levels = room
        .send(
            ALICE,
            "m.room.power_levels",
            Some(""),
            &json!({"users": {ALICE: 100, EVE: 50}, "redact": 80}),
        )
        .await;
    room.accept(&levels).await;
    let message = room.message(ALICE, "hello").await;
    room.accept(&message).await;

    let redact = redaction(&room, EVE, &message.event_id).await;
    room.accept(&redact).await;

    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        None,
        "50 is below the redact level of 80"
    );
}

#[tokio::test]
async fn a_version_eleven_redaction_names_its_target_in_the_content() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, "hello").await;
    room.accept(&message).await;

    let redact = redaction(&room, ALICE, &message.event_id).await;
    room.accept(&redact).await;

    let pdu = json_of(&redact);
    assert_eq!(
        pdu["content"]["redacts"],
        json!(message.event_id),
        "content"
    );
    assert_eq!(pdu["content"]["reason"], "spam", "the reason stays");
    assert!(pdu.get("redacts").is_none(), "no top-level redacts");
    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        Some(redact.event_id),
        "the target is marked"
    );
}

#[tokio::test]
async fn a_version_ten_redaction_names_its_target_at_the_top_level() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app(db.pool());
    let v10 = SupportedRoomVersion::V10;
    let create = build_create_event(&key(), &CLOCK, v10, ALICE, &json!({}))
        .expect("the create event builds");
    let room = Room {
        id: create.room_id.clone(),
        alice_join: String::new(),
        state,
    };
    accept_in(&room.state, v10, &create).await;
    let join = room
        .send(
            ALICE,
            "m.room.member",
            Some(ALICE),
            &json!({"membership": "join"}),
        )
        .await;
    accept_in(&room.state, v10, &join).await;
    let message = room.message(ALICE, "hello").await;
    accept_in(&room.state, v10, &message).await;

    let redact = redaction(&room, ALICE, &message.event_id).await;
    accept_in(&room.state, v10, &redact).await;

    let pdu = json_of(&redact);
    assert_eq!(pdu["redacts"], json!(message.event_id), "top level");
    assert!(
        pdu["content"].get("redacts").is_none(),
        "not in the content"
    );
    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        Some(redact.event_id),
        "the target is marked"
    );
}

#[tokio::test]
async fn a_redaction_of_an_unknown_event_is_applied_when_it_arrives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, "late").await;
    let redact = redaction(&room, ALICE, &message.event_id).await;

    room.accept(&redact).await;
    assert_eq!(
        matrix_redaction::pending_for(&room.state.db, &message.event_id)
            .await
            .expect("the pending redaction reads"),
        Some(redact.event_id.clone()),
        "the redaction waits for its target"
    );

    room.accept(&message).await;
    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        Some(redact.event_id),
        "the target is marked as it arrives"
    );
    assert_eq!(
        matrix_redaction::pending_for(&room.state.db, &message.event_id)
            .await
            .expect("the pending redaction reads"),
        None,
        "nothing is pending any more"
    );
}

#[tokio::test]
async fn a_pending_redaction_without_power_is_dropped_when_the_target_arrives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.remote_joins(EVE).await;
    let message = room.message(ALICE, "late").await;
    let redact = redaction(&room, EVE, &message.event_id).await;

    room.accept(&redact).await;
    room.accept(&message).await;

    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        None,
        "another server without power"
    );
    assert_eq!(
        matrix_redaction::pending_for(&room.state.db, &message.event_id)
            .await
            .expect("the pending redaction reads"),
        None,
        "the pending row is gone"
    );
}

#[tokio::test]
async fn a_redaction_naming_an_event_of_another_room_is_ignored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let other = Room::on(room.state.clone()).await;
    let message = room.message(ALICE, "here").await;
    room.accept(&message).await;

    let redact = redaction(&other, ALICE, &message.event_id).await;
    other.accept(&redact).await;

    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        None,
        "another room's redaction has no effect"
    );
}

#[tokio::test]
async fn a_pending_redaction_from_another_room_is_ignored_on_arrival() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let other = Room::on(room.state.clone()).await;
    let message = room.message(ALICE, "late").await;
    let redact = redaction(&other, ALICE, &message.event_id).await;

    other.accept(&redact).await;
    room.accept(&message).await;

    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        None,
        "the room does not match"
    );
}

#[tokio::test]
async fn a_rejected_redaction_has_no_effect_and_is_not_pending() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, "hello").await;
    room.accept(&message).await;
    let unknown = room.message(ALICE, "never sent").await;

    let from_outsider = redaction(&room, CAROL, &message.event_id).await;
    let (_first_position, first_verdict) = stored(persist(&room.state, &from_outsider).await);
    assert!(
        matches!(first_verdict, Verdict::Rejected { .. }),
        "a non-member is rejected: {first_verdict:?}"
    );
    let of_unknown = redaction(&room, CAROL, &unknown.event_id).await;
    let (_second_position, second_verdict) = stored(persist(&room.state, &of_unknown).await);
    assert!(
        matches!(second_verdict, Verdict::Rejected { .. }),
        "{second_verdict:?}"
    );

    assert_eq!(redacted_by(&room, &message.event_id).await, None, "known");
    assert_eq!(
        matrix_redaction::pending_for(&room.state.db, &unknown.event_id)
            .await
            .expect("the pending redaction reads"),
        None,
        "unknown"
    );
}

#[tokio::test]
async fn the_create_event_cannot_be_redacted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let create = room
        .current("m.room.create", "")
        .await
        .expect("the room has a create event");

    let redact = redaction(&room, ALICE, &create).await;
    room.accept(&redact).await;

    assert_eq!(redacted_by(&room, &create).await, None, "protected");
}

#[tokio::test]
async fn a_redacted_state_event_stays_in_the_state_with_redacted_content() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let topic = room
        .send(
            ALICE,
            "m.room.topic",
            Some(""),
            &json!({"topic": "secret plans"}),
        )
        .await;
    room.accept(&topic).await;

    let redact = redaction(&room, ALICE, &topic.event_id).await;
    room.accept(&redact).await;

    assert_eq!(
        room.current("m.room.topic", "").await,
        Some(topic.event_id.clone()),
        "the slot still holds the event"
    );
    let stored_topic = room.row(&topic).await;
    assert_eq!(stored_topic.redacted_by, Some(redact.event_id.clone()));
    let redaction_row = room.row(&redact).await;
    let topic_pdu = to_canonical_object(&stored_topic.json).expect("an object");
    let redaction_pdu = to_canonical_object(&redaction_row.json).expect("an object");
    let served = to_client_event(
        &topic_pdu,
        SerializeContext {
            event_id: &topic.event_id,
            room_id: &room.id,
            room_version: SupportedRoomVersion::V11,
            now_ms: NOW,
            requesting_device: None,
            transaction: None,
            previous_state: None,
            membership: None,
            redaction: Some(EventRef {
                event_id: &redact.event_id,
                pdu: &redaction_pdu,
            }),
            bundled_aggregations: None,
        },
    );
    assert_eq!(served["content"], json!({}), "the topic is gone");
    assert_eq!(served["state_key"], "", "still a state event");
    assert_eq!(
        served["unsigned"]["redacted_because"]["event_id"],
        json!(redact.event_id),
        "the redaction is named"
    );
}

#[tokio::test]
async fn the_first_redaction_of_an_event_stays() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, "hello").await;
    room.accept(&message).await;
    let first = redaction(&room, ALICE, &message.event_id).await;
    room.accept(&first).await;

    let second = redaction(&room, ALICE, &message.event_id).await;
    room.accept(&second).await;

    assert_eq!(
        redacted_by(&room, &message.event_id).await,
        Some(first.event_id),
        "the first redaction is kept"
    );
}
