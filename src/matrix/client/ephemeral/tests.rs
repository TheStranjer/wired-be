//! Tests of the receipt and read-marker routes, through the router.

use axum::{
    Router,
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::router;
use crate::{
    matrix::{
        ephemeral::{
            fixtures::{ROOM, Signed, join, signed, store_event},
            receipts::receipts_since,
        },
        sync::token::StreamPositions,
    },
    models::matrix_receipt,
    state::AppState,
    test_support::app_state,
};

/// POSTs `body` to `path` as `token` (or anonymously), returning the status and JSON answer.
async fn post(
    state: &AppState,
    path: &str,
    token: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut builder = Request::post(path).header(CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder.body(Body::from(body.to_string())).unwrap();
    let response = router()
        .with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A joined user, a second event after `$e1`, and the state to serve them.
async fn setup(pool: &sqlx::PgPool, nickname: &str) -> (AppState, Signed) {
    let state = app_state(pool);
    let who = signed(pool, &state, nickname).await;
    join(pool, ROOM, &who.user_id).await;
    store_event(pool, ROOM, "$e1").await;
    store_event(pool, ROOM, "$e2").await;
    (state, who)
}

/// The path of the receipt endpoint for `receipt_type` and `event_id` in [`ROOM`].
fn receipt_path(receipt_type: &str, event_id: &str) -> String {
    format!("/v3/rooms/{ROOM}/receipt/{receipt_type}/{event_id}")
}

/// The router builds with its routes.
#[test]
fn the_router_builds() {
    let _router: Router<AppState> = router();
}

/// A receipt is stored and answered with an empty object.
#[tokio::test]
async fn a_receipt_is_set() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who) = setup(db.pool(), "receipt_set").await;

    let (status, body) = post(
        &state,
        &receipt_path("m.read", "$e2"),
        Some(&who.token),
        &json!({}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({}), "empty answer");
    let rooms = vec![ROOM.to_owned()];
    let (events, position) = receipts_since(db.pool(), &who.user_id, &rooms, 0)
        .await
        .expect("read");
    assert!(
        events[ROOM][0]["content"]["$e2"]["m.read"][&who.user_id].is_object(),
        "{events:?}"
    );
    let current = StreamPositions::current(db.pool())
        .await
        .expect("positions");
    assert_eq!(position, current.receipts, "position");
}

/// A thread receipt keeps its thread.
#[tokio::test]
async fn a_thread_receipt_keeps_its_thread() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who) = setup(db.pool(), "receipt_thread").await;

    let (status, body) = post(
        &state,
        &receipt_path("m.read.private", "$e2"),
        Some(&who.token),
        &json!({"thread_id": "main"}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = matrix_receipt::since(db.pool(), &who.user_id, &[ROOM.to_owned()], 0)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1, "one receipt");
    assert_eq!(rows[0].thread_id, "main", "thread");
    assert_eq!(rows[0].receipt_type, "m.read.private", "type");
}

/// `m.fully_read` on the receipt endpoint sets the marker, not a receipt.
#[tokio::test]
async fn fully_read_on_the_receipt_endpoint_is_a_marker() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who) = setup(db.pool(), "receipt_marker").await;

    let (status, body) = post(
        &state,
        &receipt_path("m.fully_read", "$e1"),
        Some(&who.token),
        &json!({}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let marker = matrix_receipt::fully_read(db.pool(), ROOM, &who.user_id)
        .await
        .expect("read");
    assert_eq!(marker.as_deref(), Some("$e1"), "marker");
    let rows = matrix_receipt::since(db.pool(), &who.user_id, &[ROOM.to_owned()], 0)
        .await
        .expect("rows");
    assert!(rows.is_empty(), "no receipt: {rows:?}");
}

/// `read_markers` sets the marker and both receipts.
#[tokio::test]
async fn read_markers_set_everything() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who) = setup(db.pool(), "receipt_markers").await;

    let (status, body) = post(
        &state,
        &format!("/v3/rooms/{ROOM}/read_markers"),
        Some(&who.token),
        &json!({"m.fully_read": "$e1", "m.read": "$e2", "m.read.private": "$e1"}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let marker = matrix_receipt::fully_read(db.pool(), ROOM, &who.user_id)
        .await
        .expect("read");
    assert_eq!(marker.as_deref(), Some("$e1"), "marker");
    let rows = matrix_receipt::since(db.pool(), &who.user_id, &[ROOM.to_owned()], 0)
        .await
        .expect("rows");
    let types: Vec<&str> = rows.iter().map(|row| row.receipt_type.as_str()).collect();
    assert_eq!(types.len(), 2, "two receipts: {types:?}");
    assert!(types.contains(&"m.read"), "public: {types:?}");
    assert!(types.contains(&"m.read.private"), "private: {types:?}");
}

/// A user outside the room gets 403 `M_FORBIDDEN` on both routes.
#[tokio::test]
async fn a_non_member_gets_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _member) = setup(db.pool(), "receipt_member").await;
    let outsider = signed(db.pool(), &state, "receipt_outsider").await;

    let (status, body) = post(
        &state,
        &receipt_path("m.read", "$e1"),
        Some(&outsider.token),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");

    let (markers_status, markers_body) = post(
        &state,
        &format!("/v3/rooms/{ROOM}/read_markers"),
        Some(&outsider.token),
        &json!({"m.read": "$e1"}),
    )
    .await;
    assert_eq!(markers_status, StatusCode::FORBIDDEN, "{markers_body}");
    assert_eq!(markers_body["errcode"], "M_FORBIDDEN", "{markers_body}");
}

/// An unknown event is 404 `M_NOT_FOUND`; an unknown receipt type is 400.
#[tokio::test]
async fn an_unknown_event_or_type_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who) = setup(db.pool(), "receipt_unknown").await;

    let (status, body) = post(
        &state,
        &receipt_path("m.read", "$nope"),
        Some(&who.token),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["errcode"], "M_NOT_FOUND", "{body}");

    let (type_status, type_body) = post(
        &state,
        &receipt_path("m.bogus", "$e1"),
        Some(&who.token),
        &json!({}),
    )
    .await;
    assert_eq!(type_status, StatusCode::BAD_REQUEST, "{type_body}");
    assert_eq!(type_body["errcode"], "M_INVALID_PARAM", "{type_body}");
}

/// Without a token the answer is 401 `M_MISSING_TOKEN`.
#[tokio::test]
async fn a_missing_token_is_unauthorized() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _who) = setup(db.pool(), "receipt_anon").await;

    let (status, body) = post(&state, &receipt_path("m.read", "$e1"), None, &json!({})).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["errcode"], "M_MISSING_TOKEN", "{body}");
}
