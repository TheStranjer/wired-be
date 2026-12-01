//! Tests of what an upgrade carries into the new room: the user's push rules and tags.

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::tests::upgrade_ok;
use crate::{
    matrix::client::{
        rooms::create::tests::{Signed, create_ok, quiet_state, signed},
        router,
        upgrade_state::copy_user_state_on_room_upgrade,
    },
    state::AppState,
};

/// Sends one request to the whole client router as `who`, reporting status and JSON body.
async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    who: &Signed,
    body: &Value,
) -> (StatusCode, Value) {
    let response = router(state)
        .with_state(state.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(CONTENT_TYPE, "application/json")
                .header(AUTHORIZATION, &who.bearer)
                .body(Body::from(body.to_string()))
                .expect("a request"),
        )
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body reads")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A request that must answer 200; returns its body.
async fn call_ok(state: &AppState, method: &str, uri: &str, who: &Signed, body: &Value) -> Value {
    let (status, answer) = call(state, method, uri, who, body).await;
    assert_eq!(status, StatusCode::OK, "{method} {uri} answers: {answer}");
    answer
}

/// Joins `who` to `room`.
async fn join(state: &AppState, who: &Signed, room: &str) {
    let _answer = call_ok(
        state,
        "POST",
        &format!("/v3/rooms/{room}/join"),
        who,
        &json!({}),
    )
    .await;
}

/// Gives `who` a `room` rule for `room` with `actions`.
async fn set_room_rule(state: &AppState, who: &Signed, room: &str, actions: &Value) {
    let _answer = call_ok(
        state,
        "PUT",
        &format!("/v3/pushrules/global/room/{room}"),
        who,
        &json!({ "actions": actions }),
    )
    .await;
}

/// Gives `who` an `override` rule `rule_id` that silences `room` through its `room_id`.
async fn set_override(state: &AppState, who: &Signed, rule_id: &str, room: &str) {
    let _answer = call_ok(
        state,
        "PUT",
        &format!("/v3/pushrules/global/override/{rule_id}"),
        who,
        &json!({
            "actions": ["dont_notify"],
            "conditions": [{"kind": "event_match", "key": "room_id", "pattern": room}],
        }),
    )
    .await;
}

/// Gives `who` the tag `tag` on `room` with `order`.
async fn set_tag(state: &AppState, who: &Signed, room: &str, tag: &str, order: f64) {
    let _answer = call_ok(
        state,
        "PUT",
        &format!("/v3/user/{}/rooms/{room}/tags/{tag}", who.user_id),
        who,
        &json!({ "order": order }),
    )
    .await;
}

/// The rule `rule_id` of `kind` that `who` has, or the error status.
async fn rule(state: &AppState, who: &Signed, kind: &str, rule_id: &str) -> (StatusCode, Value) {
    call(
        state,
        "GET",
        &format!("/v3/pushrules/global/{kind}/{rule_id}"),
        who,
        &json!({}),
    )
    .await
}

/// The tags `who` has on `room`.
async fn tags(state: &AppState, who: &Signed, room: &str) -> Value {
    let answer = call_ok(
        state,
        "GET",
        &format!("/v3/user/{}/rooms/{room}/tags", who.user_id),
        who,
        &json!({}),
    )
    .await;
    answer["tags"].clone()
}

/// The number of `room` rules `who` has.
async fn room_rule_count(state: &AppState, who: &Signed) -> usize {
    let answer = call_ok(state, "GET", "/v3/pushrules/global/", who, &json!({})).await;
    answer["room"].as_array().map_or(0, Vec::len)
}

/// Asserts `who` has the copied rules and tag for `new_room`, made from `old_room`'s.
async fn assert_copied(state: &AppState, who: &Signed, old_room: &str, new_room: &str) {
    let name = &who.user_id;
    let room_rule = rule(state, who, "room", new_room).await;
    assert_eq!(room_rule.0, StatusCode::OK, "{name} has a room rule");
    assert_eq!(room_rule.1["actions"], json!(["dont_notify"]), "{name}");
    let override_rule = rule(state, who, "override", &format!("ovr-{new_room}")).await;
    assert_eq!(override_rule.0, StatusCode::OK, "{name} has an override");
    assert_eq!(
        override_rule.1["conditions"],
        json!([{"kind": "event_match", "key": "room_id", "pattern": new_room}]),
        "{name}: the override is on the new room"
    );
    assert_eq!(
        tags(state, who, new_room).await,
        json!({"u.work": {"order": 0.25}}),
        "{name}: the tag"
    );
    let old_rule = rule(state, who, "room", old_room).await;
    assert_eq!(
        old_rule.0,
        StatusCode::OK,
        "{name} keeps the old room's rule"
    );
}

/// Makes `who` a public room and returns its ID.
async fn public_room(state: &AppState, who: &Signed) -> String {
    create_ok(
        state,
        who,
        &json!({"preset": "public_chat", "room_version": "10"}),
    )
    .await
}

/// Gives `who` the rules and tag of the tests for `room`.
async fn configure(state: &AppState, who: &Signed, room: &str) {
    set_room_rule(state, who, room, &json!(["dont_notify"])).await;
    set_override(state, who, &format!("ovr-{room}"), room).await;
    set_tag(state, who, room, "u.work", 0.25).await;
}

#[tokio::test]
async fn upgrading_carries_the_rules_and_tags_to_the_new_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "us_alice").await;
    let bob = signed(db.pool(), &state, "us_bob").await;
    let old = public_room(&state, &alice).await;
    join(&state, &bob, &old).await;
    configure(&state, &alice, &old).await;
    configure(&state, &bob, &old).await;
    set_room_rule(&state, &alice, "!other:example.test", &json!(["notify"])).await;

    let new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;

    assert_copied(&state, &alice, &old, &new).await;
    assert_eq!(
        rule(&state, &bob, "room", &new).await.0,
        StatusCode::NOT_FOUND,
        "bob has not joined the new room yet"
    );
    assert_eq!(
        tags(&state, &bob, &new).await,
        json!({}),
        "no tag for bob yet"
    );

    join(&state, &bob, &new).await;

    assert_copied(&state, &bob, &old, &new).await;
    assert_eq!(
        room_rule_count(&state, &alice).await,
        3,
        "the old room, the new room and another room: nothing else is added"
    );
    let other = rule(&state, &alice, "room", "!other:example.test").await;
    assert_eq!(other.1["actions"], json!(["notify"]), "another room's rule");
}

#[tokio::test]
async fn copying_does_not_overwrite_what_the_new_room_has() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "us_keep").await;
    let old = public_room(&state, &alice).await;
    configure(&state, &alice, &old).await;
    let new = upgrade_ok(&state, &alice, &old, &json!({"new_version": "11"})).await;
    set_room_rule(&state, &alice, &new, &json!(["notify"])).await;
    set_tag(&state, &alice, &new, "u.work", 0.9).await;
    set_tag(&state, &alice, &old, "u.extra", 0.5).await;

    copy_user_state_on_room_upgrade(&state, &alice.user_id, &old, &new)
        .await
        .expect("the copy runs again");

    let kept = rule(&state, &alice, "room", &new).await;
    assert_eq!(kept.1["actions"], json!(["notify"]), "the rule is kept");
    assert_eq!(
        tags(&state, &alice, &new).await,
        json!({"u.work": {"order": 0.9}, "u.extra": {"order": 0.5}}),
        "an existing tag is kept and a missing one is added"
    );
    assert_eq!(room_rule_count(&state, &alice).await, 2, "no duplicates");
}

#[tokio::test]
async fn a_manually_upgraded_room_carries_the_creators_rules_and_tags() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "us_manual").await;
    let old = public_room(&state, &alice).await;
    configure(&state, &alice, &old).await;

    let new = create_ok(
        &state,
        &alice,
        &json!({
            "preset": "public_chat",
            "room_version": "11",
            "creation_content": {"predecessor": {"room_id": old}},
        }),
    )
    .await;

    assert_copied(&state, &alice, &old, &new).await;
}

#[tokio::test]
async fn a_predecessor_the_user_was_never_in_copies_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "us_owner").await;
    let carol = signed(db.pool(), &state, "us_carol").await;
    let old = public_room(&state, &alice).await;
    configure(&state, &carol, &old).await;

    let new = create_ok(
        &state,
        &carol,
        &json!({"creation_content": {"predecessor": {"room_id": old}}}),
    )
    .await;

    assert_eq!(
        rule(&state, &carol, "room", &new).await.0,
        StatusCode::NOT_FOUND,
        "carol was not in the predecessor"
    );
    assert_eq!(
        tags(&state, &carol, &new).await,
        json!({}),
        "no tags either"
    );
}
