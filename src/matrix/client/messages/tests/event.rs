//! Tests of `GET /v3/rooms/{roomId}/event/{eventId}`.

use axum::http::StatusCode;

use super::support::{ROOM, Timeline, assert_error, get, scene};

/// The path of event `$name` of `room`.
fn path(room: &str, name: &str) -> String {
    format!("/v3/rooms/{room}/event/${name}")
}

#[tokio::test]
async fn a_visible_event_is_returned_as_a_client_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let sent = scene.timeline.message("m1", &scene.alice.mxid).await;

    let answer = get(&scene.state, &path(ROOM, "m1"), Some(&scene.alice.token)).await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(answer.1["event_id"], "$m1", "the event id");
    assert_eq!(answer.1["room_id"], ROOM, "the room");
    assert_eq!(answer.1["type"], "m.room.message", "the type");
    assert_eq!(answer.1["sender"], scene.alice.mxid, "the sender");
    assert_eq!(answer.1["content"]["body"], "m1", "the content");
    assert_eq!(
        answer.1["origin_server_ts"], sent.origin_server_ts,
        "the timestamp"
    );
    assert!(
        answer.1["unsigned"]["age"].is_number(),
        "the age is computed"
    );
    assert!(
        answer.1.get("depth").is_none(),
        "federation fields are dropped"
    );
}

#[tokio::test]
async fn a_state_event_carries_its_state_key() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool()).await;

    let answer = get(
        &scene.state,
        &path(ROOM, "alice_join"),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(answer.1["state_key"], scene.alice.mxid, "the state key");
    assert_eq!(answer.1["content"]["membership"], "join", "the membership");
}

#[tokio::test]
async fn shared_history_opens_to_a_user_who_joins() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _sent = scene.timeline.message("m1", &scene.alice.mxid).await;

    let before = get(&scene.state, &path(ROOM, "m1"), Some(&scene.bob.token)).await;
    let _join = scene
        .timeline
        .member("bob_join", &scene.bob.mxid, "join")
        .await;
    let after = get(&scene.state, &path(ROOM, "m1"), Some(&scene.bob.token)).await;

    assert_error(&before, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(after.0, StatusCode::OK, "visible once joined: {}", after.1);
    assert_eq!(after.1["event_id"], "$m1", "the event");
}

#[tokio::test]
async fn an_event_hidden_by_history_visibility_is_a_404() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _setting = scene
        .timeline
        .visibility("vis", &scene.alice.mxid, "joined")
        .await;
    let _early = scene.timeline.message("early", &scene.alice.mxid).await;
    let _join = scene
        .timeline
        .member("carol_join", &scene.carol.mxid, "join")
        .await;
    let _late = scene.timeline.message("late", &scene.alice.mxid).await;

    let early = get(&scene.state, &path(ROOM, "early"), Some(&scene.carol.token)).await;
    let late = get(&scene.state, &path(ROOM, "late"), Some(&scene.carol.token)).await;
    let to_alice = get(&scene.state, &path(ROOM, "early"), Some(&scene.alice.token)).await;

    assert_error(&early, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(late.0, StatusCode::OK, "sent while joined: {}", late.1);
    assert_eq!(
        to_alice.0,
        StatusCode::OK,
        "the room's own member: {}",
        to_alice.1
    );
}

#[tokio::test]
async fn missing_hidden_and_wrong_room_events_answer_alike() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _setting = scene
        .timeline
        .visibility("vis", &scene.alice.mxid, "joined")
        .await;
    let _secret = scene.timeline.message("secret", &scene.alice.mxid).await;
    let _other = Timeline::new(db.pool(), "!other:example.test", &scene.alice.mxid).await;
    let token = Some(scene.bob.token.as_str());

    let hidden = get(&scene.state, &path(ROOM, "secret"), token).await;
    let missing = get(&scene.state, &path(ROOM, "nothing"), token).await;
    let elsewhere = get(
        &scene.state,
        &path("!other:example.test", "secret"),
        Some(&scene.alice.token),
    )
    .await;

    assert_error(&hidden, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(hidden, missing, "a hidden event is an unknown one");
    assert_eq!(
        hidden, elsewhere,
        "an event of another room is an unknown one"
    );
}

#[tokio::test]
async fn rejected_and_soft_failed_events_are_a_404() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _one = scene.timeline.message("bad", &scene.alice.mxid).await;
    let _two = scene.timeline.message("soft", &scene.alice.mxid).await;
    sqlx::query("UPDATE matrix_events SET rejected_reason = 'auth' WHERE event_id = '$bad'")
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the event is rejected");
    sqlx::query("UPDATE matrix_events SET soft_failed = true WHERE event_id = '$soft'")
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the event is soft-failed");

    let bad = get(&scene.state, &path(ROOM, "bad"), Some(&scene.alice.token)).await;
    let soft = get(&scene.state, &path(ROOM, "soft"), Some(&scene.alice.token)).await;

    assert_error(&bad, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_error(&soft, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

#[tokio::test]
async fn a_redacted_event_is_pruned_with_its_redaction() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _target = scene.timeline.message("target", &scene.alice.mxid).await;
    let _redaction = scene.timeline.message("redaction", &scene.alice.mxid).await;
    sqlx::query("UPDATE matrix_events SET redacted_by = '$redaction' WHERE event_id = '$target'")
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the event is redacted");

    let answer = get(
        &scene.state,
        &path(ROOM, "target"),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(
        answer.1["content"],
        serde_json::json!({}),
        "the body is gone"
    );
    assert_eq!(
        answer.1["unsigned"]["redacted_because"]["event_id"], "$redaction",
        "the redaction is named"
    );
}

#[tokio::test]
async fn an_event_needs_an_access_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool()).await;

    let answer = get(&scene.state, &path(ROOM, "alice_join"), None).await;

    assert_error(&answer, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}
