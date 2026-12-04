//! The `start` and `end` of `/context` as `/messages` reads them (Complement `TestJumpToDateEndpoint`).
//!
//! As in Synapse, `start` and `end` of a `limit=0` context of an event sit on
//! either side of it: backwards from `end` and forwards from `start` include
//! the event, backwards from `start` and forwards from `end` do not.

use super::paging_support::{Timeline, World, chunk_ids, encode};
use crate::{
    matrix::sync::token::TopologicalToken,
    models::matrix_event::{MatrixEvent, TimelinePosition},
};

/// Owned strings from literals.
fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// The four `/messages` walks from the `start` and `end` of the `limit=0` context of an event.
struct Walks {
    /// `dir=b` from `end`.
    back_from_end: Vec<String>,
    /// `dir=f` from `start`.
    forward_from_start: Vec<String>,
    /// `dir=b` from `start`.
    back_from_start: Vec<String>,
    /// `dir=f` from `end`.
    forward_from_end: Vec<String>,
}

/// The `/messages` chunk of a walk `dir` from `token`.
async fn chunk_from(world: &World, dir: &str, token: &str) -> Vec<String> {
    let query = format!("dir={dir}&limit=20&from={}", encode(token));
    chunk_ids(&world.ok(&world.alice.token, &query).await)
}

/// The [`Walks`] around the event `$name`.
async fn walks_around(world: &World, name: &str) -> Walks {
    let context = world.context(&world.alice.token, name, "limit=0").await;
    let start = context["start"].as_str().expect("a start token");
    let end = context["end"].as_str().expect("an end token");
    assert!(
        context["events_before"]
            .as_array()
            .is_some_and(Vec::is_empty)
            && context["events_after"]
                .as_array()
                .is_some_and(Vec::is_empty),
        "limit=0 returns no neighbours: {context}"
    );
    Walks {
        back_from_end: chunk_from(world, "b", end).await,
        forward_from_start: chunk_from(world, "f", start).await,
        back_from_start: chunk_from(world, "b", start).await,
        forward_from_end: chunk_from(world, "f", end).await,
    }
}

/// Messages `a`, `b` and `c` at depths 2000 to 2002, live or backfilled.
async fn three_messages(world: &World, room: &mut Timeline, backfilled: bool) -> Vec<MatrixEvent> {
    let alice = world.who("alice");
    let mut stored = Vec::new();
    for (name, depth) in [("a", 2000), ("b", 2001), ("c", 2002)] {
        stored.push(if backfilled {
            room.backfilled_at(name, &alice, depth).await
        } else {
            room.message_at(name, &alice, depth).await
        });
    }
    stored
}

#[tokio::test]
async fn the_tokens_of_a_live_event_sit_on_either_side_of_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let _stored = three_messages(&world, &mut room, false).await;

    let walks = walks_around(&world, "b").await;

    assert_eq!(
        walks.back_from_end,
        ids(&["b", "a", "alice_join", "create"]),
        "back from end: b and what is before it"
    );
    assert_eq!(
        walks.forward_from_start,
        ids(&["b", "c"]),
        "forward from start: b and what follows"
    );
    assert_eq!(
        walks.back_from_start,
        ids(&["a", "alice_join", "create"]),
        "back from start: what is before b"
    );
    assert_eq!(
        walks.forward_from_end,
        ids(&["c"]),
        "forward from end: what follows b"
    );
}

/// The Complement case: a backfilled event's `end` has a negative stream part, and paging back from it includes the event.
#[tokio::test]
async fn the_tokens_of_a_backfilled_event_sit_on_either_side_of_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let stored = three_messages(&world, &mut room, true).await;
    let _live = room.message_at("d", &world.who("alice"), 2003).await;
    let middle = stored.get(1).expect("b is stored");
    assert!(middle.stream_ordering < 0, "b is backfilled");
    let context = world.context(&world.alice.token, "b", "limit=0").await;
    let at_b = TopologicalToken::from(TimelinePosition {
        topological_ordering: middle.topological_ordering,
        stream_ordering: middle.stream_ordering,
    });
    assert_eq!(
        context["end"],
        at_b.to_string(),
        "the end is at b, its stream ordering in two's complement"
    );

    let walks = walks_around(&world, "b").await;

    assert_eq!(
        walks.back_from_end,
        ids(&["b", "a", "alice_join", "create"]),
        "back from end: b and what is before it"
    );
    assert!(
        walks.forward_from_start.contains(&"b".to_owned()),
        "forward from start includes b: {:?}",
        walks.forward_from_start
    );
    assert!(
        !walks.back_from_start.contains(&"b".to_owned()),
        "back from start leaves b out: {:?}",
        walks.back_from_start
    );
    assert_eq!(
        walks.forward_from_end,
        ids(&["c", "d"]),
        "forward from end: what follows b"
    );
}
