//! `/messages` asks other servers for older events when local history runs out.

use axum::http::StatusCode;
use serde_json::Value;

use super::support::{caller, encoded, get};
use crate::matrix::federation::backfill::rig::{
    AFTER_JOIN, BEFORE_JOIN, LOCAL_NICKNAME, World, world,
};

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

/// A page that does not run out of local history does not ask anyone.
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
