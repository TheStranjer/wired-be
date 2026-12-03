//! Tests of `GET /v1/rooms/{roomId}/hierarchy`, through the create, state and hierarchy routers.

mod depth_first;
mod remote;

use axum::{
    Router,
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::router;
use crate::{
    matrix::{
        client::{
            rooms::create::{
                self,
                tests::{Signed, create_ok, quiet_state, signed},
            },
            state as state_area,
        },
        events::{
            builder::{BuildRequest, build_event},
            check::Verdict,
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
    },
    state::AppState,
};

/// `text` as one URL path segment.
fn enc(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// Sends one request, reporting status and JSON body.
async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let routes: Router = Router::new()
        .merge(create::router(state))
        .merge(state_area::router())
        .merge(router())
        .with_state(state.clone());
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(CONTENT_TYPE, "application/json");
    if let Some(value) = bearer {
        builder = builder.header(AUTHORIZATION, value);
    }
    let payload = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
    let response = routes
        .oneshot(builder.body(payload).expect("a request"))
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

/// The hierarchy of `room` as `who` with `query` (including its `?`), which must answer `want`.
async fn hierarchy(
    state: &AppState,
    who: &Signed,
    room: &str,
    query: &str,
    want: StatusCode,
) -> Value {
    let uri = format!("/v1/rooms/{}/hierarchy{query}", enc(room));
    let (status, answer) = call(state, "GET", &uri, Some(&who.bearer), None).await;
    assert_eq!(status, want, "GET {uri} answers: {answer}");
    answer
}

/// The hierarchy of `room` as `who` with no query, which must succeed.
async fn walk(state: &AppState, who: &Signed, room: &str) -> Value {
    hierarchy(state, who, room, "", StatusCode::OK).await
}

/// The room IDs of the `rooms` of an answer, in order.
fn ids(answer: &Value) -> Vec<String> {
    answer["rooms"]
        .as_array()
        .expect("a rooms list")
        .iter()
        .map(|room| room["room_id"].as_str().expect("a room_id").to_owned())
        .collect()
}

/// A public room named `name` made by `who`.
async fn public_room(state: &AppState, who: &Signed, name: &str) -> String {
    let body = json!({"name": name, "preset": "public_chat"});
    create_ok(state, who, &body).await
}

/// A private room named `name` made by `who`.
async fn private_room(state: &AppState, who: &Signed, name: &str) -> String {
    let body = json!({"name": name, "preset": "private_chat"});
    create_ok(state, who, &body).await
}

/// A public space named `name` made by `who`.
async fn public_space(state: &AppState, who: &Signed, name: &str) -> String {
    let body = json!({
        "name": name,
        "topic": "A space",
        "preset": "public_chat",
        "creation_content": {"type": "m.space"},
    });
    create_ok(state, who, &body).await
}

/// A private space named `name` made by `who`.
async fn private_space(state: &AppState, who: &Signed, name: &str) -> String {
    let body = json!({
        "name": name,
        "preset": "private_chat",
        "creation_content": {"type": "m.space"},
    });
    create_ok(state, who, &body).await
}

/// Sets the state event `kind` / `key` of `room` as `who` through the endpoint.
async fn set_state(state: &AppState, who: &Signed, room: &str, slot: (&str, &str), body: &Value) {
    let uri = format!("/v3/rooms/{}/state/{}/{}", enc(room), slot.0, enc(slot.1));
    let (status, answer) = call(state, "PUT", &uri, Some(&who.bearer), Some(body)).await;
    assert_eq!(status, StatusCode::OK, "PUT {uri} answers: {answer}");
}

/// Links `child` under `space` with `content` (which should name `via`).
async fn link(state: &AppState, who: &Signed, space: &str, child: &str, content: &Value) {
    set_state(state, who, space, ("m.space.child", child), content).await;
}

/// Links `child` under `space` through this server.
async fn link_local(state: &AppState, who: &Signed, space: &str, child: &str) {
    let via = json!({"via": [state.config.matrix.server_name]});
    link(state, who, space, child, &via).await;
}

/// Links `child` under `space` through this server with the `order` key `order`.
async fn link_ordered(state: &AppState, who: &Signed, space: &str, child: &str, order: &str) {
    let content = json!({"via": [state.config.matrix.server_name], "order": order});
    link(state, who, space, child, &content).await;
}

/// Sends the state event `slot` as `sender`, bypassing the endpoint.
async fn send_as(state: &AppState, room: &str, sender: &str, slot: (&str, &str), content: &Value) {
    let pdu = build_event(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id: room,
            sender,
            event_type: slot.0,
            state_key: Some(slot.1),
            content,
            redacts: None,
        },
    )
    .await
    .expect("the event builds");
    let outcome = persist_event(state, pdu.version, &pdu, PersistOptions::default())
        .await
        .expect("the event persists");
    assert!(
        matches!(
            outcome,
            PersistOutcome::Persisted {
                verdict: Verdict::Accepted,
                ..
            }
        ),
        "the event is accepted: {outcome:?}"
    );
}

/// Has `who` join `room` (which must be open to it).
async fn join(state: &AppState, room: &str, who: &Signed) {
    let slot = ("m.room.member", who.user_id.as_str());
    send_as(
        state,
        room,
        &who.user_id,
        slot,
        &json!({"membership": "join"}),
    )
    .await;
}

#[tokio::test]
async fn a_two_level_space_lists_its_rooms_in_order() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_alice").await;
    let space = public_space(&state, &alice, "Top").await;
    let first = public_room(&state, &alice, "First").await;
    let second = private_room(&state, &alice, "Second").await;
    let sub = public_space(&state, &alice, "Sub").await;
    let deep = public_room(&state, &alice, "Deep").await;
    link_ordered(&state, &alice, &space, &first, "1").await;
    link_ordered(&state, &alice, &space, &second, "2").await;
    link_ordered(&state, &alice, &space, &sub, "3").await;
    link_local(&state, &alice, &sub, &deep).await;

    let answer = walk(&state, &alice, &space).await;

    assert_eq!(ids(&answer), [space, first.clone(), second, sub, deep]);
    assert!(answer.get("next_batch").is_none(), "one page: {answer}");
    let root = &answer["rooms"][0];
    assert_eq!(root["name"], "Top");
    assert_eq!(root["topic"], "A space");
    assert_eq!(root["room_type"], "m.space");
    assert_eq!(root["join_rule"], "public");
    assert_eq!(root["num_joined_members"], 1);
    assert_eq!(root["world_readable"], false);
    assert_eq!(root["guest_can_join"], false);
    assert!(root["room_version"].is_string(), "a version: {root}");
    assert!(root.get("avatar_url").is_none(), "no avatar: {root}");
    assert!(root.get("canonical_alias").is_none(), "no alias: {root}");
    let stripped = root["children_state"].as_array().expect("children_state");
    assert_eq!(stripped.len(), 3, "three links: {root}");
    let link_event = stripped.first().expect("a first link");
    assert_eq!(link_event["type"], "m.space.child");
    assert_eq!(link_event["state_key"], first.as_str());
    assert_eq!(link_event["sender"], alice.user_id.as_str());
    assert_eq!(link_event["content"]["order"], "1");
    assert!(link_event["origin_server_ts"].is_i64(), "a timestamp");
    let leaf = &answer["rooms"][1];
    assert_eq!(leaf["name"], "First");
    assert!(leaf.get("room_type").is_none(), "not a space: {leaf}");
    assert_eq!(leaf["children_state"], json!([]));
    assert_eq!(
        answer["rooms"][3]["children_state"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(answer["rooms"][4]["children_state"], json!([]));
}

#[tokio::test]
async fn suggested_only_follows_only_suggested_children() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_sugg").await;
    let space = public_space(&state, &alice, "Top").await;
    let wanted = public_room(&state, &alice, "Wanted").await;
    let other = public_room(&state, &alice, "Other").await;
    let server = &state.config.matrix.server_name;
    let suggested = json!({"via": [server], "suggested": true, "order": "a"});
    link(&state, &alice, &space, &wanted, &suggested).await;
    link_ordered(&state, &alice, &space, &other, "b").await;

    let all = walk(&state, &alice, &space).await;
    assert_eq!(ids(&all), [space.clone(), wanted.clone(), other]);

    let only = hierarchy(
        &state,
        &alice,
        &space,
        "?suggested_only=true",
        StatusCode::OK,
    )
    .await;
    assert_eq!(ids(&only), [space.clone(), wanted]);
    let stripped = only["rooms"][0]["children_state"]
        .as_array()
        .expect("a list");
    assert_eq!(stripped.len(), 1, "only the suggested link: {only}");

    let off = hierarchy(
        &state,
        &alice,
        &space,
        "?suggested_only=false",
        StatusCode::OK,
    )
    .await;
    assert_eq!(ids(&off), ids(&all));
}

#[tokio::test]
async fn max_depth_stops_the_walk() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_depth").await;
    let space = public_space(&state, &alice, "Top").await;
    let middle = public_space(&state, &alice, "Middle").await;
    let leaf = public_room(&state, &alice, "Leaf").await;
    link_local(&state, &alice, &space, &middle).await;
    link_local(&state, &alice, &middle, &leaf).await;

    let zero = hierarchy(&state, &alice, &space, "?max_depth=0", StatusCode::OK).await;
    assert_eq!(ids(&zero), std::slice::from_ref(&space));
    assert_eq!(
        zero["rooms"][0]["children_state"]
            .as_array()
            .expect("a list")
            .len(),
        1,
        "the root still lists its links: {zero}"
    );
    let one = hierarchy(&state, &alice, &space, "?max_depth=1", StatusCode::OK).await;
    assert_eq!(ids(&one), [space.clone(), middle.clone()]);
    let two = hierarchy(&state, &alice, &space, "?max_depth=2", StatusCode::OK).await;
    assert_eq!(ids(&two), [space, middle, leaf]);

    let bad = hierarchy(
        &state,
        &alice,
        "!x:y",
        "?max_depth=-1",
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(bad["errcode"], "M_INVALID_PARAM");
}

#[tokio::test]
async fn a_private_child_is_hidden_with_everything_below_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_owner").await;
    let bob = signed(db.pool(), &state, "hi_guest").await;
    let space = public_space(&state, &alice, "Top").await;
    let open = public_room(&state, &alice, "Open").await;
    let secret = private_space(&state, &alice, "Secret").await;
    let below = public_room(&state, &alice, "Below").await;
    link_local(&state, &alice, &space, &open).await;
    link_local(&state, &alice, &space, &secret).await;
    link_local(&state, &alice, &secret, &below).await;

    let owner = walk(&state, &alice, &space).await;
    assert_eq!(ids(&owner).len(), 4, "the owner sees every room: {owner}");

    let guest = walk(&state, &bob, &space).await;
    assert_eq!(ids(&guest), [space, open], "{guest}");
    let listed = guest["rooms"][0]["children_state"]
        .as_array()
        .expect("a list");
    assert_eq!(listed.len(), 2, "the root's links are all listed: {guest}");

    let refused = hierarchy(&state, &bob, &secret, "", StatusCode::FORBIDDEN).await;
    assert_eq!(refused["errcode"], "M_FORBIDDEN");
}

#[tokio::test]
async fn a_root_that_is_unknown_or_unauthenticated_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_root").await;

    let missing = "!nowhere:home.test";
    let unknown = hierarchy(&state, &alice, missing, "", StatusCode::FORBIDDEN).await;
    assert_eq!(unknown["errcode"], "M_FORBIDDEN");
    let (status, body) = call(&state, "GET", "/v1/rooms/%21a%3Ab/hierarchy", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["errcode"], "M_MISSING_TOKEN");
}

#[tokio::test]
async fn a_cycle_is_walked_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_cycle").await;
    let space = public_space(&state, &alice, "Top").await;
    let other = public_space(&state, &alice, "Other").await;
    link_local(&state, &alice, &space, &other).await;
    link_local(&state, &alice, &other, &space).await;
    link_local(&state, &alice, &other, &other).await;

    let answer = walk(&state, &alice, &space).await;

    assert_eq!(ids(&answer), [space, other]);
    assert!(answer.get("next_batch").is_none(), "nothing left: {answer}");
}

#[tokio::test]
async fn pages_resume_with_next_batch() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_page").await;
    let bob = signed(db.pool(), &state, "hi_pager").await;
    let space = public_space(&state, &alice, "Top").await;
    let one = public_room(&state, &alice, "One").await;
    let two = public_room(&state, &alice, "Two").await;
    let three = public_room(&state, &alice, "Three").await;
    link_ordered(&state, &alice, &space, &one, "1").await;
    link_ordered(&state, &alice, &space, &two, "2").await;
    link_ordered(&state, &alice, &space, &three, "3").await;

    let first = hierarchy(&state, &alice, &space, "?limit=2", StatusCode::OK).await;
    assert_eq!(ids(&first), [space.clone(), one]);
    let token = first["next_batch"]
        .as_str()
        .expect("a next_batch")
        .to_owned();

    let query = format!("?limit=2&from={}", enc(&token));
    let second = hierarchy(&state, &alice, &space, &query, StatusCode::OK).await;
    assert_eq!(ids(&second), [two, three]);
    assert!(
        second.get("next_batch").is_none(),
        "the last page: {second}"
    );

    let changed = format!("?suggested_only=true&from={}", enc(&token));
    let bad = hierarchy(&state, &alice, &space, &changed, StatusCode::BAD_REQUEST).await;
    assert_eq!(bad["errcode"], "M_INVALID_PARAM");
    let stolen = hierarchy(&state, &bob, &space, &query, StatusCode::BAD_REQUEST).await;
    assert_eq!(stolen["errcode"], "M_INVALID_PARAM");
    let junk = hierarchy(
        &state,
        &alice,
        &space,
        "?from=nope",
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(junk["errcode"], "M_INVALID_PARAM");
    let zero = hierarchy(&state, &alice, &space, "?limit=0", StatusCode::BAD_REQUEST).await;
    assert_eq!(zero["errcode"], "M_INVALID_PARAM");
    let capped = hierarchy(&state, &alice, &space, "?limit=100000", StatusCode::OK).await;
    assert_eq!(ids(&capped).len(), 4, "a huge limit is capped, not refused");
}

#[tokio::test]
async fn children_follow_order_then_the_rest() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_order").await;
    let space = public_space(&state, &alice, "Top").await;
    let late = public_room(&state, &alice, "Late").await;
    let plain = public_room(&state, &alice, "Plain").await;
    let early = public_room(&state, &alice, "Early").await;
    link_ordered(&state, &alice, &space, &late, "b").await;
    link_local(&state, &alice, &space, &plain).await;
    link_ordered(&state, &alice, &space, &early, "a").await;

    let answer = walk(&state, &alice, &space).await;

    assert_eq!(ids(&answer), [space, early, late, plain]);
}

#[tokio::test]
async fn links_without_a_usable_via_or_room_are_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_via").await;
    let space = public_space(&state, &alice, "Top").await;
    let kept = public_room(&state, &alice, "Kept").await;
    let removed = public_room(&state, &alice, "Removed").await;
    link_local(&state, &alice, &space, &kept).await;
    link(&state, &alice, &space, &removed, &json!({})).await;
    link(
        &state,
        &alice,
        &space,
        "!gone:remote.test",
        &json!({"via": ["remote.test"]}),
    )
    .await;

    let answer = walk(&state, &alice, &space).await;

    assert_eq!(ids(&answer), [space, kept]);
}

#[tokio::test]
async fn rooms_open_to_a_user_by_membership_or_rules_are_shown() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_rules").await;
    let bob = signed(db.pool(), &state, "hi_bob").await;
    let space = public_space(&state, &alice, "Top").await;
    let invited = private_room(&state, &alice, "Invited").await;
    let readable = private_room(&state, &alice, "Readable").await;
    let restricted = private_room(&state, &alice, "Restricted").await;
    let closed = private_room(&state, &alice, "Closed").await;
    for (order, child) in [
        (1, &invited),
        (2, &readable),
        (3, &restricted),
        (4, &closed),
    ] {
        link_ordered(&state, &alice, &space, child, &order.to_string()).await;
    }
    let history = json!({"history_visibility": "world_readable"});
    set_state(
        &state,
        &alice,
        &readable,
        ("m.room.history_visibility", ""),
        &history,
    )
    .await;
    let rule = json!({
        "join_rule": "restricted",
        "allow": [{"type": "m.room_membership", "room_id": space}],
    });
    set_state(
        &state,
        &alice,
        &restricted,
        ("m.room.join_rules", ""),
        &rule,
    )
    .await;
    let invite = json!({"membership": "invite"});
    send_as(
        &state,
        &invited,
        &alice.user_id,
        ("m.room.member", &bob.user_id),
        &invite,
    )
    .await;

    let before = walk(&state, &bob, &space).await;
    assert_eq!(
        ids(&before),
        [space.clone(), invited.clone(), readable.clone()],
        "{before}"
    );
    assert_eq!(before["rooms"][2]["world_readable"], true);

    join(&state, &space, &bob).await;
    let after = walk(&state, &bob, &space).await;
    let allowed = json!([space]);
    assert_eq!(
        ids(&after),
        [space, invited, readable, restricted],
        "{after}"
    );
    let entry = &after["rooms"][3];
    assert_eq!(entry["join_rule"], "restricted");
    assert_eq!(entry["allowed_room_ids"], allowed);
    assert_eq!(entry["num_joined_members"], 1);
    assert!(
        !ids(&after).contains(&closed),
        "the closed room stays hidden"
    );
}

#[tokio::test]
async fn only_a_space_has_children() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "hi_plain").await;
    let space = public_space(&state, &alice, "Top").await;
    let plain = public_room(&state, &alice, "Plain").await;
    let hidden = public_room(&state, &alice, "Hidden").await;
    link_local(&state, &alice, &space, &plain).await;
    link_local(&state, &alice, &plain, &hidden).await;

    let answer = walk(&state, &alice, &space).await;

    assert_eq!(ids(&answer), [space.clone(), plain.clone()], "{answer}");
    assert_eq!(answer["rooms"][1]["children_state"], json!([]), "{answer}");
    assert!(
        answer.get("next_batch").is_none(),
        "nothing queued: {answer}"
    );

    let direct = walk(&state, &alice, &plain).await;
    assert_eq!(ids(&direct), [plain], "a plain room as the root: {direct}");
    assert_eq!(direct["rooms"][0]["children_state"], json!([]), "{direct}");
}
