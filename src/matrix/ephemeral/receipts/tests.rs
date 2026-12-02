//! Tests of read receipts, read markers and `receipts_since`.

use std::{sync::Arc, time::Duration};

use axum::http::StatusCode;
use serde_json::Value;
use sqlx::PgPool;

use super::{ReadMarkers, ReceiptRequest, receipts_since, set_read_markers, set_receipt};
use crate::{
    matrix::{
        ephemeral::fixtures::{ROOM, fully_read, join, store_event},
        error::MatrixError,
        state_handle::MatrixState,
        sync::{notifier::WakeReason, token::StreamPositions},
    },
    models::matrix_receipt::{self, FULLY_READ, READ, READ_PRIVATE},
    state::AppState,
    test_support::app_state,
};

/// The reader the tests start with.
const ALICE: &str = "@alice:example.test";
/// A second member of the room.
const BOB: &str = "@bob:example.test";

/// Joins Alice and Bob to [`ROOM`] and stores events `$e1`, `$e2` and `$e3`, oldest first.
async fn world(pool: &PgPool) {
    join(pool, ROOM, ALICE).await;
    join(pool, ROOM, BOB).await;
    for event_id in ["$e1", "$e2", "$e3"] {
        store_event(pool, ROOM, event_id).await;
    }
}

/// A request for `user` to mark `event_id` read as `receipt_type`.
const fn request<'a>(
    user_id: &'a str,
    receipt_type: &'a str,
    event_id: &'a str,
) -> ReceiptRequest<'a> {
    ReceiptRequest {
        room_id: ROOM,
        user_id,
        receipt_type,
        event_id,
        thread_id: None,
    }
}

/// Sets a receipt, expecting success.
async fn set_ok(state: &AppState, request: &ReceiptRequest<'_>) {
    set_receipt(state, request)
        .await
        .expect("the receipt is set");
}

/// The rooms [`receipts_since`] is asked about.
fn rooms() -> Vec<String> {
    vec![ROOM.to_owned()]
}

/// The one `m.receipt` content `viewer` sees in [`ROOM`] after `since`.
async fn content_for(pool: &PgPool, viewer: &str, since: u64) -> Value {
    let (events, _position) = receipts_since(pool, viewer, &rooms(), since)
        .await
        .expect("receipts are read");
    let in_room = events.get(ROOM).expect("the room has receipts");
    assert_eq!(in_room.len(), 1, "one m.receipt event per room");
    let event = in_room.first().expect("one event");
    assert_eq!(event["type"], "m.receipt", "the event type");
    event["content"].clone()
}

/// Asserts that `error` is `errcode` with `status`.
fn assert_error(error: &MatrixError, status: StatusCode, errcode: &str) {
    assert_eq!(error.status(), status, "status of {error}");
    assert_eq!(error.errcode(), errcode, "errcode of {error}");
}

/// A set receipt is reported in the spec's shape, and moves the position.
#[tokio::test]
async fn a_receipt_is_set_and_reported() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    world(db.pool()).await;

    set_ok(&state, &request(ALICE, READ, "$e2")).await;

    let content = content_for(db.pool(), BOB, 0).await;
    assert!(
        content["$e2"]["m.read"][ALICE]["ts"].as_i64().is_some(),
        "a receipt carries its ts: {content}"
    );
    assert!(
        content["$e2"]["m.read"][ALICE].get("thread_id").is_none(),
        "unthreaded receipts carry no thread_id: {content}"
    );
    let (_events, position) = receipts_since(db.pool(), BOB, &rooms(), 0)
        .await
        .expect("receipts are read");
    let current = StreamPositions::current(db.pool())
        .await
        .expect("positions");
    assert_eq!(position, current.receipts, "the position is the stream's");
    assert!(position > 0, "the stream moved");
}

/// A receipt never moves backwards, and repeating one changes nothing.
#[tokio::test]
async fn a_receipt_never_moves_backwards() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    world(db.pool()).await;

    set_ok(&state, &request(ALICE, READ, "$e2")).await;
    let after_first = StreamPositions::current(db.pool())
        .await
        .expect("positions");

    set_ok(&state, &request(ALICE, READ, "$e1")).await;
    set_ok(&state, &request(ALICE, READ, "$e2")).await;
    let unchanged = StreamPositions::current(db.pool())
        .await
        .expect("positions");
    assert_eq!(
        unchanged.receipts, after_first.receipts,
        "nothing was written"
    );
    let content = content_for(db.pool(), BOB, 0).await;
    assert!(content.get("$e1").is_none(), "no receipt on $e1: {content}");
    assert!(content["$e2"]["m.read"][ALICE].is_object(), "{content}");

    set_ok(&state, &request(ALICE, READ, "$e3")).await;
    let moved = content_for(db.pool(), BOB, 0).await;
    assert!(
        moved["$e3"]["m.read"][ALICE].is_object(),
        "moved on: {moved}"
    );
    assert!(moved.get("$e2").is_none(), "left $e2: {moved}");
}

/// A private receipt is visible to its owner only.
#[tokio::test]
async fn a_private_receipt_is_visible_only_to_its_owner() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    world(db.pool()).await;

    set_ok(&state, &request(ALICE, READ_PRIVATE, "$e1")).await;
    set_ok(&state, &request(BOB, READ, "$e2")).await;

    let alice = content_for(db.pool(), ALICE, 0).await;
    assert!(
        alice["$e1"]["m.read.private"][ALICE].is_object(),
        "owner: {alice}"
    );
    assert!(
        alice["$e2"]["m.read"][BOB].is_object(),
        "public one: {alice}"
    );
    let bob = content_for(db.pool(), BOB, 0).await;
    assert!(bob.get("$e1").is_none(), "others do not see it: {bob}");
    assert!(bob["$e2"]["m.read"][BOB].is_object(), "own receipt: {bob}");
}

/// A threaded receipt is separate from the unthreaded one and carries its thread.
#[tokio::test]
async fn a_thread_receipt_is_kept_apart() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    world(db.pool()).await;

    set_ok(&state, &request(ALICE, READ, "$e3")).await;
    let threaded = ReceiptRequest {
        thread_id: Some("$e1"),
        ..request(ALICE, READ, "$e2")
    };
    set_ok(&state, &threaded).await;
    let main = ReceiptRequest {
        thread_id: Some("main"),
        ..request(ALICE, READ, "$e1")
    };
    set_ok(&state, &main).await;

    let rows = matrix_receipt::since(db.pool(), BOB, &rooms(), 0)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 3, "one row per thread: {rows:?}");
    let content = content_for(db.pool(), BOB, 0).await;
    assert_eq!(
        content["$e2"]["m.read"][ALICE]["thread_id"], "$e1",
        "thread receipt: {content}"
    );
    assert_eq!(
        content["$e1"]["m.read"][ALICE]["thread_id"], "main",
        "main-thread receipt: {content}"
    );
    assert!(
        content["$e3"]["m.read"][ALICE].get("thread_id").is_none(),
        "unthreaded receipt: {content}"
    );
}

/// An unthreaded and a threaded receipt on one event list the unthreaded one, in either order.
#[tokio::test]
async fn the_unthreaded_receipt_wins_a_clash_on_one_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    world(db.pool()).await;

    set_ok(&state, &request(ALICE, READ, "$e2")).await;
    let threaded = ReceiptRequest {
        thread_id: Some("$e1"),
        ..request(ALICE, READ, "$e2")
    };
    set_ok(&state, &threaded).await;
    let later = ReceiptRequest {
        thread_id: Some("$e1"),
        ..request(BOB, READ, "$e3")
    };
    set_ok(&state, &later).await;
    set_ok(&state, &request(BOB, READ, "$e3")).await;

    let content = content_for(db.pool(), BOB, 0).await;
    assert!(
        content["$e2"]["m.read"][ALICE].get("thread_id").is_none(),
        "unthreaded written first: {content}"
    );
    assert!(
        content["$e3"]["m.read"][BOB].get("thread_id").is_none(),
        "unthreaded written last: {content}"
    );
}

/// `read_markers` sets the marker and both receipts; the marker is no receipt.
#[tokio::test]
async fn read_markers_set_both() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    world(db.pool()).await;
    let markers = ReadMarkers {
        fully_read: Some("$e1".to_owned()),
        read: Some("$e3".to_owned()),
        read_private: Some("$e2".to_owned()),
    };

    set_read_markers(&state, ROOM, ALICE, &markers)
        .await
        .expect("the markers are set");

    let marker = fully_read(db.pool(), ROOM, ALICE).await;
    assert_eq!(marker.as_deref(), Some("$e1"), "marker");
    let content = content_for(db.pool(), ALICE, 0).await;
    assert!(
        content["$e3"]["m.read"][ALICE].is_object(),
        "public: {content}"
    );
    assert!(
        content["$e2"]["m.read.private"][ALICE].is_object(),
        "private: {content}"
    );
    assert!(
        content.get("$e1").is_none(),
        "the marker is no receipt: {content}"
    );

    let backwards = ReadMarkers {
        fully_read: Some("$e1".to_owned()),
        ..ReadMarkers::default()
    };
    set_read_markers(&state, ROOM, ALICE, &backwards)
        .await
        .expect("marker only");
    set_ok(&state, &request(ALICE, FULLY_READ, "$e2")).await;
    let moved = fully_read(db.pool(), ROOM, ALICE).await;
    assert_eq!(moved.as_deref(), Some("$e2"), "the marker moves freely");
}

/// A user outside the room is refused, and nothing is stored.
#[tokio::test]
async fn a_non_member_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    world(db.pool()).await;
    let outsider = "@mallory:example.test";

    let error = set_receipt(&state, &request(outsider, READ, "$e1"))
        .await
        .expect_err("refused");
    assert_error(&error, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    let markers = ReadMarkers {
        read: Some("$e1".to_owned()),
        ..ReadMarkers::default()
    };
    let markers_error = set_read_markers(&state, ROOM, outsider, &markers)
        .await
        .expect_err("refused");
    assert_error(&markers_error, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let rows = matrix_receipt::since(db.pool(), BOB, &rooms(), 0)
        .await
        .expect("rows");
    assert!(rows.is_empty(), "nothing stored: {rows:?}");
}

/// An event the room does not have is refused, and a bad marker request stores nothing.
#[tokio::test]
async fn an_unknown_event_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    world(db.pool()).await;
    store_event(db.pool(), "!other:example.test", "$elsewhere").await;

    for event_id in ["$missing", "$elsewhere"] {
        let error = set_receipt(&state, &request(ALICE, READ, event_id))
            .await
            .expect_err("refused");
        assert_error(&error, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    }
    let markers = ReadMarkers {
        fully_read: Some("$e1".to_owned()),
        read: Some("$missing".to_owned()),
        read_private: None,
    };
    let error = set_read_markers(&state, ROOM, ALICE, &markers)
        .await
        .expect_err("refused");
    assert_error(&error, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let marker = fully_read(db.pool(), ROOM, ALICE).await;
    assert_eq!(marker, None, "the valid half was not applied either");
}

/// A receipt type the spec does not know is `M_INVALID_PARAM`.
#[tokio::test]
async fn an_unknown_receipt_type_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    world(db.pool()).await;

    let error = set_receipt(&state, &request(ALICE, "m.bogus", "$e1"))
        .await
        .expect_err("refused");
    assert_error(&error, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

/// `receipts_since` honours the position, the rooms and keeps `since` when empty.
#[tokio::test]
async fn receipts_since_filters_by_position_and_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    world(db.pool()).await;
    let (none, position) = receipts_since(db.pool(), ALICE, &rooms(), 7)
        .await
        .expect("read");
    assert!(none.is_empty(), "no receipts yet");
    assert_eq!(position, 7, "an empty answer keeps the position");

    set_ok(&state, &request(ALICE, READ, "$e1")).await;
    let (_events, first) = receipts_since(db.pool(), BOB, &rooms(), 0)
        .await
        .expect("read");
    set_ok(&state, &request(BOB, READ, "$e2")).await;

    let (later, second) = receipts_since(db.pool(), ALICE, &rooms(), first)
        .await
        .expect("read");
    assert!(second > first, "the position advanced");
    let content = &later[ROOM][0]["content"];
    assert!(
        content["$e2"]["m.read"][BOB].is_object(),
        "the new receipt: {content}"
    );
    assert!(
        content.get("$e1").is_none(),
        "the old one is not repeated: {content}"
    );

    let other = vec!["!other:example.test".to_owned()];
    let (elsewhere, same) = receipts_since(db.pool(), ALICE, &other, 0)
        .await
        .expect("read");
    assert!(elsewhere.is_empty(), "other rooms have none");
    assert_eq!(same, 0, "and the position stays");
}

/// A public receipt wakes the room's waiters, a private one its owner's.
#[tokio::test]
async fn receipts_wake_the_notifier() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut state = app_state(db.pool());
    let matrix = MatrixState::load(db.pool(), &state.config.matrix, &state.http_client)
        .await
        .expect("matrix state");
    let notifier = matrix.notifier.clone();
    state.matrix = Some(Arc::new(matrix));
    world(db.pool()).await;
    let failsafe = Duration::from_secs(30);

    let public = request(ALICE, READ, "$e1");
    let room_ids = rooms();
    let (room_reason, room_result) = tokio::join!(
        notifier.wait_for_change(BOB, &room_ids, failsafe),
        set_receipt(&state, &public)
    );
    room_result.expect("set");
    assert_eq!(room_reason, WakeReason::Woken, "room wakeup");

    let private = request(ALICE, READ_PRIVATE, "$e2");
    let (user_reason, user_result) = tokio::join!(
        notifier.wait_for_change(ALICE, &[], failsafe),
        set_receipt(&state, &private)
    );
    user_result.expect("set");
    assert_eq!(user_reason, WakeReason::Woken, "user wakeup");
}
