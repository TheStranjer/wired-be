//! `/messages` asks other servers for events missing from the local history.

use axum::http::StatusCode;
use serde_json::Value;

use super::support::{caller, encoded, get, ids};
use crate::{
    matrix::federation::backfill::rig::{
        AFTER_JOIN, BEFORE_JOIN, LOCAL_NICKNAME, World, json_of, world,
    },
    models::matrix_event,
};

/// How many messages a [`holed`] room is missing.
const HOLE: usize = 20;

/// The number of the creator's newest message.
const NEWEST: usize = BEFORE_JOIN + AFTER_JOIN - 1;

/// A room whose oldest events this server lacks, and the access token of its local member.
///
/// With `serving`, the room's first server tells the missing events.
async fn forgotten(serving: bool) -> (World, String) {
    let world = world(1).await;
    world.forget(world.oldest()).await;
    if serving {
        world.serve_backfill(0, &world.history_newest_first());
    }
    let member = caller(world.db.pool(), &world.local, LOCAL_NICKNAME).await;
    (world, member.token)
}

/// `GET /v3/rooms/{room}/messages?{query}` with `token`, which must succeed.
async fn page(world: &World, token: &str, query: &str) -> Value {
    let path = format!("/v3/rooms/{}/messages?{query}", encoded(&world.room_id));
    let (status, body) = get(&world.local, &path, Some(token)).await;
    assert_eq!(status, StatusCode::OK, "answered {body}");
    body
}

/// The bodies of the messages in the `chunk` of `body`, in order.
fn bodies(body: &Value) -> Vec<String> {
    body["chunk"]
        .as_array()
        .expect("a chunk")
        .iter()
        .filter(|event| event["type"] == "m.room.message")
        .filter_map(|event| event["content"]["body"].as_str().map(str::to_owned))
        .collect()
}

/// The bodies of the creator's messages from number `newest` down to number `oldest`.
fn messages(newest: usize, oldest: usize) -> Vec<String> {
    (oldest..=newest)
        .rev()
        .map(|number| format!("message {number}"))
        .collect()
}

/// A page that reaches the start of what is held is filled from the other server.
#[tokio::test]
async fn a_page_past_the_local_history_is_filled_by_backfill() {
    let (world, token) = forgotten(true).await;

    let body = page(&world, &token, "dir=b&limit=50").await;

    assert_eq!(
        bodies(&body),
        messages(NEWEST, 0),
        "the messages this server never held come after the ones it had"
    );
    assert!(
        body.get("end").is_some(),
        "a page with events has an end, even at the room's start: {body}"
    );
    assert_eq!(world.mock_of(0).hits(), 1, "one backfill request");
}

/// A page the backfill only partly fills ends with a token the next page continues from.
#[tokio::test]
async fn the_next_page_continues_after_the_backfilled_events() {
    let (world, token) = forgotten(true).await;

    let first = page(&world, &token, "dir=b&limit=5").await;

    assert_eq!(
        bodies(&first),
        messages(NEWEST, BEFORE_JOIN - 1),
        "three local messages, then the newest backfilled one"
    );
    let end = first["end"].as_str().expect("there is more history");
    let query = format!("dir=b&limit=50&from={}", encoded(end));
    let second = page(&world, &token, &query).await;
    assert_eq!(
        bodies(&second),
        messages(BEFORE_JOIN - 2, 0),
        "the rest, with nothing repeated"
    );
    assert!(
        second.get("end").is_some(),
        "a page with events has an end, even at the start of the room"
    );
    assert_eq!(world.mock_of(0).hits(), 1, "history was fetched only once");
}

/// A full page without a hole does not ask anyone.
#[tokio::test]
async fn a_page_within_the_local_history_does_not_backfill() {
    let (world, token) = forgotten(true).await;

    let body = page(&world, &token, "dir=b&limit=2").await;

    assert_eq!(
        bodies(&body),
        messages(NEWEST, NEWEST - 1),
        "the two newest messages"
    );
    assert!(body.get("end").is_some(), "there is more history");
    assert_eq!(world.mock_of(0).hits(), 0, "nobody was asked");
}

/// Reading forward never backfills.
#[tokio::test]
async fn paging_forward_does_not_backfill() {
    let (world, token) = forgotten(true).await;

    let body = page(&world, &token, "dir=f&limit=50").await;

    let mut held = messages(NEWEST, BEFORE_JOIN);
    held.reverse();
    assert_eq!(bodies(&body), held, "only what is held, oldest first");
    assert_eq!(world.mock_of(0).hits(), 0, "nobody was asked");
}

/// When no server answers, the page is what the local history has.
#[tokio::test]
async fn a_failed_backfill_still_answers_with_local_history() {
    let (world, token) = forgotten(false).await;

    let body = page(&world, &token, "dir=b&limit=50").await;

    assert_eq!(
        bodies(&body),
        messages(NEWEST, BEFORE_JOIN),
        "the messages held locally"
    );
    assert!(
        body.get("end").is_some(),
        "a page with events has an end: {body}"
    );
    assert_eq!(world.mock_of(0).hits(), 1, "the server was asked");
}

/// A room with a hole in the middle, its local member's token and every event ID, newest first.
///
/// This server holds depths 1 to 8, up to the local user's first join, and the
/// user's second join at depth 29. The [`HOLE`] messages between them are the
/// ones the room's server answers with when asked from that second join.
async fn holed() -> (World, String, Vec<String>) {
    let mut world = world(1).await;
    let rejoin = world.grow(HOLE - AFTER_JOIN).await;
    let missing = world.since_join().to_vec();
    assert_eq!(missing.len(), HOLE, "the messages between the joins");
    world.forget(&missing).await;
    let served: Vec<Value> = missing.iter().rev().map(json_of).collect();
    world.serve_backfill_from(0, &rejoin.event_id, &served);
    let newest_first = std::iter::once(&rejoin)
        .chain(missing.iter().rev())
        .chain(std::iter::once(&world.local_join))
        .chain(world.oldest().iter().rev())
        .map(|pdu| pdu.event_id.clone())
        .collect();
    let member = caller(world.db.pool(), &world.local, LOCAL_NICKNAME).await;
    (world, member.token, newest_first)
}

/// A page that crosses a hole is read again once the hole is filled, and so on to the end (Complement `TestMessagesOverFederation`).
#[tokio::test]
async fn a_hole_inside_the_history_is_filled_before_the_page_is_answered() {
    let (world, token, expected) = holed().await;

    let mut body = page(&world, &token, "dir=b&limit=10").await;
    let mut seen = ids(&body["chunk"]);
    assert_eq!(
        Some(seen.as_slice()),
        expected.get(..10),
        "the join and the nine newest missing messages"
    );
    // The walk is 29 events long: four pages at most reach its end.
    for _ in 0..expected.len() {
        if body.get("end").is_none() {
            break;
        }
        body = page_after_limit(&world, &token, &body, 10).await;
        seen.extend(ids(&body["chunk"]));
    }

    assert!(body.get("end").is_none(), "the walk ends: {body}");
    assert_eq!(seen, expected, "every event once, deepest first");
    assert_eq!(world.mock_of(0).hits(), 1, "history was fetched only once");
}

/// A full page whose depths skip a hole is backfilled too.
#[tokio::test]
async fn a_full_page_across_a_hole_is_backfilled() {
    let (world, token, expected) = holed().await;

    let body = page(&world, &token, "dir=b&limit=2").await;

    assert_eq!(
        Some(ids(&body["chunk"]).as_slice()),
        expected.get(..2),
        "the join and the message just before it"
    );
    assert_eq!(world.mock_of(0).hits(), 1, "one backfill request");
}

/// A hole more than twice the limit below the page's start is left for later.
#[tokio::test]
async fn a_hole_far_below_the_page_is_not_backfilled_yet() {
    let (world, token) = forgotten(true).await;
    // Nothing passes the filter, so neither page is full. The pages start at
    // depth 11 and the hole is at depth 8.
    let filter = encoded(r#"{"types":["m.nothing"]}"#);

    let _far = page(&world, &token, &format!("dir=b&limit=1&filter={filter}")).await;
    assert_eq!(world.mock_of(0).hits(), 0, "3 below is more than 2 * 1");

    let _near = page(&world, &token, &format!("dir=b&limit=2&filter={filter}")).await;
    assert_eq!(world.mock_of(0).hits(), 1, "3 below is within 2 * 2");
}

/// The page of `limit` events before the `end` of the page `body`.
async fn page_after_limit(world: &World, token: &str, body: &Value, limit: usize) -> Value {
    let end = body["end"].as_str().expect("the page has an end");
    page(
        world,
        token,
        &format!("dir=b&limit={limit}&from={}", encoded(end)),
    )
    .await
}

/// The page before the `end` of the page `body`.
async fn page_after(world: &World, token: &str, body: &Value) -> Value {
    page_after_limit(world, token, body, 50).await
}

/// A room as a remote join leaves it, whose server tells the history in two parts.
///
/// Every event before the local join is an outlier. Asked from the join, the
/// server sends the two newest of them; asked from the older of those two, it
/// sends the rest.
async fn joined_over_outliers() -> (World, String) {
    let world = world(1).await;
    world.demote(world.oldest()).await;
    let history = &world.history;
    let middle = history.get(5).expect("the second message");
    let latest = history.get(6).expect("the third message");
    let newest = [json_of(latest), json_of(middle)];
    let older: Vec<Value> = history.iter().take(6).rev().map(json_of).collect();
    world.serve_backfill_from(0, &world.local_join.event_id, &newest);
    world.serve_backfill_from(0, &middle.event_id, &older);
    let state: Vec<Value> = history.iter().take(4).map(json_of).collect();
    world.serve_state(0, &state);
    let member = caller(world.db.pool(), &world.local, LOCAL_NICKNAME).await;
    (world, member.token)
}

/// After a remote join all earlier events are outliers: paging back reaches the create event.
#[tokio::test]
async fn outliers_before_a_join_are_backfilled_page_by_page() {
    let (world, token) = joined_over_outliers().await;

    let first = page(&world, &token, "dir=b&limit=50").await;
    let second = page_after(&world, &token, &first).await;
    let third = page_after(&world, &token, &second).await;

    assert_eq!(
        bodies(&first),
        messages(NEWEST, 1),
        "the local messages, then the two outliers the server sent first"
    );
    assert_eq!(
        bodies(&second),
        messages(0, 0),
        "the oldest message, with nothing repeated"
    );
    let create = world.history.first().expect("the create event");
    let chunk = second["chunk"].as_array().expect("a chunk");
    assert_eq!(
        chunk.last().map(|event| &event["event_id"]),
        Some(&Value::from(create.event_id.as_str())),
        "the walk reaches the create event, oldest last: {second}"
    );
    assert_eq!(
        third["chunk"],
        Value::Array(Vec::new()),
        "nothing is before the create event"
    );
    for pdu in world.oldest() {
        let stored = matrix_event::get(world.db.pool(), &pdu.event_id)
            .await
            .expect("the event reads")
            .expect("the event is stored");
        assert!(
            !stored.outlier && stored.stream_ordering < 0,
            "{} is promoted to a backfilled position",
            pdu.event_id
        );
    }
}
