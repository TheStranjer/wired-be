//! Tests of `GET /rooms/{roomId}/messages`, through the area's router.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::paging_support::{ROOM, Timeline, World, chunk_ids, encode, state_ids};
use crate::{
    matrix::{
        client::messages::{page_limit, parse_direction},
        filter::EventFilter,
        sync::token::{StreamToken, TopologicalToken},
    },
    models::{
        matrix_event::{Direction, MatrixEvent},
        matrix_filter,
        matrix_room_state::forget_room,
    },
};

/// Owned strings from literals.
fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// The sync token whose rooms position is that of `event`.
fn sync_token(event: &MatrixEvent) -> String {
    StreamToken {
        rooms: u64::try_from(event.stream_ordering).expect("a position"),
        ..StreamToken::default()
    }
    .to_string()
}

/// The `/messages` token at `event`: just after it.
fn topological_token(event: &MatrixEvent) -> String {
    TopologicalToken {
        topological: u64::try_from(event.topological_ordering).expect("a position"),
        stream: u64::try_from(event.stream_ordering).expect("a position"),
    }
    .to_string()
}

/// The `/messages` token just below `event`, which a backwards page ending on it hands out.
fn token_below(event: &MatrixEvent) -> String {
    TopologicalToken {
        topological: u64::try_from(event.topological_ordering).expect("a position"),
        stream: u64::try_from(event.stream_ordering - 1).expect("a position"),
    }
    .to_string()
}

/// The `end` token of a response, as a query string value.
fn end_of(body: &Value) -> String {
    encode(body["end"].as_str().expect("an end token"))
}

/// Stores a message from Alice for each of `names`.
async fn alice_says(world: &World, room: &mut Timeline, names: &[&str]) -> Vec<MatrixEvent> {
    let alice = world.who("alice");
    let mut stored = Vec::new();
    for name in names {
        stored.push(room.message(name, &alice).await);
    }
    stored
}

/// Asserts a refusal's status and `errcode`.
fn assert_rejected(result: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(result.0, status, "status of {}", result.1);
    assert_eq!(result.1["errcode"], errcode, "errcode of {}", result.1);
}

/// Backward paging walks from the newest event to the start of the room.
#[tokio::test]
async fn backward_paging_walks_to_the_start_of_history() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let messages = alice_says(&world, &mut room, &["m1", "m2", "m3", "m4", "m5"]).await;
    let token = &world.alice.token;

    let first = world.ok(token, "dir=b&limit=3").await;
    assert_eq!(chunk_ids(&first), ids(&["m5", "m4", "m3"]), "newest first");
    assert!(
        first["start"]
            .as_str()
            .expect("a start")
            .parse::<StreamToken>()
            .is_ok(),
        "the default start is a sync token"
    );
    assert_eq!(
        first["end"],
        token_below(&messages[2]),
        "the end is just below the last event returned"
    );
    assert!(first.get("state").is_none(), "no lazy members unasked");

    let second = world
        .ok(token, &format!("dir=b&limit=3&from={}", end_of(&first)))
        .await;
    assert_eq!(
        chunk_ids(&second),
        ids(&["m2", "m1", "alice_join"]),
        "the next page continues"
    );
    assert_eq!(
        second["start"], first["end"],
        "a page starts at the last end"
    );

    let third = world
        .ok(token, &format!("dir=b&limit=3&from={}", end_of(&second)))
        .await;
    assert_eq!(chunk_ids(&third), ids(&["create"]), "the start of the room");
    assert!(
        third.get("end").is_some(),
        "a page with events has an end, even at the start of the room"
    );

    let fourth = world
        .ok(token, &format!("dir=b&limit=3&from={}", end_of(&third)))
        .await;
    assert!(chunk_ids(&fourth).is_empty(), "nothing is left");
    assert!(fourth.get("end").is_none(), "no end once history runs out");
}

/// Forward paging walks from the start of the room to its newest event.
#[tokio::test]
async fn forward_paging_walks_to_the_newest_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let messages = alice_says(&world, &mut room, &["m1", "m2", "m3", "m4", "m5"]).await;
    let token = &world.alice.token;

    let first = world.ok(token, "dir=f&limit=3").await;
    assert_eq!(
        chunk_ids(&first),
        ids(&["create", "alice_join", "m1"]),
        "oldest first"
    );
    let second = world
        .ok(token, &format!("dir=f&limit=3&from={}", end_of(&first)))
        .await;
    assert_eq!(chunk_ids(&second), ids(&["m2", "m3", "m4"]), "continues");
    assert_eq!(
        second["end"],
        topological_token(&messages[3]),
        "the end of a forwards page is at its last event"
    );
    let third = world
        .ok(token, &format!("dir=f&limit=3&from={}", end_of(&second)))
        .await;
    assert_eq!(chunk_ids(&third), ids(&["m5"]), "the newest event");
    assert!(
        third.get("end").is_some(),
        "a page with events has an end, even at the newest event"
    );

    let fourth = world
        .ok(token, &format!("dir=f&limit=3&from={}", end_of(&third)))
        .await;
    assert!(chunk_ids(&fourth).is_empty(), "nothing is newer");
    assert!(fourth.get("end").is_none(), "no end at the newest event");
}

/// A page that holds exactly the rest of history still has an `end`; the next page is empty.
#[tokio::test]
async fn a_page_that_ends_exactly_at_history_has_an_end() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let _messages = alice_says(&world, &mut room, &["m1", "m2", "m3", "m4", "m5"]).await;
    let token = &world.alice.token;

    let exact = world.ok(token, "dir=b&limit=7").await;
    assert_eq!(chunk_ids(&exact).len(), 7, "all seven events");
    assert!(exact.get("end").is_some(), "events came, so an end");
    let beyond = world
        .ok(token, &format!("dir=b&limit=7&from={}", end_of(&exact)))
        .await;
    assert!(chunk_ids(&beyond).is_empty(), "nothing is left");
    assert!(beyond.get("end").is_none(), "an empty page has no end");

    let short = world.ok(token, "dir=b&limit=6").await;
    assert_eq!(chunk_ids(&short).len(), 6, "six events");
    assert!(short.get("end").is_some(), "one event is left, so an end");

    let default = world.ok(token, "dir=f").await;
    assert_eq!(chunk_ids(&default).len(), 7, "the default limit is 10");
    assert!(default.get("end").is_some(), "events came, so an end");
    let after = world
        .ok(token, &format!("dir=f&from={}", end_of(&default)))
        .await;
    assert!(chunk_ids(&after).is_empty(), "nothing follows");
    assert!(after.get("end").is_none(), "no end after everything");
}

/// A sync token bounds the stream ordering: backwards it includes the event at it, forwards it does not.
#[tokio::test]
async fn sync_tokens_page_in_both_directions() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let messages = alice_says(&world, &mut room, &["m1", "m2", "m3", "m4", "m5"]).await;
    let token = &world.alice.token;
    let from = encode(&sync_token(&messages[2]));

    let back = world.ok(token, &format!("dir=b&limit=2&from={from}")).await;
    assert_eq!(
        chunk_ids(&back),
        ids(&["m3", "m2"]),
        "back includes the event"
    );
    assert_eq!(back["start"], sync_token(&messages[2]), "start echoes from");
    let further = world
        .ok(token, &format!("dir=b&limit=2&from={}", end_of(&back)))
        .await;
    assert_eq!(chunk_ids(&further), ids(&["m1", "alice_join"]), "and on");

    let forward = world.ok(token, &format!("dir=f&from={from}")).await;
    assert_eq!(
        chunk_ids(&forward),
        ids(&["m4", "m5"]),
        "forward is after it"
    );
    assert!(forward.get("end").is_some(), "events came, so an end");
}

/// A `/messages` token sits just after the event it names, as in Synapse.
///
/// Backwards from it includes the event, forwards from it does not. Before
/// WBE-1144 the token left the event out both ways.
#[tokio::test]
async fn a_topological_token_sits_just_after_its_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let messages = alice_says(&world, &mut room, &["m1", "m2", "m3", "m4", "m5"]).await;
    let token = &world.alice.token;
    let from = encode(&topological_token(&messages[2]));
    let below = encode(&token_below(&messages[2]));

    let back = world.ok(token, &format!("dir=b&limit=2&from={from}")).await;
    assert_eq!(chunk_ids(&back), ids(&["m3", "m2"]), "back, with m3");
    let forward = world.ok(token, &format!("dir=f&limit=2&from={from}")).await;
    assert_eq!(
        chunk_ids(&forward),
        ids(&["m4", "m5"]),
        "forward, without m3"
    );
    let back_below = world
        .ok(token, &format!("dir=b&limit=2&from={below}"))
        .await;
    assert_eq!(
        chunk_ids(&back_below),
        ids(&["m2", "m1"]),
        "back from just below m3"
    );
    let forward_below = world
        .ok(token, &format!("dir=f&limit=2&from={below}"))
        .await;
    assert_eq!(
        chunk_ids(&forward_below),
        ids(&["m3", "m4"]),
        "forward from just below m3"
    );
}

/// `to` stops the walk, with either kind of token.
#[tokio::test]
async fn to_stops_the_walk() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let messages = alice_says(&world, &mut room, &["m1", "m2", "m3", "m4", "m5"]).await;
    let token = &world.alice.token;

    let stop = encode(&topological_token(&messages[1]));
    let back = world.ok(token, &format!("dir=b&to={stop}")).await;
    assert_eq!(
        chunk_ids(&back),
        ids(&["m5", "m4", "m3"]),
        "back stops at m2"
    );
    assert!(back.get("end").is_some(), "events came, so an end");
    let beyond = world
        .ok(token, &format!("dir=b&to={stop}&from={}", end_of(&back)))
        .await;
    assert!(chunk_ids(&beyond).is_empty(), "the walk reached its bound");
    assert!(beyond.get("end").is_none(), "an empty page has no end");

    let from = encode(&sync_token(&messages[0]));
    let until = encode(&sync_token(&messages[2]));
    let forward = world
        .ok(token, &format!("dir=f&from={from}&to={until}"))
        .await;
    assert_eq!(
        chunk_ids(&forward),
        ids(&["m2", "m3"]),
        "forward includes m3"
    );
}

/// Events that are outliers, rejected or soft-failed never appear.
#[tokio::test]
async fn outliers_rejected_and_soft_failed_events_are_left_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let _messages = alice_says(&world, &mut room, &["m1", "m2", "m3", "m4", "m5"]).await;
    room.soft_fail("$m2").await;
    room.make_outlier("$m3").await;
    room.reject("$m4").await;

    let body = world.ok(&world.alice.token, "dir=b").await;

    assert_eq!(
        chunk_ids(&body),
        ids(&["m5", "m1", "alice_join", "create"]),
        "only accepted timeline events"
    );
}

/// An inline filter and an uploaded one both apply before the page is cut.
#[tokio::test]
async fn the_filter_is_applied() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let bob = world.who("bob");
    let _join = room.member("bob_join", &bob, &bob, "join").await;
    let _messages = alice_says(&world, &mut room, &["m1", "m2", "m3"]).await;
    let _reply = room.message("b1", &bob).await;
    let token = &world.alice.token;

    let only_messages = encode(r#"{"types":["m.room.message"]}"#);
    let typed = world
        .ok(token, &format!("dir=b&filter={only_messages}"))
        .await;
    assert_eq!(
        chunk_ids(&typed),
        ids(&["b1", "m3", "m2", "m1"]),
        "only messages"
    );

    let senders = encode(&json!({"senders": [bob], "limit": 5}).to_string());
    let by_sender = world.ok(token, &format!("dir=b&filter={senders}")).await;
    assert_eq!(
        chunk_ids(&by_sender),
        ids(&["b1", "bob_join"]),
        "only Bob's events"
    );

    let limited = encode(r#"{"types":["m.room.message"],"limit":2}"#);
    let short = world.ok(token, &format!("dir=b&filter={limited}")).await;
    assert_eq!(chunk_ids(&short), ids(&["b1", "m3"]), "the filter's limit");
    assert!(short.get("end").is_some(), "more history remains");
    let longer = world
        .ok(token, &format!("dir=b&limit=3&filter={limited}"))
        .await;
    assert_eq!(chunk_ids(&longer), ids(&["b1", "m3", "m2"]), "limit wins");

    let stored = json!({"room": {"timeline": {"not_senders": [bob], "limit": 2}}});
    let id = matrix_filter::insert(db.pool(), world.alice.id, &stored)
        .await
        .expect("the filter stores");
    let uploaded = world.ok(token, &format!("dir=b&filter={id}")).await;
    assert_eq!(
        chunk_ids(&uploaded),
        ids(&["m3", "m2"]),
        "an uploaded filter"
    );
}

/// `event_fields` of a whole filter trims the events returned.
#[tokio::test]
async fn event_fields_trim_the_events() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let _messages = alice_says(&world, &mut room, &["m1"]).await;
    let filter = json!({
        "event_fields": ["type", "content.body"],
        "room": {"timeline": {"types": ["m.room.message"]}},
    });

    let body = world
        .ok(
            &world.alice.token,
            &format!("dir=b&filter={}", encode(&filter.to_string())),
        )
        .await;

    assert_eq!(
        body["chunk"],
        json!([{"type": "m.room.message", "content": {"body": "m1"}}]),
        "only the named fields"
    );
}

/// History visibility hides what a joined-only room sent before the caller joined.
#[tokio::test]
async fn visibility_hides_events_from_before_a_join() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), Some("joined")).await;
    let _early = alice_says(&world, &mut room, &["m1", "m2"]).await;
    let bob = world.who("bob");
    let _join = room.member("bob_join", &bob, &bob, "join").await;
    let _late = alice_says(&world, &mut room, &["m3"]).await;
    let _reply = room.message("b1", &bob).await;

    let seen = world.ok(&world.bob.token, "dir=b").await;
    assert_eq!(
        chunk_ids(&seen),
        ids(&["b1", "m3", "bob_join", "create"]),
        "Bob sees what happened since he joined, and the create event from before the setting"
    );
    let beyond = world
        .ok(&world.bob.token, &format!("dir=b&from={}", end_of(&seen)))
        .await;
    assert!(
        chunk_ids(&beyond).is_empty() && beyond.get("end").is_none(),
        "the hidden rest is not more history"
    );

    let all = world.ok(&world.alice.token, "dir=b").await;
    assert_eq!(
        chunk_ids(&all),
        ids(&["b1", "m3", "bob_join", "m2", "m1", "alice_join", "create"]),
        "Alice sees all but the setting, which came before she joined"
    );
}

/// A former member pages only up to when they left.
#[tokio::test]
async fn a_former_member_sees_history_up_to_their_leave() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let carol = world.who("carol");
    let _join = room.member("carol_join", &carol, &carol, "join").await;
    let _before = alice_says(&world, &mut room, &["m1", "m2"]).await;
    let _leave = room.member("carol_leave", &carol, &carol, "leave").await;
    let _after = alice_says(&world, &mut room, &["m3", "m4"]).await;

    let body = world.ok(&world.carol.token, "dir=b").await;

    assert_eq!(
        chunk_ids(&body),
        ids(&["carol_leave", "m2", "m1", "carol_join"]),
        "nothing after the leave"
    );
}

/// A former member who forgets the room can no longer page it.
#[tokio::test]
async fn a_forgotten_room_cannot_be_paged() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let carol = world.who("carol");
    let _join = room.member("carol_join", &carol, &carol, "join").await;
    let _before = alice_says(&world, &mut room, &["m1"]).await;
    let _leave = room.member("carol_leave", &carol, &carol, "leave").await;

    let readable = world.get(&world.carol.token, "dir=b").await;
    let forgot = forget_room(db.pool(), ROOM, &carol).await.expect("forgets");
    let refused = world.get(&world.carol.token, "dir=b").await;

    assert_eq!(readable.0, StatusCode::OK, "left: {}", readable.1);
    assert!(forgot, "the left room was forgotten");
    assert_rejected(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// Hidden events are skipped across batches, up to five of them per request.
#[tokio::test]
async fn hidden_events_are_skipped_up_to_five_batches() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let carol = world.who("carol");
    let _join = room.member("carol_join", &carol, &carol, "join").await;
    let _before = alice_says(&world, &mut room, &["m1"]).await;
    let _leave = room.member("carol_leave", &carol, &carol, "leave").await;
    let hidden: Vec<String> = (1..=12).map(|number| format!("h{number}")).collect();
    let names: Vec<&str> = hidden.iter().map(String::as_str).collect();
    let _after = alice_says(&world, &mut room, &names).await;
    let token = &world.carol.token;

    let first = world.ok(token, "dir=b&limit=2").await;
    assert!(
        chunk_ids(&first).is_empty(),
        "five batches of hidden events"
    );
    assert!(first.get("end").is_some(), "but history goes on");

    let second = world
        .ok(token, &format!("dir=b&limit=2&from={}", end_of(&first)))
        .await;
    assert_eq!(
        chunk_ids(&second),
        ids(&["carol_leave", "m1"]),
        "the next request gets past them"
    );
}

/// Lazy loading sends the members of the chunk's senders as `state`.
#[tokio::test]
async fn lazy_loading_sends_the_senders_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let (bob, carol) = (world.who("bob"), world.who("carol"));
    let _bob = room.member("bob_join", &bob, &bob, "join").await;
    let _carol = room.member("carol_join", &carol, &carol, "join").await;
    let _one = alice_says(&world, &mut room, &["m1"]).await;
    let _two = room.message("b1", &bob).await;
    let _three = alice_says(&world, &mut room, &["m2"]).await;
    let filter = encode(r#"{"types":["m.room.message"],"lazy_load_members":true}"#);

    let body = world
        .ok(&world.alice.token, &format!("dir=b&filter={filter}"))
        .await;

    assert_eq!(chunk_ids(&body), ids(&["m2", "b1", "m1"]), "the messages");
    assert_eq!(
        state_ids(&body),
        ids(&["alice_join", "bob_join"]),
        "only Alice's and Bob's members, not Carol's"
    );
    assert_eq!(
        body["state"][1]["content"]["membership"], "join",
        "member events in client form"
    );
}

/// `state` holds the members of the page's senders, the requester's own too, even when the chunk has them.
#[tokio::test]
async fn lazy_loading_keeps_members_the_chunk_holds() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let bob = world.who("bob");
    let _bob = room.member("bob_join", &bob, &bob, "join").await;
    let _one = alice_says(&world, &mut room, &["m1"]).await;
    let token = &world.alice.token;

    let lazy = encode(r#"{"lazy_load_members":true}"#);
    let plain = world.ok(token, &format!("dir=b&filter={lazy}")).await;
    assert!(
        chunk_ids(&plain).contains(&"alice_join".to_owned()),
        "the member events are in the chunk"
    );
    assert_eq!(
        state_ids(&plain),
        ids(&["alice_join", "bob_join"]),
        "state still has the members of the senders, the requester's own included"
    );

    let redundant = encode(r#"{"lazy_load_members":true,"include_redundant_members":true}"#);
    let repeated = world.ok(token, &format!("dir=b&filter={redundant}")).await;
    assert_eq!(
        state_ids(&repeated),
        ids(&["alice_join", "bob_join"]),
        "asking for redundant members changes nothing"
    );
}

/// A sync-token page whose only sender is the requester carries the requester's member (Complement `TestRoomMessagesLazyLoadingLocalUser`).
#[tokio::test]
async fn lazy_loading_sends_the_requesters_own_member() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let joined = room.message("m0", &world.who("alice")).await;
    let _later = alice_says(&world, &mut room, &["m1"]).await;
    let from = encode(&sync_token(&joined));
    let lazy = encode(r#"{"lazy_load_members":true}"#);

    let body = world
        .ok(
            &world.alice.token,
            &format!("dir=b&filter={lazy}&from={from}"),
        )
        .await;

    assert_eq!(
        chunk_ids(&body),
        ids(&["m0", "alice_join", "create"]),
        "the history up to the token"
    );
    assert_eq!(
        state_ids(&body),
        ids(&["alice_join"]),
        "only Alice's member"
    );
    assert_eq!(body["state"][0]["content"]["membership"], "join", "a join");
}

/// A caller who never joined the room is refused, even if invited.
#[tokio::test]
async fn a_caller_who_never_joined_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let mut room = world.room(db.pool(), None).await;
    let _invite = room
        .member(
            "bob_invite",
            &world.who("bob"),
            &world.who("alice"),
            "invite",
        )
        .await;
    let _messages = alice_says(&world, &mut room, &["m1"]).await;

    let stranger = world.get(&world.erin.token, "dir=b").await;
    assert_rejected(&stranger, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    let invited = world.get(&world.bob.token, "dir=b").await;
    assert_rejected(&invited, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    let anonymous = world.get("", "dir=b").await;
    assert_eq!(anonymous.0, StatusCode::UNAUTHORIZED, "a token is required");
}

/// Bad parameters are `M_MISSING_PARAM`, `M_INVALID_PARAM` and the filter errors.
#[tokio::test]
async fn bad_parameters_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let _room = world.room(db.pool(), None).await;
    let token = &world.alice.token;
    let bad = StatusCode::BAD_REQUEST;

    assert_rejected(&world.get(token, "").await, bad, "M_MISSING_PARAM");
    assert_rejected(&world.get(token, "dir=x").await, bad, "M_INVALID_PARAM");
    let cases = ["limit=abc", "limit=-1", "from=nonsense", "to=tnonsense"];
    for case in cases {
        let result = world.get(token, &format!("dir=b&{case}")).await;
        assert_rejected(&result, bad, "M_INVALID_PARAM");
    }
    assert_rejected(
        &world.get(token, "dir=b&filter=abc").await,
        bad,
        "M_INVALID_PARAM",
    );
    let not_json = world.get(token, "dir=b&filter=%7Bnope").await;
    assert_rejected(&not_json, bad, "M_NOT_JSON");
    let shape = world
        .get(token, "dir=b&filter=%7B%22limit%22%3A%22x%22%7D")
        .await;
    assert_rejected(&shape, bad, "M_BAD_JSON");
    let unknown = world.get(token, "dir=b&filter=424242").await;
    assert_rejected(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// A limit of zero returns nothing and stays where it was.
#[tokio::test]
async fn a_zero_limit_returns_an_empty_chunk() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::new(db.pool()).await;
    let _room = world.room(db.pool(), None).await;

    let body = world.ok(&world.alice.token, "dir=b&limit=0").await;

    assert!(chunk_ids(&body).is_empty(), "no events");
    assert_eq!(body["end"], body["start"], "the page did not move");
}

/// The page size is the parameter, else the filter's, at most 100.
#[test]
fn the_limit_is_clamped() {
    let plain = EventFilter::default();
    assert_eq!(page_limit(None, &plain).expect("a limit"), 10, "default");
    assert_eq!(page_limit(Some(5), &plain).expect("a limit"), 5, "given");
    assert_eq!(
        page_limit(Some(1000), &plain).expect("a limit"),
        100,
        "clamped"
    );
    assert_eq!(page_limit(Some(0), &plain).expect("a limit"), 0, "zero");
    assert!(page_limit(Some(-1), &plain).is_err(), "negative is refused");
    let own = EventFilter {
        limit: Some(7),
        ..EventFilter::default()
    };
    assert_eq!(page_limit(None, &own).expect("a limit"), 7, "the filter's");
    assert_eq!(
        page_limit(Some(3), &own).expect("a limit"),
        3,
        "the param wins"
    );
}

/// `dir` is `b` or `f` and nothing else.
#[test]
fn the_direction_is_b_or_f() {
    assert_eq!(
        parse_direction(Some("b")).expect("b"),
        Direction::Backwards,
        "b"
    );
    assert_eq!(
        parse_direction(Some("f")).expect("f"),
        Direction::Forwards,
        "f"
    );
    assert!(parse_direction(Some("x")).is_err(), "unknown");
    assert!(parse_direction(None).is_err(), "missing");
}
