//! Tests of the content `POST /createRoom` refuses with 400, before it makes a room.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::tests::{Signed, create, quiet_state, signed};
use crate::state::AppState;

/// An integer one past what canonical JSON holds.
const HUGE: i64 = 9_007_199_254_740_992;

/// Asserts that `body` answers 400 `errcode`.
async fn assert_refused(state: &AppState, who: &Signed, body: &Value, errcode: &str) {
    let (status, answer) = create(state, Some(&who.bearer), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {answer}");
    assert_eq!(answer["errcode"], errcode, "{body}: {answer}");
}

/// The number of rooms stored.
async fn room_count(state: &AppState) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM matrix_rooms")
        .fetch_one(&state.db)
        .await
        .expect("the count reads")
}

#[tokio::test]
async fn a_v12_override_naming_a_creator_makes_no_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_creator").await;
    let other = "@other:example.test";

    for body in [
        json!({
            "room_version": "12",
            "power_level_content_override": {"users": {alice.user_id.as_str(): 100}},
        }),
        json!({
            "room_version": "12",
            "creation_content": {"additional_creators": [other]},
            "power_level_content_override": {"users": {other: 100}},
        }),
    ] {
        assert_refused(&state, &alice, &body, "M_INVALID_PARAM").await;
    }

    assert_eq!(room_count(&state).await, 0, "no room was made");
}

#[tokio::test]
async fn malformed_content_makes_no_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_malformed").await;

    for body in [
        json!({"power_level_content_override": {"ban": HUGE}}),
        json!({"power_level_content_override": {"users": {"bob": 1}}}),
        json!({"power_level_content_override": {"events": 5}}),
        json!({"creation_content": {"org.example.n": HUGE}}),
        json!({"initial_state": [{"type": "org.example.thing", "content": {"n": [HUGE]}}]}),
        json!({"initial_state": [{"type": "org.example.thing", "content": {"n": 0.5}}]}),
    ] {
        assert_refused(&state, &alice, &body, "M_BAD_JSON").await;
    }

    assert_eq!(room_count(&state).await, 0, "no room was made");
}
