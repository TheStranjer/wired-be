//! Tests of `GET /v3/rooms/{roomId}/context/{eventId}`.

use axum::http::StatusCode;
use serde_json::json;

use super::support::{
    ROOM, Scene, assert_error, encoded, get, ids, scene, token_below, token_of, token_offset,
};
use crate::{matrix::sync::token::TopologicalToken, models::matrix_event::MatrixEvent};

/// The path of the context of event `$name` of `room`, with `query`.
fn path(room: &str, name: &str, query: &str) -> String {
    format!("/v3/rooms/{room}/context/${name}?{query}")
}

/// A scene whose room holds messages `$m1` to `$m12`, all from alice.
async fn busy(pool: &sqlx::PgPool) -> (Scene, Vec<MatrixEvent>) {
    let mut scene = scene(pool).await;
    let mut sent = Vec::new();
    for number in 1..=12 {
        let name = format!("m{number}");
        sent.push(scene.timeline.message(&name, &scene.alice.mxid).await);
    }
    (scene, sent)
}

/// `names` as event IDs.
fn dollars(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| format!("${name}")).collect()
}

#[tokio::test]
async fn the_default_limit_is_split_around_the_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, sent) = busy(db.pool()).await;

    let answer = get(
        &scene.state,
        &path(ROOM, "m6", ""),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(answer.1["event"]["event_id"], "$m6", "the event itself");
    assert_eq!(
        ids(&answer.1["events_before"]),
        dollars(&["m5", "m4", "m3", "m2", "m1"]),
        "five before, nearest first"
    );
    assert_eq!(
        ids(&answer.1["events_after"]),
        dollars(&["m7", "m8", "m9", "m10", "m11"]),
        "five after, oldest first"
    );
    assert_eq!(
        answer.1["start"],
        token_below(&sent[0]),
        "start is just below the oldest event before"
    );
    assert_eq!(
        answer.1["end"],
        token_of(&sent[10]),
        "end is the newest event after"
    );
}

#[tokio::test]
async fn the_tokens_parse_as_topological_tokens() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, sent) = busy(db.pool()).await;

    let answer = get(
        &scene.state,
        &path(ROOM, "m6", "limit=2"),
        Some(&scene.alice.token),
    )
    .await;

    let start = answer.1["start"].as_str().expect("a start token");
    let end = answer.1["end"].as_str().expect("an end token");
    let first = start.parse::<TopologicalToken>().expect("start parses");
    let last = end.parse::<TopologicalToken>().expect("end parses");
    assert_eq!(
        first.topological, 7,
        "depth of $m5 (two state events precede $m1)"
    );
    assert_eq!(last.topological, 9, "depth of $m7");
    assert_eq!(start, token_below(&sent[4]), "start is just below $m5");
    assert_eq!(end, token_of(&sent[6]), "end is at $m7");
}

#[tokio::test]
async fn the_limit_is_split_with_the_odd_event_after() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, _sent) = busy(db.pool()).await;
    let token = Some(scene.alice.token.as_str());

    let three = get(&scene.state, &path(ROOM, "m6", "limit=3"), token).await;
    let one = get(&scene.state, &path(ROOM, "m6", "limit=1"), token).await;

    assert_eq!(
        ids(&three.1["events_before"]),
        dollars(&["m5"]),
        "one before"
    );
    assert_eq!(
        ids(&three.1["events_after"]),
        dollars(&["m7", "m8"]),
        "two after"
    );
    assert!(ids(&one.1["events_before"]).is_empty(), "none before");
    assert_eq!(ids(&one.1["events_after"]), dollars(&["m7"]), "one after");
}

/// With no neighbours, `start` is Synapse's `before_token`, one depth below the event, and `end` is at the event.
#[tokio::test]
async fn a_zero_limit_returns_the_event_alone_with_tokens_at_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, sent) = busy(db.pool()).await;

    let answer = get(
        &scene.state,
        &path(ROOM, "m6", "limit=0"),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert!(ids(&answer.1["events_before"]).is_empty(), "none before");
    assert!(ids(&answer.1["events_after"]).is_empty(), "none after");
    assert_eq!(
        answer.1["start"],
        token_offset(&sent[5], 1, 0),
        "start is one depth below the event"
    );
    assert_eq!(answer.1["end"], token_of(&sent[5]), "end is at the event");
}

#[tokio::test]
async fn a_limit_past_the_maximum_is_clamped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, _sent) = busy(db.pool()).await;

    let answer = get(
        &scene.state,
        &path(ROOM, "m6", "limit=100000"),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(
        ids(&answer.1["events_before"]).len(),
        7,
        "all that precede $m6"
    );
    assert_eq!(
        ids(&answer.1["events_after"]).len(),
        6,
        "all that follow $m6"
    );
}

#[tokio::test]
async fn a_limit_that_is_not_a_count_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, _sent) = busy(db.pool()).await;
    let token = Some(scene.alice.token.as_str());

    let word = get(&scene.state, &path(ROOM, "m6", "limit=many"), token).await;
    let negative = get(&scene.state, &path(ROOM, "m6", "limit=-4"), token).await;

    assert_error(&word, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&negative, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

#[tokio::test]
async fn the_start_of_the_room_ends_the_events_before() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, sent) = busy(db.pool()).await;

    let answer = get(
        &scene.state,
        &path(ROOM, "m1", ""),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(
        ids(&answer.1["events_before"]),
        dollars(&["alice_join", "create"]),
        "only the room's first events precede"
    );
    assert_eq!(
        ids(&answer.1["events_after"]),
        dollars(&["m2", "m3", "m4", "m5", "m6"]),
        "five after"
    );
    assert_eq!(answer.1["end"], token_of(&sent[5]), "end is at $m6");
}

#[tokio::test]
async fn a_filter_picks_the_events_around_the_event_and_skips_the_rest() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let mut sent = Vec::new();
    for number in 1..=10 {
        let name = format!("m{number}");
        let sender = if number % 2 == 0 {
            &scene.bob.mxid
        } else {
            &scene.alice.mxid
        };
        let sender = sender.clone();
        sent.push(scene.timeline.message(&name, &sender).await);
    }
    let filter = json!({"senders": [scene.bob.mxid]}).to_string();
    let query = format!("limit=4&filter={}", encoded(&filter));

    let answer = get(
        &scene.state,
        &path(ROOM, "m5", &query),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(
        answer.1["event"]["event_id"], "$m5",
        "the event is not filtered"
    );
    assert_eq!(
        ids(&answer.1["events_before"]),
        dollars(&["m4", "m2"]),
        "bob's, nearest first"
    );
    assert_eq!(
        ids(&answer.1["events_after"]),
        dollars(&["m6", "m8"]),
        "bob's, oldest first"
    );
    assert_eq!(
        answer.1["start"],
        token_below(&sent[1]),
        "start is just below $m2"
    );
    assert_eq!(answer.1["end"], token_of(&sent[7]), "end is at $m8");
}

#[tokio::test]
async fn events_hidden_from_the_caller_are_left_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _setting = scene
        .timeline
        .visibility("vis", &scene.alice.mxid, "joined")
        .await;
    let _early = scene.timeline.message("early", &scene.alice.mxid).await;
    let _join = scene
        .timeline
        .member("carol_join", &scene.carol.mxid, "join")
        .await;
    let _late = scene.timeline.message("late", &scene.alice.mxid).await;
    let _later = scene.timeline.message("later", &scene.alice.mxid).await;

    let carol = get(
        &scene.state,
        &path(ROOM, "late", ""),
        Some(&scene.carol.token),
    )
    .await;
    let alice = get(
        &scene.state,
        &path(ROOM, "late", ""),
        Some(&scene.alice.token),
    )
    .await;
    let hidden = get(
        &scene.state,
        &path(ROOM, "early", ""),
        Some(&scene.carol.token),
    )
    .await;

    assert_eq!(carol.0, StatusCode::OK, "{}", carol.1);
    assert_eq!(
        ids(&carol.1["events_before"]),
        dollars(&["carol_join", "alice_join", "create"]),
        "$early and the setting are hidden; what was shared before them is not"
    );
    assert_eq!(
        ids(&carol.1["events_after"]),
        dollars(&["later"]),
        "what follows"
    );
    assert_eq!(
        ids(&alice.1["events_before"]),
        dollars(&["carol_join", "early", "vis", "alice_join", "create"]),
        "alice sees the whole history"
    );
    assert_error(&hidden, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

#[tokio::test]
async fn a_missing_or_foreign_event_is_a_404() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, _sent) = busy(db.pool()).await;
    let token = Some(scene.alice.token.as_str());

    let missing = get(&scene.state, &path(ROOM, "nothing", ""), token).await;
    let foreign = get(&scene.state, &path("!other:example.test", "m1", ""), token).await;
    let stranger = get(&scene.state, &path(ROOM, "m1", ""), Some(&scene.bob.token)).await;

    assert_error(&missing, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(missing, foreign, "another room's event is an unknown one");
    assert_eq!(
        missing, stranger,
        "an event a stranger cannot read is an unknown one"
    );
}

#[tokio::test]
async fn the_state_is_the_room_state_after_the_last_event_returned() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _bob = scene
        .timeline
        .member("bob_join", &scene.bob.mxid, "join")
        .await;
    let _carol = scene
        .timeline
        .member("carol_join", &scene.carol.mxid, "join")
        .await;
    let _first = scene.timeline.message("m1", &scene.alice.mxid).await;
    let _second = scene.timeline.message("m2", &scene.alice.mxid).await;
    let _third = scene.timeline.message("m3", &scene.bob.mxid).await;
    let _gone = scene
        .timeline
        .member("carol_leave", &scene.carol.mxid, "leave")
        .await;

    let answer = get(
        &scene.state,
        &path(ROOM, "m2", "limit=2"),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(
        ids(&answer.1["state"]),
        dollars(&["create", "alice_join", "bob_join", "carol_join"]),
        "the state after $m3, before carol left"
    );
}

#[tokio::test]
async fn lazy_loading_keeps_only_the_members_who_sent_returned_events() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _bob = scene
        .timeline
        .member("bob_join", &scene.bob.mxid, "join")
        .await;
    let _carol = scene
        .timeline
        .member("carol_join", &scene.carol.mxid, "join")
        .await;
    let _first = scene.timeline.message("m1", &scene.alice.mxid).await;
    let _second = scene.timeline.message("m2", &scene.alice.mxid).await;
    let _third = scene.timeline.message("m3", &scene.bob.mxid).await;
    let lazy = encoded(r#"{"lazy_load_members":true}"#);
    let token = Some(scene.alice.token.as_str());

    let eager = get(&scene.state, &path(ROOM, "m2", "limit=2"), token).await;
    let narrowed = get(
        &scene.state,
        &path(ROOM, "m2", &format!("limit=2&filter={lazy}")),
        token,
    )
    .await;

    assert_eq!(
        ids(&eager.1["state"]),
        dollars(&["create", "alice_join", "bob_join", "carol_join"]),
        "every member without the filter"
    );
    assert_eq!(
        ids(&narrowed.1["state"]),
        dollars(&["create", "alice_join", "bob_join"]),
        "the senders of $m1, $m2 and $m3 only, and the other state"
    );
}

#[tokio::test]
async fn lazy_loading_keeps_only_the_sender_of_the_event_itself() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _bob = scene
        .timeline
        .member("bob_join", &scene.bob.mxid, "join")
        .await;
    let _first = scene.timeline.message("m1", &scene.bob.mxid).await;
    let lazy = encoded(r#"{"lazy_load_members":true,"types":["nothing"]}"#);

    let answer = get(
        &scene.state,
        &path(ROOM, "m1", &format!("filter={lazy}")),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert!(
        ids(&answer.1["events_before"]).is_empty(),
        "the filter drops them all"
    );
    assert_eq!(
        ids(&answer.1["state"]),
        dollars(&["create", "bob_join"]),
        "bob sent the event itself and alice sent nothing returned"
    );
}

#[tokio::test]
async fn an_uploaded_filter_applies_its_timeline_state_and_fields() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, _sent) = busy(db.pool()).await;
    let body = json!({
        "event_fields": ["event_id", "content.body"],
        "room": {
            "timeline": {"types": ["m.room.message"]},
            "state": {"lazy_load_members": true},
        },
    });
    let filter_id = crate::models::matrix_filter::insert(db.pool(), scene.alice.id, &body)
        .await
        .expect("the filter stores");

    let answer = get(
        &scene.state,
        &path(ROOM, "m2", &format!("limit=4&filter={filter_id}")),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(
        ids(&answer.1["events_before"]),
        dollars(&["m1"]),
        "only messages, so the room's first events are skipped"
    );
    assert_eq!(
        answer.1["events_before"][0],
        json!({"event_id": "$m1", "content": {"body": "m1"}}),
        "projected"
    );
    assert_eq!(
        ids(&answer.1["events_after"]),
        dollars(&["m3", "m4"]),
        "two after"
    );
    assert_eq!(
        ids(&answer.1["state"]),
        dollars(&["create", "alice_join"]),
        "lazy members"
    );
}

#[tokio::test]
async fn a_bad_filter_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, _sent) = busy(db.pool()).await;
    let token = Some(scene.alice.token.as_str());
    let broken = encoded("{not json");
    let shapeless = encoded(r#"{"types": 5}"#);

    let not_json = get(
        &scene.state,
        &path(ROOM, "m2", &format!("filter={broken}")),
        token,
    )
    .await;
    let bad_json = get(
        &scene.state,
        &path(ROOM, "m2", &format!("filter={shapeless}")),
        token,
    )
    .await;
    let unknown = get(&scene.state, &path(ROOM, "m2", "filter=987654"), token).await;
    let not_an_id = get(&scene.state, &path(ROOM, "m2", "filter=abc"), token).await;

    assert_error(&not_json, StatusCode::BAD_REQUEST, "M_NOT_JSON");
    assert_error(&bad_json, StatusCode::BAD_REQUEST, "M_BAD_JSON");
    assert_error(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_error(&not_an_id, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

#[tokio::test]
async fn a_state_event_can_be_the_centre() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, _sent) = busy(db.pool()).await;

    let answer = get(
        &scene.state,
        &path(ROOM, "alice_join", "limit=2"),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(
        answer.1["event"]["state_key"], scene.alice.mxid,
        "a state event"
    );
    assert_eq!(
        ids(&answer.1["events_before"]),
        dollars(&["create"]),
        "one before"
    );
    assert_eq!(
        ids(&answer.1["events_after"]),
        dollars(&["m1"]),
        "one after"
    );
    assert_eq!(
        ids(&answer.1["state"]),
        dollars(&["create", "alice_join"]),
        "state after $m1"
    );
}

#[tokio::test]
async fn the_context_needs_an_access_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (scene, _sent) = busy(db.pool()).await;

    let answer = get(&scene.state, &path(ROOM, "m1", ""), None).await;

    assert_error(&answer, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}
