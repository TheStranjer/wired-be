//! `/messages` over a DAG that forked or was backfilled, and the `end` of pages at the edges of history.

use super::paging_support::{Timeline, World, chunk_ids, encode, walked};
use crate::{
    matrix::sync::token::{StreamToken, TopologicalToken},
    models::matrix_event::MatrixEvent,
};

/// Owned strings from literals.
fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// The `/messages` token at `event` less `below` in the stream part, as a query string value.
fn token_at(event: &MatrixEvent, below: i64) -> String {
    let token = TopologicalToken {
        topological: u64::try_from(event.topological_ordering).expect("a position"),
        stream: u64::try_from(event.stream_ordering - below).expect("a position"),
    };
    encode(&token.to_string())
}

/// Scrolling back from a sync `prev_batch` gives what was persisted before the timeline (Complement `TestNetworkPartitionOrdering`).
///
/// Events 1 to 4 are persisted at depths 2000 to 2003, then the other branch's
/// 1' at depth 2000, then 5 to 7 above both. A sync timeline `[1', 5, 6, 7]`
/// has a `prev_batch` just before 1' in the stream, so paging back from it
/// gives 4, 3, 2 and 1, and never 1', which the timeline already held.
#[tokio::test]
async fn scrollback_from_a_prev_batch_gives_what_was_persisted_before_it() {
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
    let prev_batch = StreamToken::default().prev_batch(&prime);

    let pages = world.walk_back(Some(&prev_batch), 4).await;

    let first = pages.first().expect("a first page");
    assert_eq!(
        chunk_ids(first),
        ids(&["e4", "e3", "e2", "e1"]),
        "the first page, as Complement checks it"
    );
    assert_eq!(
        walked(&pages),
        ids(&["e4", "e3", "e2", "e1", "alice_join", "create"]),
        "the rest of history, without 1'"
    );
}

/// Both branches of a fork before a sync timeline are scrolled back through, each once.
///
/// `x` and `y` are both at depth 2001, on two branches from `root`; the
/// timeline starts at `z`, which merges them.
#[tokio::test]
async fn scrollback_from_a_prev_batch_reaches_both_branches_of_a_fork() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let alice = world.who("alice");
    let _root = room.message_at("root", &alice, 2000).await;
    let _left = room.message_at("x", &alice, 2001).await;
    let _right = room.message_at("y", &alice, 2001).await;
    let merge = room.message_at("z", &alice, 2002).await;
    let prev_batch = StreamToken::default().prev_batch(&merge);
    let expected = ids(&["y", "x", "root", "alice_join", "create"]);

    for limit in [1, 2, 10] {
        let pages = world.walk_back(Some(&prev_batch), limit).await;

        assert_eq!(walked(&pages), expected, "limit {limit}");
    }
}

/// Paging back one event at a time from the end of the room visits every event once and ends.
#[tokio::test]
async fn a_one_event_walk_from_the_end_visits_every_event_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let alice = world.who("alice");
    let _first = room.message_at("a", &alice, 2000).await;
    let _twin = room.message_at("b", &alice, 2001).await;
    let _other = room.message_at("c", &alice, 2001).await;
    let _last = room.message_at("d", &alice, 2002).await;

    let pages = world.walk_back(None, 1).await;

    assert_eq!(
        walked(&pages),
        ids(&["d", "c", "b", "a", "alice_join", "create"]),
        "each once, the same depth by stream"
    );
    let last = pages.last().expect("a last page");
    assert!(
        chunk_ids(last).is_empty(),
        "the walk ends with an empty page"
    );
    assert!(last.get("end").is_none(), "which has no end");
}

/// The `prev_batch` of a timeline in a straight history leaves out the timeline's first event.
#[tokio::test]
async fn a_prev_batch_without_a_fork_starts_before_the_first_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let alice = world.who("alice");
    let _first = room.message_at("a", &alice, 2000).await;
    let second = room.message_at("b", &alice, 2001).await;
    let prev_batch = StreamToken::default().prev_batch(&second);

    let pages = world.walk_back(Some(&prev_batch), 10).await;

    assert_eq!(
        walked(&pages),
        ids(&["a", "alice_join", "create"]),
        "everything before b"
    );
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

    for limit in [1, 3, 10] {
        let pages = world.walk_back(None, limit).await;

        assert_eq!(walked(&pages), backfilled_history(), "limit {limit}");
        let last = pages.last().expect("a page");
        assert!(last.get("end").is_none(), "the last page has no end");
    }
}

/// A sync token below every live event bounds the stream ordering alone, so it includes every backfilled event.
///
/// The first page holds only backfilled events. Its `end` is a topological
/// token, as in Synapse, so the pages after it go on in depth order and reach
/// the room's founding events too.
#[tokio::test]
async fn a_stream_token_includes_every_backfilled_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let _old = backfilled_room(&world, &mut room).await;
    let zero = StreamToken::default().to_string();

    let pages = world.walk_back(Some(&zero), 4).await;

    let first = pages.first().expect("a first page");
    assert_eq!(
        chunk_ids(first),
        ids(&["old8", "old7", "old6", "old5"]),
        "the deepest backfilled events; nothing live is at or below 0"
    );
    let old = (1..=8).rev().map(|number| format!("old{number}"));
    let founding = ids(&["alice_join", "create"]);
    assert_eq!(
        walked(&pages),
        old.chain(founding).collect::<Vec<_>>(),
        "then on by depth"
    );
}

/// A page that ends exactly at the create event is followed by an empty one without `end`.
#[tokio::test]
async fn the_page_after_the_create_event_is_empty_and_last() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let _old = backfilled_room(&world, &mut room).await;
    let all = backfilled_history().len();

    let pages = world.walk_back(None, all).await;

    assert_eq!(pages.len(), 2, "one full page and one empty one");
    assert_eq!(walked(&pages), backfilled_history(), "all in the first");
    let first = pages.first().expect("a first page");
    assert!(first.get("end").is_some(), "events came, so an end");
    let last = pages.last().expect("a last page");
    assert!(chunk_ids(last).is_empty(), "nothing is left");
    assert!(last.get("end").is_none(), "an empty page has no end");
}

/// Events persisted later at a lower depth (a filled gap) are found in depth order.
///
/// The token at `e2` sits just after it, so a backwards page from it starts
/// with `e2` (before WBE-1144 it left `e2` out).
#[tokio::test]
async fn scrollback_includes_events_persisted_later_at_a_lower_depth() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let alice = world.who("alice");
    let _first = room.message_at("e1", &alice, 2000).await;
    let second = room.message_at("e2", &alice, 2001).await;
    let _gap = room.message_at("gap", &alice, 1500).await;
    let from = token_at(&second, 0);

    let body = world
        .ok(&world.alice.token, &format!("dir=b&from={from}"))
        .await;

    assert_eq!(
        chunk_ids(&body),
        ids(&["e2", "e1", "gap", "alice_join", "create"]),
        "the gap-filling event sits between 1 and the room's start"
    );
}

/// Events of the same depth are ordered by stream; a token sits just after its own event.
///
/// Before WBE-1144 a token left its own event out; now `t<b>` gives `b` first,
/// and the token one below `b` in the stream (what a page ending on `b` hands
/// out) gives `a`.
#[tokio::test]
async fn scrollback_orders_same_depth_events_by_stream() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let alice = world.who("alice");
    let _first = room.message_at("a", &alice, 2000).await;
    let second = room.message_at("b", &alice, 2000).await;
    let _third = room.message_at("c", &alice, 2000).await;
    let token = &world.alice.token;

    let at = world
        .ok(
            token,
            &format!("dir=b&from={}&limit=2", token_at(&second, 0)),
        )
        .await;
    let below = world
        .ok(
            token,
            &format!("dir=b&from={}&limit=1", token_at(&second, 1)),
        )
        .await;

    assert_eq!(chunk_ids(&at), ids(&["b", "a"]), "b and what is before it");
    assert_eq!(chunk_ids(&below), ids(&["a"]), "only what is before b");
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
