//! Tests of the log lines the persist pipeline writes: one per outcome, no content.

use tracing::Level;

use super::*;
use crate::matrix::telemetry::{
    TARGET,
    capture::{Capture, Captured},
};

/// A message body and topic that must never reach a log line.
const SECRET: &str = "s3cret-event-content";

/// The pipeline's lines out of everything `logged`, oldest first.
fn pipeline(logged: Vec<Captured>) -> Vec<Captured> {
    logged
        .into_iter()
        .filter(|line| line.target == TARGET)
        .collect()
}

/// The `event_persisted` lines for `event_id` among `lines`.
fn persisted_lines(lines: &[Captured], event_id: &str) -> Vec<Captured> {
    lines
        .iter()
        .filter(|line| {
            line.field("message") == Some("event_persisted")
                && line.field("event_id") == Some(event_id)
        })
        .cloned()
        .collect()
}

/// The lines among `lines` whose message is `message`.
fn lines_named(lines: &[Captured], message: &str) -> Vec<Captured> {
    lines
        .iter()
        .filter(|line| line.field("message") == Some(message))
        .cloned()
        .collect()
}

/// Checks no field of any of `lines` holds `SECRET`.
fn assert_no_secret(lines: &[Captured]) {
    for line in lines {
        assert!(
            line.fields.values().all(|value| !value.contains(SECRET)),
            "the content leaked into {line:?}"
        );
    }
}

#[tokio::test]
async fn an_accepted_event_logs_one_info_line_without_its_content() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, SECRET).await;
    let recorder = Capture::start();
    room.accept(&message).await;
    let logged = pipeline(recorder.finish());
    let lines = persisted_lines(&logged, &message.event_id);
    let [first] = lines.as_slice() else {
        panic!("one line, got {lines:?}");
    };
    assert_eq!(first.level, Level::INFO, "accepted is info");
    assert_eq!(first.field("outcome"), Some("accepted"), "the outcome");
    assert_eq!(first.field("reason"), Some(""), "no reason");
    assert_eq!(first.field("room_id"), Some(room.id.as_str()), "the room");
    assert_eq!(
        first.field("event_type"),
        Some("m.room.message"),
        "the type"
    );
    assert_eq!(first.field("sender"), Some(ALICE), "the sender");
    assert_eq!(first.field("origin"), Some(SERVER), "the origin");
    assert!(first.field("elapsed_ms").is_some(), "the time taken");
    assert_no_secret(&logged);
}

#[tokio::test]
async fn a_rejected_event_logs_a_warning_with_its_reason() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let topic = room
        .send(BOB, "m.room.topic", Some(""), &json!({"topic": SECRET}))
        .await;
    let recorder = Capture::start();
    let outcome = persist(&room.state, &topic).await;
    let logged = pipeline(recorder.finish());
    let (_position, verdict) = stored(outcome);
    let lines = persisted_lines(&logged, &topic.event_id);
    let [first] = lines.as_slice() else {
        panic!("one line, got {lines:?}");
    };
    assert_eq!(first.level, Level::WARN, "rejected is warn");
    assert_eq!(first.field("outcome"), Some("rejected"), "the outcome");
    assert_eq!(
        first.field("reason"),
        verdict.reason(),
        "the stored reason is the logged one"
    );
    assert_eq!(first.field("sender"), Some(BOB), "the sender");
    assert_no_secret(&logged);
}

#[tokio::test]
async fn a_soft_failed_event_logs_a_warning() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    room.bob_joins().await;
    let message = room.message(BOB, SECRET).await;
    let ban = room
        .send(
            ALICE,
            "m.room.member",
            Some(BOB),
            &json!({"membership": "ban"}),
        )
        .await;
    room.accept(&ban).await;
    let recorder = Capture::start();
    let outcome = persist(&room.state, &message).await;
    let logged = pipeline(recorder.finish());
    let (_position, verdict) = stored(outcome);
    let lines = persisted_lines(&logged, &message.event_id);
    let [first] = lines.as_slice() else {
        panic!("one line, got {lines:?}");
    };
    assert_eq!(first.level, Level::WARN, "soft-failed is warn");
    assert_eq!(first.field("outcome"), Some("soft_failed"), "the outcome");
    assert_eq!(first.field("reason"), verdict.reason(), "the reason");
    assert_no_secret(&logged);
}

#[tokio::test]
async fn a_duplicate_logs_a_debug_line_after_the_first_persist() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let message = room.message(ALICE, SECRET).await;
    let recorder = Capture::start();
    room.accept(&message).await;
    let again = persist(&room.state, &message).await;
    let logged = pipeline(recorder.finish());
    assert_eq!(again, PersistOutcome::AlreadyKnown, "the second persist");
    let lines = persisted_lines(&logged, &message.event_id);
    let duplicates: Vec<&Captured> = lines
        .iter()
        .filter(|line| line.field("outcome") == Some("duplicate"))
        .collect();
    let [duplicate] = duplicates.as_slice() else {
        panic!("one duplicate line, got {lines:?}");
    };
    assert_eq!(duplicate.level, Level::DEBUG, "duplicates are debug");
    assert_eq!(duplicate.field("reason"), Some(""), "no reason");
    assert_eq!(
        lines.last().map(|line| line.field("outcome")),
        Some(Some("duplicate")),
        "the duplicate is the last line of the event"
    );
    assert_no_secret(&logged);
}

#[tokio::test]
async fn an_unknown_prev_event_logs_the_missing_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let mut orphan = room.message(ALICE, SECRET).await;
    orphan.prev_events = vec!["$ghost".to_owned()];
    let recorder = Capture::start();
    let result = persist_event(
        &room.state,
        SupportedRoomVersion::V11,
        &orphan,
        PersistOptions::default(),
    )
    .await;
    let logged = pipeline(recorder.finish());
    let error = result.expect_err("the prev event is unknown");
    assert!(
        matches!(error, AppError::Conflict(_)),
        "a conflict: {error:?}"
    );
    let lines = lines_named(&logged, "missing_prev_state");
    let [first] = lines.as_slice() else {
        panic!("one line, got {lines:?}");
    };
    assert_eq!(first.field("room_id"), Some(room.id.as_str()), "the room");
    assert_eq!(
        first.field("event_id"),
        Some(orphan.event_id.as_str()),
        "the event"
    );
    assert_eq!(first.field("missing"), Some("$ghost"), "the missing prev");
    assert!(
        persisted_lines(&logged, &orphan.event_id).is_empty(),
        "nothing was persisted, so no outcome line"
    );
    assert_no_secret(&logged);
}

#[tokio::test]
async fn a_fork_logs_the_state_resolution() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let left = room
        .send(ALICE, "m.room.topic", Some(""), &json!({"topic": "left"}))
        .await;
    let right = room
        .send(ALICE, "m.room.topic", Some(""), &json!({"topic": "right"}))
        .await;
    room.accept(&left).await;
    let recorder = Capture::start();
    room.accept(&right).await;
    let logged = pipeline(recorder.finish());
    let lines = lines_named(&logged, "state_resolved");
    let [first] = lines.as_slice() else {
        panic!("one line, got {lines:?}");
    };
    assert_eq!(first.level, Level::INFO, "info");
    assert_eq!(first.field("room_id"), Some(room.id.as_str()), "the room");
    assert_eq!(first.field("inputs"), Some("2"), "the two forks");
    assert_eq!(first.field("conflicted"), Some("1"), "the topic");
    assert!(first.field("elapsed_ms").is_some(), "the time taken");
}
