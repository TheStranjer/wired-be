//! `/messages` over a DAG that forked or was backfilled, and the `end` of pages at the edges of history.

use serde_json::Value;

use super::paging_support::{Timeline, World, chunk_ids, encode};
use crate::{
    matrix::sync::token::{StreamToken, TopologicalToken},
    models::matrix_event::MatrixEvent,
};

/// Owned strings from literals.
fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// The `/messages` token at `event`, as a query string value.
fn token_at(event: &MatrixEvent) -> String {
    let token = TopologicalToken {
        topological: u64::try_from(event.topological_ordering).expect("a position"),
        stream: u64::try_from(event.stream_ordering).expect("a position"),
    };
    encode(&token.to_string())
}

/// Every page of a backwards walk from `from`, `limit` events at a time.
///
/// It stops at the page without an `end`, and fails if none comes.
async fn walk_back(world: &World, from: Option<&str>, limit: usize) -> Vec<Value> {
    let mut query = format!("dir=b&limit={limit}");
    if let Some(token) = from {
        query = format!("{query}&from={}", encode(token));
    }
    let mut pages = Vec::new();
    for _ in 0..30 {
        let body = world.ok(&world.alice.token, &query).await;
        let end = body["end"].as_str().map(encode);
        pages.push(body);
        let Some(next) = end else {
            return pages;
        };
        query = format!("dir=b&limit={limit}&from={next}");
    }
    panic!("the walk never ended: {pages:?}");
}

/// The events of all of `pages`, in order.
fn walked(pages: &[Value]) -> Vec<String> {
    pages.iter().flat_map(chunk_ids).collect()
}

/// Events persisted out of depth order are all scrolled back through (Complement `TestNetworkPartitionOrdering`).
///
/// Events 1 to 4 are persisted at depths 2000 to 2003, then the other branch's
/// 1' at depth 2000, then 5 to 7 above both. The `prev_batch` of a sync whose
/// timeline starts at 1', and a sync token just before 1', must both scroll
/// back through 4, 3, 2 and 1, giving each event once.
#[tokio::test]
async fn scrollback_from_a_fork_reaches_the_deeper_branch() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let alice = world.who("alice");
    let _first = room.message_at("e1", &alice, 2000).await;
    let _second = room.message_at("e2", &alice, 2001).await;
    let _third = room.message_at("e3", &alice, 2002).await;
    let _fourth = room.message_at("e4", &alice, 2003).await;
    let prime = room.message_at("p1", &alice, 2000).await;
    for (name, depth) in [("e5", 2004), ("e6", 2005), ("e7", 2006)] {
        let _event = room.message_at(name, &alice, depth).await;
    }
    let prev_batch = TopologicalToken::before_timeline(db.pool(), &prime)
        .await
        .expect("a prev_batch")
        .to_string();
    let stream = StreamToken {
        rooms: u64::try_from(prime.stream_ordering - 1).expect("a position"),
        ..StreamToken::default()
    }
    .to_string();
    let expected = ids(&["e4", "e3", "e2", "p1", "e1", "alice_join", "create"]);

    for from in [prev_batch, stream] {
        let pages = walk_back(&world, Some(&from), 4).await;

        assert_eq!(walked(&pages), expected, "both branches from {from}");
    }
}

/// The `prev_batch` of a timeline in a straight history is the position of its first event.
#[tokio::test]
async fn a_prev_batch_without_a_fork_is_the_first_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let alice = world.who("alice");
    let _first = room.message_at("a", &alice, 2000).await;
    let second = room.message_at("b", &alice, 2001).await;

    let token = TopologicalToken::before_timeline(db.pool(), &second)
        .await
        .expect("a prev_batch");

    assert_eq!(encode(&token.to_string()), token_at(&second), "at b");
}

/// A room with eight backfilled messages, `old1` (oldest) to `old8`, below three live ones.
///
/// They are stored oldest first, so their negative stream orderings decrease
/// as their depths increase.
async fn backfilled_room(world: &World, room: &mut Timeline) -> Vec<MatrixEvent> {
    let alice = world.who("alice");
    let mut old = Vec::new();
    for (number, depth) in (1..=8).zip(2000..) {
        old.push(
            room.backfilled_at(&format!("old{number}"), &alice, depth)
                .await,
        );
    }
    for (number, depth) in (1..=3).zip(2008..) {
        let _live = room
            .message_at(&format!("new{number}"), &alice, depth)
            .await;
    }
    old
}

/// Everything in a [`backfilled_room`], newest first.
fn backfilled_history() -> Vec<String> {
    let live = (1..=3).rev().map(|number| format!("new{number}"));
    let old = (1..=8).rev().map(|number| format!("old{number}"));
    let founding = ids(&["alice_join", "create"]);
    live.chain(old).chain(founding).collect()
}

/// Paging back over backfilled history gives every event once and ends (Complement `TestMessagesOverFederation`).
#[tokio::test]
async fn paging_back_over_backfilled_history_ends() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let old = backfilled_room(&world, &mut room).await;
    let orderings: Vec<i64> = old.iter().map(|event| event.stream_ordering).collect();
    assert!(
        orderings.iter().all(|ordering| *ordering < 0)
            && orderings.is_sorted_by(|older, newer| older > newer),
        "negative, decreasing with depth: {orderings:?}"
    );

    for limit in [3, 10] {
        let pages = walk_back(&world, None, limit).await;

        assert_eq!(walked(&pages), backfilled_history(), "limit {limit}");
        let last = pages.last().expect("a page");
        assert!(last.get("end").is_none(), "the last page has no end");
    }
}

/// A page that ends exactly at the create event is followed by an empty one without `end`.
#[tokio::test]
async fn the_page_after_the_create_event_is_empty_and_last() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let _old = backfilled_room(&world, &mut room).await;
    let all = backfilled_history().len();

    let pages = walk_back(&world, None, all).await;

    assert_eq!(pages.len(), 2, "one full page and one empty one");
    assert_eq!(walked(&pages), backfilled_history(), "all in the first");
    let first = pages.first().expect("a first page");
    assert!(first.get("end").is_some(), "events came, so an end");
    let last = pages.last().expect("a last page");
    assert!(chunk_ids(last).is_empty(), "nothing is left");
    assert!(last.get("end").is_none(), "an empty page has no end");
}

/// Events persisted later at a lower depth (a filled gap) are found in depth order.
#[tokio::test]
async fn scrollback_includes_events_persisted_later_at_a_lower_depth() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let alice = world.who("alice");
    let _first = room.message_at("e1", &alice, 2000).await;
    let second = room.message_at("e2", &alice, 2001).await;
    let _gap = room.message_at("gap", &alice, 1500).await;
    let from = token_at(&second);

    let body = world
        .ok(&world.alice.token, &format!("dir=b&from={from}"))
        .await;

    assert_eq!(
        chunk_ids(&body),
        ids(&["e1", "gap", "alice_join", "create"]),
        "the gap-filling event sits between 1 and the room's start"
    );
}

/// Events of the same depth are ordered by stream and a token excludes its own event.
#[tokio::test]
async fn scrollback_orders_same_depth_events_by_stream() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let alice = world.who("alice");
    let _first = room.message_at("a", &alice, 2000).await;
    let second = room.message_at("b", &alice, 2000).await;
    let _third = room.message_at("c", &alice, 2000).await;
    let from = token_at(&second);

    let body = world
        .ok(&world.alice.token, &format!("dir=b&from={from}&limit=1"))
        .await;

    assert_eq!(chunk_ids(&body), ids(&["a"]), "only what is before b");
}

/// A filtered page that holds one event still has `start` and `end` (Complement `TestRoomImageRoundtrip`).
#[tokio::test]
async fn a_one_event_page_at_the_start_of_the_room_has_an_end() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let _room = world.room(db.pool(), None).await;
    let filter = encode(r#"{"types":["m.room.create"]}"#);

    let body = world
        .ok(&world.alice.token, &format!("dir=b&filter={filter}"))
        .await;

    assert_eq!(chunk_ids(&body), ids(&["create"]), "the one event");
    assert!(body["start"].is_string(), "a start: {body}");
    let end = body["end"].as_str().expect("an end");
    let after = world
        .ok(
            &world.alice.token,
            &format!("dir=b&filter={filter}&from={}", encode(end)),
        )
        .await;
    assert!(chunk_ids(&after).is_empty(), "nothing more");
    assert!(after.get("end").is_none(), "an empty page has no end");
}
