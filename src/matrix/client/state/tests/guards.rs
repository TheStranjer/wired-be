//! Tests of the state endpoint's size limit, no-op rule and v12 content errors.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{bring_in, count_of, get, make_room, put, quiet_state, signed, slot_path};

/// The largest event, in bytes; a state event over it is 413.
const OVER_LIMIT: usize = 70_000;

#[tokio::test]
async fn an_oversized_state_event_is_413() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "gd_big").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let uri = slot_path(&room, "m.room.topic", "");

    let refused = put(
        &state,
        &uri,
        &alice,
        &json!({"topic": "x".repeat(OVER_LIMIT)}),
        StatusCode::PAYLOAD_TOO_LARGE,
    )
    .await;

    assert_eq!(refused["errcode"], "M_TOO_LARGE", "the errcode");
    assert_eq!(
        count_of(&state, &room, "m.room.topic").await,
        0,
        "none sent"
    );
}

#[tokio::test]
async fn identical_state_from_the_same_sender_is_a_no_op() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "gd_same").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let uri = slot_path(&room, "m.room.history_visibility", "");
    let before = count_of(&state, &room, "m.room.history_visibility").await;

    let shared = put(
        &state,
        &uri,
        &alice,
        &json!({"history_visibility": "shared"}),
        StatusCode::OK,
    )
    .await;

    let current = get(
        &state,
        &format!("{uri}?format=event"),
        &alice,
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        shared["event_id"], current["event_id"],
        "the existing event"
    );
    assert_eq!(
        count_of(&state, &room, "m.room.history_visibility").await,
        before,
        "nothing new was stored"
    );
}

#[tokio::test]
async fn identical_state_from_another_sender_is_not_a_no_op() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "gd_a").await;
    let bob = signed(db.pool(), &state, "gd_b").await;
    let room = make_room(&state, &alice, &json!({"preset": "public_chat"})).await;
    let uri = slot_path(&room, "m.room.topic", "");
    let body = json!({"topic": "Same"});
    bring_in(&state, &room, &alice, &bob).await;
    let _first = put(&state, &uri, &alice, &body, StatusCode::OK).await;

    let refused = put(&state, &uri, &bob, &body, StatusCode::FORBIDDEN).await;

    assert_eq!(
        refused["errcode"], "M_FORBIDDEN",
        "bob has no power to set it"
    );
}

/// The body of a v12 room's create request.
fn v12(extra: &Value) -> Value {
    json!({"room_version": "12", "creation_content": extra})
}

#[tokio::test]
async fn a_creator_in_power_levels_users_is_400_in_v12() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "gd_v12").await;
    let room = make_room(&state, &alice, &v12(&json!({}))).await;
    let uri = slot_path(&room, "m.room.power_levels", "");

    let refused = put(
        &state,
        &uri,
        &alice,
        &json!({"users": {alice.user_id.as_str(): 100}}),
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(refused["errcode"], "M_INVALID_PARAM", "the errcode");
    let extra = make_room(
        &state,
        &alice,
        &v12(&json!({"additional_creators": ["@bob:example.test"]})),
    )
    .await;
    let extra_uri = slot_path(&extra, "m.room.power_levels", "");
    let refused_extra = put(
        &state,
        &extra_uri,
        &alice,
        &json!({"users": {"@bob:example.test": 100}}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        refused_extra["errcode"], "M_INVALID_PARAM",
        "an additional creator"
    );
}

#[tokio::test]
async fn bad_power_levels_are_400_and_not_stored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "gd_levels").await;
    let room = make_room(&state, &alice, &v12(&json!({}))).await;
    let uri = slot_path(&room, "m.room.power_levels", "");
    let bob = "@bob:example.test";

    for content in [
        json!({"users": {bob: 9_007_199_254_740_992_i64}}),
        json!({"users": {bob: "100"}}),
        json!({"users": {"bob": 100}}),
        json!({"users": []}),
        json!({"events": {"m.room.name": true}}),
        json!({"ban": "high"}),
    ] {
        let refused = put(&state, &uri, &alice, &content, StatusCode::BAD_REQUEST).await;
        assert_eq!(refused["errcode"], "M_BAD_JSON", "{content}");
    }

    assert_eq!(
        count_of(&state, &room, "m.room.power_levels").await,
        1,
        "only the room's first levels"
    );
    let valid = json!({"users": {bob: 9_007_199_254_740_991_i64}});
    let answer = put(&state, &uri, &alice, &valid, StatusCode::OK).await;
    assert!(answer["event_id"].is_string(), "an event: {answer}");
}

#[tokio::test]
async fn power_levels_from_a_user_without_power_are_403() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "gd_low_a").await;
    let bob = signed(db.pool(), &state, "gd_low_b").await;
    let room = make_room(&state, &alice, &json!({"preset": "public_chat"})).await;
    bring_in(&state, &room, &alice, &bob).await;
    let uri = slot_path(&room, "m.room.power_levels", "");
    let grab = json!({"users": {bob.user_id.as_str(): 100}});

    let refused = put(&state, &uri, &bob, &grab, StatusCode::FORBIDDEN).await;

    assert_eq!(refused["errcode"], "M_FORBIDDEN", "the errcode");
}

#[tokio::test]
async fn a_huge_integer_in_any_state_content_is_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "gd_bigint").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let content = json!({"topic": "t", "n": -9_007_199_254_740_992_i64});

    for uri in [
        slot_path(&room, "m.room.topic", ""),
        slot_path(&room, "m.room.member", &alice.user_id),
    ] {
        let refused = put(&state, &uri, &alice, &content, StatusCode::BAD_REQUEST).await;
        assert_eq!(refused["errcode"], "M_BAD_JSON", "{uri}");
    }
    assert_eq!(
        count_of(&state, &room, "m.room.topic").await,
        0,
        "none sent"
    );
}

#[tokio::test]
async fn power_levels_may_list_the_founder_before_v12() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "gd_v11").await;
    let room = make_room(&state, &alice, &json!({"room_version": "11"})).await;
    let uri = slot_path(&room, "m.room.power_levels", "");
    let mut levels = get(&state, &uri, &alice, StatusCode::OK).await;
    levels["events_default"] = json!(5);

    let answer = put(&state, &uri, &alice, &levels, StatusCode::OK).await;

    assert!(answer["event_id"].is_string(), "an event: {answer}");
}

#[tokio::test]
async fn the_create_event_cannot_be_sent_through_the_state_api() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "gd_create").await;
    for version in ["11", "12"] {
        let room = make_room(&state, &alice, &json!({"room_version": version})).await;
        let uri = slot_path(&room, "m.room.create", "");

        let refused = put(
            &state,
            &uri,
            &alice,
            &json!({"room_version": version, "entropy": 100}),
            StatusCode::BAD_REQUEST,
        )
        .await;

        assert_eq!(refused["errcode"], "M_BAD_JSON", "v{version}: the errcode");
        assert_eq!(
            count_of(&state, &room, "m.room.create").await,
            1,
            "v{version}"
        );
    }
}
