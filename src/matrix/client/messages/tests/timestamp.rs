//! Tests of `GET /v1/rooms/{roomId}/timestamp_to_event`.

use axum::http::StatusCode;
use serde_json::json;

use super::support::{ROOM, START_TS, TS_STEP, Timeline, assert_error, get, scene};

/// The path of a lookup in `room`, with `query`.
fn path(room: &str, query: &str) -> String {
    format!("/v1/rooms/{room}/timestamp_to_event?{query}")
}

#[tokio::test]
async fn forward_finds_the_first_event_at_or_after_the_timestamp() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _m1 = scene.timeline.message("m1", &scene.alice.mxid).await;
    let m2 = scene.timeline.message("m2", &scene.alice.mxid).await;
    let _m3 = scene.timeline.message("m3", &scene.alice.mxid).await;
    let token = Some(scene.alice.token.as_str());
    let at = m2.origin_server_ts;

    let exact = get(&scene.state, &path(ROOM, &format!("dir=f&ts={at}")), token).await;
    let between = get(
        &scene.state,
        &path(ROOM, &format!("dir=f&ts={}", at - 1)),
        token,
    )
    .await;
    let after = get(
        &scene.state,
        &path(ROOM, &format!("dir=f&ts={}", at + 1)),
        token,
    )
    .await;

    assert_eq!(exact.0, StatusCode::OK, "{}", exact.1);
    assert_eq!(
        exact.1,
        json!({"event_id": "$m2", "origin_server_ts": at}),
        "an event stamped exactly ts counts"
    );
    assert_eq!(between.1["event_id"], "$m2", "the next one up");
    assert_eq!(after.1["event_id"], "$m3", "the one after that");
}

#[tokio::test]
async fn backward_finds_the_last_event_at_or_before_the_timestamp() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _m1 = scene.timeline.message("m1", &scene.alice.mxid).await;
    let m2 = scene.timeline.message("m2", &scene.alice.mxid).await;
    let _m3 = scene.timeline.message("m3", &scene.alice.mxid).await;
    let token = Some(scene.alice.token.as_str());
    let at = m2.origin_server_ts;

    let exact = get(&scene.state, &path(ROOM, &format!("dir=b&ts={at}")), token).await;
    let between = get(
        &scene.state,
        &path(ROOM, &format!("dir=b&ts={}", at + 1)),
        token,
    )
    .await;
    let before = get(
        &scene.state,
        &path(ROOM, &format!("dir=b&ts={}", at - 1)),
        token,
    )
    .await;

    assert_eq!(exact.0, StatusCode::OK, "{}", exact.1);
    assert_eq!(
        exact.1,
        json!({"event_id": "$m2", "origin_server_ts": at}),
        "an event stamped exactly ts counts"
    );
    assert_eq!(between.1["event_id"], "$m2", "the next one down");
    assert_eq!(before.1["event_id"], "$m1", "the one before that");
}

#[tokio::test]
async fn the_ends_of_the_room_are_found_and_beyond_them_is_a_404() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let last = scene.timeline.message("m1", &scene.alice.mxid).await;
    let token = Some(scene.alice.token.as_str());
    let end = last.origin_server_ts;

    let first = get(&scene.state, &path(ROOM, "dir=f&ts=0"), token).await;
    let newest = get(
        &scene.state,
        &path(ROOM, &format!("dir=b&ts={}", i64::MAX)),
        token,
    )
    .await;
    let past_the_end = get(
        &scene.state,
        &path(ROOM, &format!("dir=f&ts={}", end + 1)),
        token,
    )
    .await;
    let before_the_start = get(
        &scene.state,
        &path(ROOM, &format!("dir=b&ts={}", START_TS - 1)),
        token,
    )
    .await;

    assert_eq!(first.1["event_id"], "$create", "the room's first event");
    assert_eq!(first.1["origin_server_ts"], START_TS, "its timestamp");
    assert_eq!(newest.1["event_id"], "$m1", "the room's last event");
    assert_error(&past_the_end, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_error(&before_the_start, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

#[tokio::test]
async fn events_of_other_rooms_are_not_candidates() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut other = Timeline::new(db.pool(), "!other:example.test", "@x:example.test").await;
    let _stray = other.message("stray", "@x:example.test").await;
    let scene = scene(db.pool()).await;

    let answer = get(
        &scene.state,
        &path(ROOM, &format!("dir=f&ts={START_TS}")),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(
        answer.1["event_id"], "$create",
        "this room's event, not $stray"
    );
}

#[tokio::test]
async fn events_the_caller_cannot_see_are_skipped() {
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
    let carol = Some(scene.carol.token.as_str());
    let alice = Some(scene.alice.token.as_str());
    let early_ts = START_TS + 3 * TS_STEP;

    let forward = get(
        &scene.state,
        &path(ROOM, &format!("dir=f&ts={early_ts}")),
        carol,
    )
    .await;
    let backward = get(
        &scene.state,
        &path(ROOM, &format!("dir=b&ts={early_ts}")),
        carol,
    )
    .await;
    let to_alice = get(
        &scene.state,
        &path(ROOM, &format!("dir=b&ts={early_ts}")),
        alice,
    )
    .await;

    assert_eq!(
        forward.1["event_id"], "$carol_join",
        "$early is hidden, so the next event carol may see"
    );
    assert_eq!(
        backward.1["event_id"], "$alice_join",
        "$early and the setting are hidden; what was shared before them is not"
    );
    assert_eq!(to_alice.1["event_id"], "$early", "alice sees it");
}

#[tokio::test]
async fn a_user_who_cannot_read_the_room_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool()).await;
    let token = Some(scene.bob.token.as_str());

    let forward = get(&scene.state, &path(ROOM, "dir=f&ts=0"), token).await;
    let backward = get(
        &scene.state,
        &path(ROOM, &format!("dir=b&ts={}", i64::MAX)),
        token,
    )
    .await;

    assert_error(&forward, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_error(&backward, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

#[tokio::test]
async fn a_world_readable_room_can_be_searched_by_anyone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _setting = scene
        .timeline
        .visibility("open", &scene.alice.mxid, "world_readable")
        .await;
    let token = Some(scene.bob.token.as_str());

    let forward = get(&scene.state, &path(ROOM, "dir=f&ts=0"), token).await;

    assert_eq!(forward.0, StatusCode::OK, "{}", forward.1);
    assert_eq!(
        forward.1["event_id"], "$open",
        "bob sees from the event that opened the room: older ones were shared"
    );
}

#[tokio::test]
async fn a_user_who_left_can_still_search_what_they_could_see() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _leave = scene
        .timeline
        .member("alice_leave", &scene.alice.mxid, "leave")
        .await;

    let answer = get(
        &scene.state,
        &path(ROOM, "dir=f&ts=0"),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
}

#[tokio::test]
async fn events_with_one_timestamp_come_in_stream_order() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _m1 = scene.timeline.message("m1", &scene.alice.mxid).await;
    let _m2 = scene.timeline.message("m2", &scene.alice.mxid).await;
    sqlx::query("UPDATE matrix_events SET origin_server_ts = $1 WHERE event_id IN ('$m1', '$m2')")
        .bind(START_TS + 10 * TS_STEP)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the timestamps are set");
    let token = Some(scene.alice.token.as_str());
    let tied = START_TS + 10 * TS_STEP;

    let forward = get(
        &scene.state,
        &path(ROOM, &format!("dir=f&ts={tied}")),
        token,
    )
    .await;
    let backward = get(
        &scene.state,
        &path(ROOM, &format!("dir=b&ts={tied}")),
        token,
    )
    .await;

    assert_eq!(
        forward.1["event_id"], "$m1",
        "forward takes the earlier persisted"
    );
    assert_eq!(
        backward.1["event_id"], "$m2",
        "backward takes the later persisted"
    );
}

#[tokio::test]
async fn bad_parameters_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool()).await;
    let token = Some(scene.alice.token.as_str());

    let no_ts = get(&scene.state, &path(ROOM, "dir=f"), token).await;
    let no_dir = get(&scene.state, &path(ROOM, "ts=5"), token).await;
    let word_ts = get(&scene.state, &path(ROOM, "dir=f&ts=soon"), token).await;
    let odd_dir = get(&scene.state, &path(ROOM, "dir=x&ts=5"), token).await;
    let no_token = get(&scene.state, &path(ROOM, "dir=f&ts=5"), None).await;

    assert_error(&no_ts, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    assert_error(&no_dir, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    assert_error(&word_ts, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&odd_dir, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&no_token, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}
