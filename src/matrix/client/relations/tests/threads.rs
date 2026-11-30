//! Tests of `GET /v1/rooms/{roomId}/threads`, through the real router and database.

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{get, named};
use crate::{
    matrix::client::messages::tests::support::{
        ROOM, Scene, Spec, assert_error, encoded, ids, scene,
    },
    models::matrix_event_relation::{self, NewRelation},
};

/// The path of the thread list of `ROOM`, with `query` after it.
fn path(query: &str) -> String {
    format!("/v1/rooms/{ROOM}/threads{query}")
}

/// Stores a thread reply `name` to the root `parent`, sent by `sender`.
async fn reply_by(scene: &mut Scene, pool: &PgPool, name: &str, parent: &str, sender: &str) {
    let parent_id = format!("${parent}");
    let event = scene
        .timeline
        .event(&Spec {
            name,
            kind: "m.room.message",
            state_key: None,
            sender,
            content: json!({
                "body": name,
                "m.relates_to": {"rel_type": "m.thread", "event_id": parent_id},
            }),
        })
        .await;
    let mut conn = pool.acquire().await.expect("a connection");
    let written = matrix_event_relation::insert(
        &mut conn,
        &NewRelation {
            event_id: &event.event_id,
            relates_to_id: &parent_id,
            rel_type: "m.thread",
            aggregation_key: None,
            room_id: ROOM,
        },
    )
    .await
    .expect("the relation inserts");
    assert!(written, "the relation was new");
}

/// Stores the root `root` from `sender` and one reply `{root}_reply` from `replier`.
async fn thread(scene: &mut Scene, pool: &PgPool, root: &str, (sender, replier): (&str, &str)) {
    let _root = scene.timeline.message(root, sender).await;
    reply_by(scene, pool, &format!("{root}_reply"), root, replier).await;
}

/// The root IDs of the `chunk` of an answer.
fn roots(answer: &(StatusCode, Value)) -> Vec<String> {
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    ids(&answer.1["chunk"])
}

#[tokio::test]
async fn threads_come_ordered_by_their_latest_reply() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    thread(&mut scene, db.pool(), "a", (&alice, &alice)).await;
    thread(&mut scene, db.pool(), "b", (&alice, &alice)).await;
    thread(&mut scene, db.pool(), "c", (&alice, &alice)).await;
    reply_by(&mut scene, db.pool(), "a_again", "a", &alice).await;
    let _plain = scene.timeline.message("plain", &alice).await;

    let answer = get(&scene.state, &path(""), Some(&scene.alice.token)).await;

    assert_eq!(
        roots(&answer),
        named(&["a", "c", "b"]),
        "the thread with the newest reply first, roots without replies absent"
    );
    assert_eq!(answer.1["chunk"][0]["room_id"], ROOM, "client events");
    assert_eq!(answer.1["chunk"][0]["content"]["body"], "a", "the roots");
    assert!(answer.1.get("next_batch").is_none(), "nothing is left");
}

#[tokio::test]
async fn only_accepted_thread_replies_make_a_thread() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    thread(&mut scene, db.pool(), "good", (&alice, &alice)).await;
    thread(&mut scene, db.pool(), "bad", (&alice, &alice)).await;
    let _quiet = scene.timeline.message("quiet", &alice).await;
    sqlx::query("UPDATE matrix_events SET rejected_reason = 'auth' WHERE event_id = '$bad_reply'")
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the reply is rejected");
    let like = scene
        .timeline
        .event(&Spec {
            name: "like",
            kind: "m.reaction",
            state_key: None,
            sender: &alice,
            content: json!({
                "m.relates_to": {"rel_type": "m.annotation", "event_id": "$quiet", "key": "x"},
            }),
        })
        .await;
    let mut conn = db.pool().acquire().await.expect("a connection");
    let written = matrix_event_relation::insert(
        &mut conn,
        &NewRelation {
            event_id: &like.event_id,
            relates_to_id: "$quiet",
            rel_type: "m.annotation",
            aggregation_key: Some("x"),
            room_id: ROOM,
        },
    )
    .await
    .expect("the annotation inserts");
    assert!(written, "the relation was new");

    let answer = get(&scene.state, &path(""), Some(&scene.alice.token)).await;

    assert_eq!(roots(&answer), named(&["good"]), "only the good thread");
}

#[tokio::test]
async fn participated_keeps_the_threads_the_caller_took_part_in() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let (alice, bob) = (scene.alice.mxid.clone(), scene.bob.mxid.clone());
    let _join = scene.timeline.member("bob_join", &bob, "join").await;
    thread(&mut scene, db.pool(), "t1", (&alice, &alice)).await;
    thread(&mut scene, db.pool(), "t2", (&bob, &alice)).await;
    thread(&mut scene, db.pool(), "t3", (&alice, &bob)).await;
    thread(&mut scene, db.pool(), "t4", (&bob, &bob)).await;

    let all = get(&scene.state, &path(""), Some(&scene.alice.token)).await;
    let explicit = get(
        &scene.state,
        &path("?include=all"),
        Some(&scene.alice.token),
    )
    .await;
    let alices = get(
        &scene.state,
        &path("?include=participated"),
        Some(&scene.alice.token),
    )
    .await;
    let bobs = get(
        &scene.state,
        &path("?include=participated"),
        Some(&scene.bob.token),
    )
    .await;

    assert_eq!(
        roots(&all),
        named(&["t4", "t3", "t2", "t1"]),
        "every thread"
    );
    assert_eq!(roots(&explicit), roots(&all), "include=all is the default");
    assert_eq!(
        roots(&alices),
        named(&["t3", "t2", "t1"]),
        "alice started t1 and t3 and replied in t2"
    );
    assert_eq!(
        roots(&bobs),
        named(&["t4", "t3", "t2"]),
        "bob started t2 and t4 and replied in t3"
    );
}

#[tokio::test]
async fn roots_hidden_by_history_visibility_are_left_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let (alice, bob) = (scene.alice.mxid.clone(), scene.bob.mxid.clone());
    let _setting = scene.timeline.visibility("vis", &alice, "joined").await;
    thread(&mut scene, db.pool(), "old", (&alice, &alice)).await;
    let _join = scene.timeline.member("bob_join", &bob, "join").await;
    thread(&mut scene, db.pool(), "new", (&alice, &alice)).await;
    let bob_token = Some(scene.bob.token.as_str());

    let to_bob = get(&scene.state, &path(""), bob_token).await;
    let paged = get(&scene.state, &path("?limit=1"), bob_token).await;
    let to_alice = get(&scene.state, &path(""), Some(&scene.alice.token)).await;

    assert_eq!(roots(&to_bob), named(&["new"]), "bob misses the old root");
    assert_eq!(
        roots(&paged),
        named(&["new"]),
        "a hidden root does not shorten a page"
    );
    assert_eq!(roots(&to_alice), named(&["new", "old"]), "alice sees both");
}

#[tokio::test]
async fn pages_follow_next_batch_until_it_runs_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    for name in ["t1", "t2", "t3", "t4", "t5"] {
        thread(&mut scene, db.pool(), name, (&alice, &alice)).await;
    }
    let token = Some(scene.alice.token.as_str());

    let first = get(&scene.state, &path("?limit=2"), token).await;
    let first_cursor = first.1["next_batch"]
        .as_str()
        .expect("more follow")
        .to_owned();
    let second_path = path(&format!("?limit=2&from={}", encoded(&first_cursor)));
    let second = get(&scene.state, &second_path, token).await;
    let second_cursor = second.1["next_batch"]
        .as_str()
        .expect("more follow")
        .to_owned();
    let third_path = path(&format!("?limit=2&from={}", encoded(&second_cursor)));
    let third = get(&scene.state, &third_path, token).await;

    assert_eq!(roots(&first), named(&["t5", "t4"]), "first page");
    assert_eq!(roots(&second), named(&["t3", "t2"]), "second page");
    assert_eq!(roots(&third), named(&["t1"]), "last page");
    assert!(third.1.get("next_batch").is_none(), "the list ran out");
}

#[tokio::test]
async fn a_page_that_ends_exactly_at_the_last_thread_has_no_next_batch() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    for name in ["t1", "t2"] {
        thread(&mut scene, db.pool(), name, (&alice, &alice)).await;
    }

    let answer = get(&scene.state, &path("?limit=2"), Some(&scene.alice.token)).await;

    assert_eq!(roots(&answer), named(&["t2", "t1"]), "both threads");
    assert!(answer.1.get("next_batch").is_none(), "nothing is left");
}

#[tokio::test]
async fn the_default_limit_is_ten_and_the_cap_is_fifty() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    for index in 1..=12 {
        thread(
            &mut scene,
            db.pool(),
            &format!("t{index}"),
            (&alice, &alice),
        )
        .await;
    }
    let token = Some(scene.alice.token.as_str());

    let default = get(&scene.state, &path(""), token).await;
    let huge = get(&scene.state, &path("?limit=5000"), token).await;
    let none = get(&scene.state, &path("?limit=0"), token).await;

    assert_eq!(roots(&default).len(), 10, "ten by default");
    assert!(default.1.get("next_batch").is_some(), "two are left");
    assert_eq!(
        roots(&huge).len(),
        12,
        "a large limit is clamped, not refused"
    );
    assert!(roots(&none).is_empty(), "limit 0");
    assert!(none.1.get("next_batch").is_none(), "limit 0 pages nowhere");
}

#[tokio::test]
async fn an_empty_room_has_no_threads() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let _message = scene.timeline.message("hello", &alice).await;

    let answer = get(&scene.state, &path(""), Some(&scene.alice.token)).await;
    let mine = get(
        &scene.state,
        &path("?include=participated"),
        Some(&scene.alice.token),
    )
    .await;

    assert!(roots(&answer).is_empty(), "no thread");
    assert!(answer.1.get("next_batch").is_none(), "nothing to page");
    assert!(roots(&mine).is_empty(), "no thread of mine either");
}

#[tokio::test]
async fn bad_requests_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool()).await;
    let token = Some(scene.alice.token.as_str());

    let include = get(&scene.state, &path("?include=mine"), token).await;
    let limit = get(&scene.state, &path("?limit=-1"), token).await;
    let from = get(&scene.state, &path("?from=nonsense"), token).await;
    let anonymous = get(&scene.state, &path(""), None).await;
    let stranger = get(&scene.state, &path(""), Some(&scene.carol.token)).await;

    assert_error(&include, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&limit, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&from, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&anonymous, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
    assert_error(&stranger, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}
