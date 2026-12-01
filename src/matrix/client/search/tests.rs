//! Tests of `POST /v3/search`, through the real router and database.

mod support;

use axum::http::StatusCode;
use serde_json::{Value, json};

use self::support::{found, next, page, post, say, search, second_room};
use crate::{
    matrix::client::messages::tests::support::{ROOM, Spec, assert_error, ids, scene},
    models::matrix_redaction,
};

#[tokio::test]
async fn a_message_is_found_by_its_body() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let _hello = say(&mut scene.timeline, &alice, "hello", "hello, world").await;
    let _other = say(&mut scene.timeline, &alice, "other", "nothing here").await;

    let answer = search(
        &scene.state,
        &scene.alice.token,
        json!({"keys": ["content.body"], "search_term": "hello", "filter": {"rooms": [ROOM]}}),
    )
    .await;

    let result = &answer["results"][0]["result"];
    assert_eq!(found(&answer), ["$hello"], "only the matching message");
    assert_eq!(answer["count"], 1, "one match");
    assert_eq!(answer["highlights"], json!(["hello"]), "the searched word");
    assert_eq!(result["room_id"], ROOM, "its room");
    assert_eq!(result["content"]["body"], "hello, world", "its content");
    assert_eq!(result["type"], "m.room.message", "its type");
    assert!(answer["results"][0]["rank"].is_number(), "a rank");
    assert!(answer.get("next_batch").is_none(), "one short page");
    assert!(answer.get("state").is_none(), "no state unless asked");
    assert!(answer.get("groups").is_none(), "no groups unless asked");
}

#[tokio::test]
async fn names_and_topics_are_searched_and_keys_narrow_the_search() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let _message = say(&mut scene.timeline, &alice, "msg", "planning lunch").await;
    for (name, kind, content) in [
        ("name", "m.room.name", json!({"name": "Planning room"})),
        (
            "topic",
            "m.room.topic",
            json!({"topic": "All about planning"}),
        ),
    ] {
        let _state = scene
            .timeline
            .state(&Spec {
                name,
                kind,
                state_key: Some(""),
                sender: &alice,
                content,
            })
            .await;
    }
    let token = &scene.alice.token;
    let keyed = |keys: Value| json!({"search_term": "planning", "keys": keys});

    let all = search(&scene.state, token, json!({"search_term": "planning"})).await;
    let names = search(&scene.state, token, keyed(json!(["content.name"]))).await;
    let topics = search(&scene.state, token, keyed(json!(["content.topic"]))).await;
    let bodies = search(&scene.state, token, keyed(json!(["content.body"]))).await;
    let nothing = search(&scene.state, token, keyed(json!([]))).await;

    assert_eq!(all["count"], 3, "every key by default");
    assert_eq!(found(&names), ["$name"], "the name");
    assert_eq!(found(&topics), ["$topic"], "the topic");
    assert_eq!(found(&bodies), ["$msg"], "the message");
    assert!(found(&nothing).is_empty(), "no keys, no hits");
}

#[tokio::test]
async fn every_word_must_match_and_a_word_matches_its_completions() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let _first = say(&mut scene.timeline, &alice, "first", "Message number 4").await;
    let _second = say(&mut scene.timeline, &alice, "second", "Message number 5").await;
    let token = &scene.alice.token;

    let both = search(&scene.state, token, json!({"search_term": "Message 4"})).await;
    let prefix = search(&scene.state, token, json!({"search_term": "mess num"})).await;
    let missing = search(&scene.state, token, json!({"search_term": "message 9"})).await;
    let blank = search(&scene.state, token, json!({"search_term": " ,. "})).await;

    assert_eq!(found(&both), ["$first"], "both words, one event");
    assert_eq!(found(&prefix).len(), 2, "prefixes of the words");
    assert!(found(&missing).is_empty(), "a word nobody wrote");
    assert_eq!(blank["count"], 0, "a term without words");
    assert!(found(&blank).is_empty(), "matches nothing");
}

#[tokio::test]
async fn the_filter_narrows_the_search_to_rooms_senders_and_types() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let mut other = second_room(db.pool(), "two", &alice).await;
    let _here = say(&mut scene.timeline, &alice, "here", "alpha here").await;
    let _there = say(&mut other.timeline, &alice, "there", "alpha there").await;
    let _name = scene
        .timeline
        .state(&Spec {
            name: "alpha_name",
            kind: "m.room.name",
            state_key: Some(""),
            sender: &alice,
            content: json!({"name": "alpha"}),
        })
        .await;
    let query =
        |filter: Value| json!({"search_term": "alpha", "order_by": "recent", "filter": filter});
    let token = &scene.alice.token;

    let everywhere = search(&scene.state, token, query(json!({}))).await;
    let first_room = search(&scene.state, token, query(json!({"rooms": [ROOM]}))).await;
    let second = search(&scene.state, token, query(json!({"rooms": [other.id]}))).await;
    let not_first = search(&scene.state, token, query(json!({"not_rooms": [ROOM]}))).await;
    let names = search(
        &scene.state,
        token,
        query(json!({"types": ["m.room.name"]})),
    )
    .await;
    let no_room_events = search(
        &scene.state,
        token,
        query(json!({"not_types": ["m.room.*"]})),
    )
    .await;
    let bob = search(
        &scene.state,
        token,
        query(json!({"senders": [scene.bob.mxid]})),
    )
    .await;

    assert_eq!(
        found(&everywhere),
        ["$alpha_name", "$there", "$here"],
        "everything, newest first"
    );
    assert_eq!(found(&first_room), ["$alpha_name", "$here"], "one room");
    assert_eq!(found(&second), ["$there"], "the other room");
    assert_eq!(found(&not_first), ["$there"], "not the first room");
    assert_eq!(found(&names), ["$alpha_name"], "one type");
    assert!(
        found(&no_room_events).is_empty(),
        "the wildcard excludes all"
    );
    assert!(found(&bob).is_empty(), "nobody else sent anything");
}

#[tokio::test]
async fn another_users_private_room_is_never_searched() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let bob = scene.bob.mxid.clone();
    let mut private = second_room(db.pool(), "bobs", &bob).await;
    let _mine = say(
        &mut scene.timeline,
        &scene.alice.mxid,
        "mine",
        "secret of alice",
    )
    .await;
    let _theirs = say(&mut private.timeline, &bob, "theirs", "secret of bob").await;
    let anywhere = json!({"search_term": "secret", "order_by": "recent"});
    let named = json!({"search_term": "secret", "filter": {"rooms": [private.id]}});

    let alice_anywhere = search(&scene.state, &scene.alice.token, anywhere.clone()).await;
    let alice_named = search(&scene.state, &scene.alice.token, named).await;
    let bob_anywhere = search(&scene.state, &scene.bob.token, anywhere).await;

    assert_eq!(found(&alice_anywhere), ["$mine"], "only her own room");
    assert_eq!(alice_anywhere["count"], 1, "the other room is not counted");
    assert!(
        found(&alice_named).is_empty(),
        "naming the room opens nothing"
    );
    assert_eq!(alice_named["count"], 0, "and nothing is counted");
    assert_eq!(found(&bob_anywhere), ["$theirs"], "bob finds his room's");
}

#[tokio::test]
async fn a_redacted_event_is_not_found_in_either_order() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let _gone = say(
        &mut scene.timeline,
        &alice,
        "gone",
        "This message is going to be redacted",
    )
    .await;
    let _kept = say(
        &mut scene.timeline,
        &alice,
        "kept",
        "This message is not going to be redacted",
    )
    .await;
    let marked = matrix_redaction::set_redacted_by(db.pool(), "$gone", "$redaction")
        .await
        .expect("the redaction applies");
    assert!(marked, "the event was redacted");

    for order in ["rank", "recent"] {
        let answer = search(
            &scene.state,
            &scene.alice.token,
            json!({"search_term": "redacted", "order_by": order}),
        )
        .await;

        assert_eq!(found(&answer), ["$kept"], "{order}");
        assert_eq!(answer["count"], 1, "{order}: the count leaves it out");
    }
}

#[tokio::test]
async fn next_batch_pages_through_the_results_newest_first() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    for number in 1..=7 {
        let name = format!("m{number}");
        let body = format!("Message number {number}");
        let _sent = say(&mut scene.timeline, &alice, &name, &body).await;
    }
    let criteria = json!({"search_term": "Message", "order_by": "recent", "filter": {"limit": 3}});
    let token = &scene.alice.token;

    let first = page(&scene.state, token, "", &criteria).await;
    let second = page(&scene.state, token, &next(&first), &criteria).await;
    let third = page(&scene.state, token, &next(&second), &criteria).await;

    assert_eq!(found(&first), ["$m7", "$m6", "$m5"], "the newest three");
    assert_eq!(found(&second), ["$m4", "$m3", "$m2"], "the next three");
    assert_eq!(found(&third), ["$m1"], "the last one");
    for answer in [&first, &second, &third] {
        assert_eq!(answer["count"], 7, "the count is of all the results");
    }
    assert!(
        third.get("next_batch").is_none(),
        "a short page is the last"
    );
}

#[tokio::test]
async fn a_full_last_page_is_followed_by_an_empty_one_without_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    for number in 1..=4 {
        let _sent = say(
            &mut scene.timeline,
            &alice,
            &format!("m{number}"),
            "Message",
        )
        .await;
    }
    let criteria = json!({"search_term": "Message", "order_by": "recent", "filter": {"limit": 2}});
    let token = &scene.alice.token;

    let first = page(&scene.state, token, "", &criteria).await;
    let second = page(&scene.state, token, &next(&first), &criteria).await;
    let last = page(&scene.state, token, &next(&second), &criteria).await;

    assert_eq!(found(&second), ["$m2", "$m1"], "the last two");
    assert!(found(&last).is_empty(), "nothing is left");
    assert_eq!(last["count"], 4, "the count stays");
    assert!(last.get("next_batch").is_none(), "and there is no more");
}

#[tokio::test]
async fn rank_puts_the_closest_match_first_and_recent_the_newest() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let _best = say(
        &mut scene.timeline,
        &alice,
        "best",
        "alpha alpha alpha alpha",
    )
    .await;
    let _weak = say(
        &mut scene.timeline,
        &alice,
        "weak",
        "alpha beta gamma delta",
    )
    .await;
    let token = &scene.alice.token;

    let ranked = search(&scene.state, token, json!({"search_term": "alpha"})).await;
    let recent = search(
        &scene.state,
        token,
        json!({"search_term": "alpha", "order_by": "recent"}),
    )
    .await;

    assert_eq!(found(&ranked), ["$best", "$weak"], "closest first");
    assert_eq!(found(&recent), ["$weak", "$best"], "newest first");
    let rank = |place: usize| ranked["results"][place]["rank"].as_f64().expect("a rank");
    assert!(rank(0) > rank(1), "a higher rank for the closer match");
}

#[tokio::test]
async fn event_context_returns_the_events_around_a_result() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    for number in 1..=7 {
        let name = format!("m{number}");
        let body = format!("Message number {number}");
        let _sent = say(&mut scene.timeline, &alice, &name, &body).await;
    }

    let answer = search(
        &scene.state,
        &scene.alice.token,
        json!({
            "search_term": "Message 4",
            "order_by": "recent",
            "filter": {"limit": 1, "rooms": [ROOM]},
            "event_context": {"before_limit": 2, "after_limit": 2, "include_profile": true},
        }),
    )
    .await;

    let context = &answer["results"][0]["context"];
    assert_eq!(answer["count"], 1, "one result");
    assert!(answer["next_batch"].is_string(), "a full page has a token");
    assert_eq!(
        ids(&context["events_before"]),
        ["$m3", "$m2"],
        "nearest first"
    );
    assert_eq!(
        ids(&context["events_after"]),
        ["$m5", "$m6"],
        "oldest first"
    );
    assert!(context["start"].is_string(), "a start token");
    assert!(context["end"].is_string(), "an end token");
    assert!(
        context["profile_info"][&alice].is_object(),
        "the sender's profile"
    );
}

#[tokio::test]
async fn context_defaults_to_five_events_each_side_and_is_absent_unasked() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    for number in 1..=13 {
        let name = format!("m{number}");
        let body = format!("note {number}");
        let _sent = say(&mut scene.timeline, &alice, &name, &body).await;
    }
    let token = &scene.alice.token;

    let asked = search(
        &scene.state,
        token,
        json!({"search_term": "note 7", "event_context": {}}),
    )
    .await;
    let unasked = search(&scene.state, token, json!({"search_term": "note 7"})).await;

    let context = &asked["results"][0]["context"];
    assert_eq!(ids(&context["events_before"]).len(), 5, "five before");
    assert_eq!(ids(&context["events_after"]).len(), 5, "five after");
    assert!(
        context.get("profile_info").is_none(),
        "no profiles unless asked"
    );
    assert!(
        unasked["results"][0].get("context").is_none(),
        "no context unless asked"
    );
}

#[tokio::test]
async fn include_state_returns_the_current_state_of_the_result_rooms() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let _hit = say(&mut scene.timeline, &scene.alice.mxid, "hit", "findable").await;
    let token = &scene.alice.token;

    let answer = search(
        &scene.state,
        token,
        json!({"search_term": "findable", "include_state": true}),
    )
    .await;
    let empty = search(
        &scene.state,
        token,
        json!({"search_term": "unwritten", "include_state": true}),
    )
    .await;

    let mut state = ids(&answer["state"][ROOM]);
    state.sort();
    assert_eq!(state, ["$alice_join", "$create"], "the room's state events");
    assert_eq!(empty["state"], json!({}), "no result rooms, no state");
}

#[tokio::test]
async fn groupings_sort_the_results_by_room_and_sender() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let (alice, bob) = (scene.alice.mxid.clone(), scene.bob.mxid.clone());
    let _join = scene.timeline.member("bob_join", &bob, "join").await;
    let mut other = second_room(db.pool(), "two", &alice).await;
    let _a = say(&mut scene.timeline, &alice, "a", "topic one").await;
    let _b = say(&mut scene.timeline, &bob, "b", "topic two").await;
    let _c = say(&mut other.timeline, &alice, "c", "topic three").await;

    let answer = search(
        &scene.state,
        &scene.alice.token,
        json!({
            "search_term": "topic",
            "order_by": "recent",
            "groupings": {"group_by": [{"key": "room_id"}, {"key": "sender"}]},
        }),
    )
    .await;

    let groups = &answer["groups"];
    assert_eq!(
        groups["room_id"][ROOM]["results"],
        json!(["$b", "$a"]),
        "a room"
    );
    assert_eq!(
        groups["room_id"][&other.id]["results"],
        json!(["$c"]),
        "another"
    );
    assert_eq!(
        groups["sender"][&alice]["results"],
        json!(["$c", "$a"]),
        "alice"
    );
    assert_eq!(groups["sender"][&bob]["results"], json!(["$b"]), "bob");
    assert_eq!(groups["sender"][&alice]["order"], 1, "first in the list");
    assert_eq!(groups["sender"][&bob]["order"], 2, "second in the list");
}

#[tokio::test]
async fn history_visibility_hides_what_a_user_could_not_read() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let (alice, bob) = (scene.alice.mxid.clone(), scene.bob.mxid.clone());
    let _visibility = scene
        .timeline
        .visibility("joined_only", &alice, "joined")
        .await;
    let _before = say(&mut scene.timeline, &alice, "before", "history before bob").await;
    let _join = scene.timeline.member("bob_join", &bob, "join").await;
    let _after = say(&mut scene.timeline, &alice, "after", "history after bob").await;
    let criteria = json!({"search_term": "history", "order_by": "recent"});

    let alice_sees = search(&scene.state, &scene.alice.token, criteria.clone()).await;
    let bob_sees = search(&scene.state, &scene.bob.token, criteria).await;

    assert_eq!(
        found(&alice_sees),
        ["$after", "$before"],
        "alice was there for both"
    );
    assert_eq!(found(&bob_sees), ["$after"], "bob joined in between");
}

#[tokio::test]
async fn a_user_who_left_finds_what_was_said_while_joined() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let (alice, bob) = (scene.alice.mxid.clone(), scene.bob.mxid.clone());
    let _join = scene.timeline.member("bob_join", &bob, "join").await;
    let _early = say(
        &mut scene.timeline,
        &alice,
        "early",
        "words while bob stayed",
    )
    .await;
    let _leave = scene.timeline.member("bob_leave", &bob, "leave").await;
    let _late = say(&mut scene.timeline, &alice, "late", "words after bob left").await;

    let answer = search(
        &scene.state,
        &scene.bob.token,
        json!({"search_term": "words", "order_by": "recent"}),
    )
    .await;

    assert_eq!(found(&answer), ["$early"], "only the part bob was in");
}

#[tokio::test]
async fn categories_other_than_room_events_are_ignored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool()).await;
    let token = Some(scene.alice.token.as_str());
    let unknown = json!({"search_categories": {"users": {"search_term": "x"}}});

    let empty = post(&scene.state, "", &json!({"search_categories": {}}), token).await;
    let other = post(&scene.state, "", &unknown, token).await;

    assert_eq!(empty.0, StatusCode::OK, "an empty search: {}", empty.1);
    assert_eq!(empty.1, json!({"search_categories": {}}), "answers nothing");
    assert_eq!(other.0, StatusCode::OK, "an unknown category: {}", other.1);
    assert_eq!(other.1, json!({"search_categories": {}}), "is ignored");
}

#[tokio::test]
async fn a_bad_request_is_refused_in_the_matrix_shape() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool()).await;
    let token = Some(scene.alice.token.as_str());
    let wrapped = |criteria: Value| json!({"search_categories": {"room_events": criteria}});
    let cases = [
        ("", json!({}), "M_BAD_JSON"),
        ("", wrapped(json!({})), "M_BAD_JSON"),
        (
            "",
            wrapped(json!({"search_term": "x", "order_by": "oldest"})),
            "M_INVALID_PARAM",
        ),
        (
            "",
            wrapped(json!({"search_term": "x", "keys": ["type"]})),
            "M_INVALID_PARAM",
        ),
        (
            "",
            wrapped(json!({"search_term": "x", "groupings": {"group_by": [{"key": "type"}]}})),
            "M_INVALID_PARAM",
        ),
        (
            "?next_batch=nonsense",
            wrapped(json!({"search_term": "x"})),
            "M_INVALID_PARAM",
        ),
    ];

    for (query, body, errcode) in cases {
        let answer = post(&scene.state, query, &body, token).await;
        assert_error(&answer, StatusCode::BAD_REQUEST, errcode);
    }
    let anonymous = post(
        &scene.state,
        "",
        &wrapped(json!({"search_term": "x"})),
        None,
    )
    .await;
    assert_error(&anonymous, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}
