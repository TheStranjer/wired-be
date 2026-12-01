//! `/messages` over a DAG that forked, and the `end` of pages at the edges of history.

use super::paging_support::{World, chunk_ids, encode};
use crate::{matrix::sync::token::TopologicalToken, models::matrix_event::MatrixEvent};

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

/// Events persisted out of depth order are all scrolled back through (Complement `TestNetworkPartitionOrdering`).
///
/// Events 1 to 4 are persisted at depths 2000 to 2003, then the other branch's
/// 1' at depth 2000, then 5 to 7 above both. The `prev_batch` of a sync whose
/// timeline starts at 1' must scroll back through 4, 3, 2 and 1.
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
    let token = &world.alice.token;
    let from = token_at(&prime);

    let body = world.ok(token, &format!("dir=b&limit=4&from={from}")).await;

    assert_eq!(
        chunk_ids(&body),
        ids(&["e4", "e3", "e2", "e1"]),
        "everything persisted before 1', deepest first"
    );
    let end = encode(body["end"].as_str().expect("an end token"));
    let rest = world.ok(token, &format!("dir=b&limit=4&from={end}")).await;
    assert_eq!(
        chunk_ids(&rest),
        ids(&["alice_join", "create"]),
        "the next page continues below 1 without repeating or skipping"
    );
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
