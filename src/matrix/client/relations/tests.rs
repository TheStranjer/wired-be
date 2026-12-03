//! Tests of `GET /v1/rooms/{roomId}/relations/{eventId}`, through the real router and database.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::router;
use crate::{
    matrix::client::messages::tests::support::{
        ROOM, Scene, Spec, assert_error, encoded, ids, scene,
    },
    models::{
        matrix_event::MatrixEvent,
        matrix_event_relation::{self, NewRelation},
    },
    state::AppState,
};

/// Sends a `GET` of `path` (with its query) to `/_matrix/client`, with `token` when given.
async fn get(state: &AppState, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let app = Router::new()
        .nest("/_matrix/client", router())
        .with_state(state.clone());
    let mut builder = Request::get(format!("/_matrix/client{path}"));
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder.body(Body::empty()).expect("the request is valid");
    let response = app.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body collects")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The path of the relations of event `$parent` of `room`, with `suffix` after it.
fn path(room: &str, parent: &str, suffix: &str) -> String {
    format!("/v1/rooms/{room}/relations/${parent}{suffix}")
}

/// What a test child event is: its name, kind, relation and the event it relates to.
#[derive(Clone, Copy)]
struct Child<'a> {
    /// The event's name.
    name: &'a str,
    /// The event type.
    kind: &'a str,
    /// The parent's name.
    parent: &'a str,
    /// The relation type.
    rel_type: &'a str,
}

/// Stores the child `child` in alice's name and records its relation.
async fn relate(scene: &mut Scene, pool: &PgPool, child: Child<'_>) -> MatrixEvent {
    let parent = format!("${}", child.parent);
    let sender = scene.alice.mxid.clone();
    let event = scene
        .timeline
        .event(&Spec {
            name: child.name,
            kind: child.kind,
            state_key: None,
            sender: &sender,
            content: json!({
                "body": child.name,
                "m.relates_to": {"rel_type": child.rel_type, "event_id": parent},
            }),
        })
        .await;
    let mut conn = pool.acquire().await.expect("a connection");
    let written = matrix_event_relation::insert(
        &mut conn,
        &NewRelation {
            event_id: &event.event_id,
            relates_to_id: &parent,
            rel_type: child.rel_type,
            aggregation_key: None,
            room_id: ROOM,
        },
    )
    .await
    .expect("the relation inserts");
    assert!(written, "the relation was new");
    event
}

/// Stores a thread reply named `name` to the event named `parent`.
async fn reply(scene: &mut Scene, pool: &PgPool, name: &str, parent: &str) -> MatrixEvent {
    let child = Child {
        name,
        kind: "m.room.message",
        parent,
        rel_type: "m.thread",
    };
    relate(scene, pool, child).await
}

/// A scene with the message `$root` stored.
async fn rooted(pool: &PgPool) -> Scene {
    let mut scene = scene(pool).await;
    let sender = scene.alice.mxid.clone();
    let _root = scene.timeline.message("root", &sender).await;
    scene
}

/// The IDs of the `chunk` of an answer.
fn chunk_ids(answer: &(StatusCode, Value)) -> Vec<String> {
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    ids(&answer.1["chunk"])
}

/// `names` as event IDs.
fn named(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| format!("${name}")).collect()
}

#[tokio::test]
async fn children_come_newest_first_by_default() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    for name in ["r1", "r2", "r3"] {
        let _reply = reply(&mut scene, db.pool(), name, "root").await;
    }

    let answer = get(
        &scene.state,
        &path(ROOM, "root", ""),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(
        chunk_ids(&answer),
        named(&["r3", "r2", "r1"]),
        "newest first"
    );
    assert_eq!(answer.1["chunk"][0]["room_id"], ROOM, "client events");
    assert!(answer.1.get("next_batch").is_none(), "nothing is left");
    assert!(answer.1.get("prev_batch").is_none(), "the first page");
    assert!(
        answer.1.get("recursion_depth").is_none(),
        "no recurse asked"
    );
}

#[tokio::test]
async fn forwards_lists_the_oldest_first() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    for name in ["r1", "r2", "r3"] {
        let _reply = reply(&mut scene, db.pool(), name, "root").await;
    }

    let answer = get(
        &scene.state,
        &path(ROOM, "root", "?dir=f"),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(
        chunk_ids(&answer),
        named(&["r1", "r2", "r3"]),
        "oldest first"
    );
}

#[tokio::test]
async fn a_rel_type_and_an_event_type_filter_the_children() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    let kinds = [
        ("reply", "m.room.message", "m.thread"),
        ("secret", "m.room.encrypted", "m.thread"),
        ("like", "m.reaction", "m.annotation"),
        ("edit", "m.room.message", "m.replace"),
        ("quote", "m.room.message", "m.reference"),
    ];
    for (name, kind, rel_type) in kinds {
        let child = Child {
            name,
            kind,
            parent: "root",
            rel_type,
        };
        let _stored = relate(&mut scene, db.pool(), child).await;
    }
    let token = Some(scene.alice.token.as_str());

    let all = get(&scene.state, &path(ROOM, "root", ""), token).await;
    let thread = get(&scene.state, &path(ROOM, "root", "/m.thread"), token).await;
    let reactions = get(&scene.state, &path(ROOM, "root", "/m.annotation"), token).await;
    let encrypted = get(
        &scene.state,
        &path(ROOM, "root", "/m.thread/m.room.encrypted"),
        token,
    )
    .await;
    let wrong_kind = get(
        &scene.state,
        &path(ROOM, "root", "/m.annotation/m.room.message"),
        token,
    )
    .await;
    let custom = get(&scene.state, &path(ROOM, "root", "/m.nothing"), token).await;

    assert_eq!(chunk_ids(&all).len(), 5, "every relation");
    assert_eq!(
        chunk_ids(&thread),
        named(&["secret", "reply"]),
        "the thread"
    );
    assert_eq!(chunk_ids(&reactions), named(&["like"]), "the annotations");
    assert_eq!(
        chunk_ids(&encrypted),
        named(&["secret"]),
        "rel and event type"
    );
    assert!(
        chunk_ids(&wrong_kind).is_empty(),
        "no annotation is a message"
    );
    assert!(chunk_ids(&custom).is_empty(), "an unused relation type");
}

#[tokio::test]
async fn pages_follow_next_batch_until_it_runs_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    for index in 1..=7 {
        let _reply = reply(&mut scene, db.pool(), &format!("r{index}"), "root").await;
    }
    let token = Some(scene.alice.token.as_str());

    let first = get(&scene.state, &path(ROOM, "root", "?limit=3"), token).await;
    let first_cursor = first.1["next_batch"]
        .as_str()
        .expect("more follow")
        .to_owned();
    let second_path = path(
        ROOM,
        "root",
        &format!("?limit=3&from={}", encoded(&first_cursor)),
    );
    let second = get(&scene.state, &second_path, token).await;
    let second_cursor = second.1["next_batch"]
        .as_str()
        .expect("more follow")
        .to_owned();
    let third_path = path(
        ROOM,
        "root",
        &format!("?limit=3&from={}", encoded(&second_cursor)),
    );
    let third = get(&scene.state, &third_path, token).await;

    assert_eq!(chunk_ids(&first), named(&["r7", "r6", "r5"]), "first page");
    assert!(
        first.1.get("prev_batch").is_none(),
        "no from, no prev_batch"
    );
    assert_eq!(
        chunk_ids(&second),
        named(&["r4", "r3", "r2"]),
        "second page"
    );
    assert_eq!(
        second.1["prev_batch"], first.1["next_batch"],
        "the way back"
    );
    assert_eq!(chunk_ids(&third), named(&["r1"]), "last page");
    assert!(third.1.get("next_batch").is_none(), "history ran out");
}

/// Backfilled children have negative stream orderings, which `next_batch` must carry exactly.
#[tokio::test]
async fn pages_over_backfilled_children_end() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    for index in 1..=3 {
        let _reply = reply(&mut scene, db.pool(), &format!("r{index}"), "root").await;
    }
    let moved = sqlx::query(
        "UPDATE matrix_events SET stream_ordering = -topological_ordering
          WHERE event_id IN ('$r1', '$r2', '$r3')",
    )
    .execute(db.pool())
    .await
    .expect("the update runs")
    .rows_affected();
    assert_eq!(moved, 3, "three children backfilled");
    let token = Some(scene.alice.token.as_str());

    let mut seen = Vec::new();
    let mut query = "?limit=1".to_owned();
    for _ in 0..4 {
        let answer = get(&scene.state, &path(ROOM, "root", &query), token).await;
        seen.extend(chunk_ids(&answer));
        let Some(next) = answer.1["next_batch"].as_str() else {
            break;
        };
        query = format!("?limit=1&from={}", encoded(next));
    }

    assert_eq!(seen, named(&["r3", "r2", "r1"]), "each child once");
}

#[tokio::test]
async fn the_default_limit_is_five_and_the_cap_is_fifty() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    for index in 1..=7 {
        let _reply = reply(&mut scene, db.pool(), &format!("r{index}"), "root").await;
    }
    let token = Some(scene.alice.token.as_str());

    let default = get(&scene.state, &path(ROOM, "root", ""), token).await;
    let huge = get(&scene.state, &path(ROOM, "root", "?limit=5000"), token).await;
    let none = get(&scene.state, &path(ROOM, "root", "?limit=0"), token).await;

    assert_eq!(chunk_ids(&default).len(), 5, "five by default");
    assert!(default.1.get("next_batch").is_some(), "two are left");
    assert_eq!(
        chunk_ids(&huge).len(),
        7,
        "a large limit is clamped, not refused"
    );
    assert!(chunk_ids(&none).is_empty(), "limit 0");
    assert!(none.1.get("next_batch").is_none(), "limit 0 pages nowhere");
}

#[tokio::test]
async fn to_stops_the_walk() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    let mut stops = Vec::new();
    for index in 1..=4 {
        stops.push(reply(&mut scene, db.pool(), &format!("r{index}"), "root").await);
    }
    let r2 = stops.get(1).expect("r2 exists");
    let stop = format!("s{}", r2.stream_ordering);

    let answer = get(
        &scene.state,
        &path(ROOM, "root", &format!("?to={stop}")),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(chunk_ids(&answer), named(&["r4", "r3"]), "down to the stop");
}

#[tokio::test]
async fn a_sync_token_starts_the_walk_after_its_last_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    let mut sent = Vec::new();
    for index in 1..=3 {
        sent.push(reply(&mut scene, db.pool(), &format!("r{index}"), "root").await);
    }
    let r2 = sent.get(1).expect("r2 exists");
    let start = format!("s{}", r2.stream_ordering);

    let answer = get(
        &scene.state,
        &path(ROOM, "root", &format!("?from={start}")),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(
        chunk_ids(&answer),
        named(&["r2", "r1"]),
        "the token's event and older"
    );
}

#[tokio::test]
async fn bad_parameters_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = rooted(db.pool()).await;
    let token = Some(scene.alice.token.as_str());

    let dir = get(&scene.state, &path(ROOM, "root", "?dir=x"), token).await;
    let limit = get(&scene.state, &path(ROOM, "root", "?limit=-1"), token).await;
    let from = get(&scene.state, &path(ROOM, "root", "?from=nonsense"), token).await;
    let recurse = get(&scene.state, &path(ROOM, "root", "?recurse=maybe"), token).await;
    let anonymous = get(&scene.state, &path(ROOM, "root", ""), None).await;

    assert_error(&dir, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&limit, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&from, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&recurse, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&anonymous, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}

#[tokio::test]
async fn an_unreadable_parent_is_a_404() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    let _reply = reply(&mut scene, db.pool(), "r1", "root").await;

    let stranger = get(
        &scene.state,
        &path(ROOM, "root", ""),
        Some(&scene.carol.token),
    )
    .await;
    let missing = get(
        &scene.state,
        &path(ROOM, "nothing", ""),
        Some(&scene.alice.token),
    )
    .await;
    let elsewhere = get(
        &scene.state,
        &path("!other:example.test", "root", ""),
        Some(&scene.alice.token),
    )
    .await;

    assert_error(&stranger, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(stranger, missing, "a hidden parent is an unknown one");
    assert_eq!(
        stranger, elsewhere,
        "a parent of another room is an unknown one"
    );
}

#[tokio::test]
async fn children_hidden_by_history_visibility_are_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let (alice, bob) = (scene.alice.mxid.clone(), scene.bob.mxid.clone());
    let _setting = scene.timeline.visibility("vis", &alice, "joined").await;
    let _join = scene.timeline.member("bob_join", &bob, "join").await;
    let _root = scene.timeline.message("root", &alice).await;
    let _first = reply(&mut scene, db.pool(), "seen1", "root").await;
    let _leave = scene.timeline.member("bob_leave", &bob, "leave").await;
    let _hidden = reply(&mut scene, db.pool(), "hidden", "root").await;
    let _rejoin = scene.timeline.member("bob_rejoin", &bob, "join").await;
    let _last = reply(&mut scene, db.pool(), "seen2", "root").await;
    let bob_token = Some(scene.bob.token.as_str());

    let to_bob = get(&scene.state, &path(ROOM, "root", ""), bob_token).await;
    let paged = get(
        &scene.state,
        &path(ROOM, "root", "?dir=f&limit=2"),
        bob_token,
    )
    .await;
    let to_alice = get(
        &scene.state,
        &path(ROOM, "root", ""),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(
        chunk_ids(&to_bob),
        named(&["seen2", "seen1"]),
        "bob misses one"
    );
    assert_eq!(
        chunk_ids(&paged),
        named(&["seen1", "seen2"]),
        "a hole does not shorten a page"
    );
    assert!(
        paged.1.get("next_batch").is_none(),
        "nothing is left for bob"
    );
    assert_eq!(
        chunk_ids(&to_alice),
        named(&["seen2", "hidden", "seen1"]),
        "alice sees all"
    );
}

#[tokio::test]
async fn rejected_and_soft_failed_children_are_not_listed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    for name in ["good", "bad", "soft", "held"] {
        let _reply = reply(&mut scene, db.pool(), name, "root").await;
    }
    sqlx::query("UPDATE matrix_events SET rejected_reason = 'auth' WHERE event_id = '$bad'")
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the event is rejected");
    sqlx::query("UPDATE matrix_events SET soft_failed = true WHERE event_id = '$soft'")
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the event is soft-failed");
    sqlx::query("UPDATE matrix_events SET outlier = true WHERE event_id = '$held'")
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the event is an outlier");

    let answer = get(
        &scene.state,
        &path(ROOM, "root", ""),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(chunk_ids(&answer), named(&["good"]), "only the good one");
}

#[tokio::test]
async fn recursion_follows_relations_of_relations_three_deep() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    let _one = reply(&mut scene, db.pool(), "d1", "root").await;
    let second = Child {
        name: "d2",
        kind: "m.room.message",
        parent: "d1",
        rel_type: "m.reference",
    };
    let _two = relate(&mut scene, db.pool(), second).await;
    let third = Child {
        name: "d3",
        kind: "m.reaction",
        parent: "d2",
        rel_type: "m.annotation",
    };
    let _three = relate(&mut scene, db.pool(), third).await;
    let _four = reply(&mut scene, db.pool(), "d4", "d3").await;
    let token = Some(scene.alice.token.as_str());

    let direct = get(&scene.state, &path(ROOM, "root", ""), token).await;
    let off = get(&scene.state, &path(ROOM, "root", "?recurse=false"), token).await;
    let deep = get(&scene.state, &path(ROOM, "root", "?recurse=true"), token).await;
    let typed = get(
        &scene.state,
        &path(ROOM, "root", "/m.annotation?recurse=true"),
        token,
    )
    .await;
    let from_middle = get(&scene.state, &path(ROOM, "d1", "?recurse=true"), token).await;

    assert_eq!(chunk_ids(&direct), named(&["d1"]), "direct children only");
    assert_eq!(
        chunk_ids(&off),
        named(&["d1"]),
        "recurse=false is the default"
    );
    assert_eq!(off.1["recursion_depth"], 1, "one level looked at");
    assert_eq!(
        chunk_ids(&deep),
        named(&["d3", "d2", "d1"]),
        "three levels deep"
    );
    assert_eq!(deep.1["recursion_depth"], 3, "the depth reached");
    assert_eq!(
        chunk_ids(&typed),
        named(&["d3"]),
        "filters apply to the descendants"
    );
    assert_eq!(
        chunk_ids(&from_middle),
        named(&["d4", "d3", "d2"]),
        "from d1"
    );
}

#[tokio::test]
async fn edits_of_a_redacted_parent_are_not_listed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = rooted(db.pool()).await;
    let _reply = reply(&mut scene, db.pool(), "r1", "root").await;
    let edit = Child {
        name: "edit",
        kind: "m.room.message",
        parent: "root",
        rel_type: "m.replace",
    };
    let _edit = relate(&mut scene, db.pool(), edit).await;
    let token = Some(scene.alice.token.as_str());
    let before = get(&scene.state, &path(ROOM, "root", ""), token).await;
    sqlx::query("UPDATE matrix_events SET redacted_by = '$redaction' WHERE event_id = '$root'")
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the parent is redacted");

    let after = get(&scene.state, &path(ROOM, "root", ""), token).await;

    assert_eq!(
        chunk_ids(&before),
        named(&["edit", "r1"]),
        "the edit is listed"
    );
    assert_eq!(
        chunk_ids(&after),
        named(&["r1"]),
        "the edit of a redacted event is not"
    );
}

mod threads;
