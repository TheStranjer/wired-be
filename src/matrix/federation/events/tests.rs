//! Tests of the paged streaming of event lists.

use axum::body::to_bytes;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::stream::object_body;
use crate::models::matrix_event::{self, NewMatrixEvent};

/// The room the test events are in.
const ROOM: &str = "!room:example.test";

/// Stores event `$e<number>` with a small PDU and returns its ID.
async fn store(pool: &PgPool, number: i64) -> String {
    let id = format!("$e{number}");
    let pdu = json!({"type": "m.room.message", "event_id_for_test": id, "content": {}});
    let new = NewMatrixEvent {
        event_id: &id,
        room_id: ROOM,
        kind: "m.room.message",
        state_key: None,
        sender: "@a:example.test",
        origin_server_ts: number,
        depth: number,
        topological_ordering: number,
        json: &pdu,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut conn = pool.acquire().await.expect("a connection");
    let stored = matrix_event::insert(&mut conn, &new)
        .await
        .expect("the event inserts")
        .expect("the event is new");
    assert_eq!(stored.event_id, id, "the stored row is the event");
    id
}

/// The JSON `object_body` writes for `fields`, read in full.
async fn body_json(pool: &PgPool, fields: Vec<(&'static str, Vec<String>)>, page: usize) -> Value {
    let body = object_body(pool, fields, page);
    let bytes = to_bytes(body, usize::MAX).await.expect("the body reads");
    serde_json::from_slice(&bytes).expect("the body is JSON")
}

/// The `event_id_for_test` marks of the PDUs in `array`.
fn marks(array: &Value) -> Vec<String> {
    array
        .as_array()
        .expect("an array")
        .iter()
        .map(|pdu| {
            pdu["event_id_for_test"]
                .as_str()
                .expect("a mark")
                .to_owned()
        })
        .collect()
}

/// Several pages make one valid array holding every event.
#[tokio::test]
async fn pages_join_into_one_array() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut ids = Vec::new();
    for number in 1..=5 {
        ids.push(store(db.pool(), number).await);
    }
    let head: Vec<String> = ids.iter().take(2).cloned().collect();
    let body = body_json(
        db.pool(),
        vec![("first", ids.clone()), ("second", head.clone())],
        2,
    )
    .await;
    assert_eq!(
        marks(&body["first"]),
        ids,
        "five events over pages of two arrive in order"
    );
    assert_eq!(
        marks(&body["second"]),
        head,
        "a second field follows the first"
    );
}

/// Empty lists and unknown IDs give valid, empty arrays.
#[tokio::test]
async fn empty_and_unknown_ids_give_empty_arrays() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let body = body_json(
        db.pool(),
        vec![("none", Vec::new()), ("missing", vec!["$nope".to_owned()])],
        2,
    )
    .await;
    assert_eq!(body, json!({"none": [], "missing": []}), "both are empty");
}

/// A page size of one still works, and a page of unknown IDs does not add a comma.
#[tokio::test]
async fn unknown_ids_between_known_ones_leave_no_stray_comma() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let first = store(db.pool(), 1).await;
    let last = store(db.pool(), 2).await;
    let body = body_json(
        db.pool(),
        vec![(
            "pdus",
            vec![first.clone(), "$nope".to_owned(), last.clone()],
        )],
        1,
    )
    .await;
    assert_eq!(
        marks(&body["pdus"]),
        vec![first, last],
        "only stored events"
    );
}
