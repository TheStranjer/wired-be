//! Tests of `GET /v1/room_summary/{roomIdOrAlias}`, through the create, state and membership routers.

use std::sync::Arc;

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
            membership,
            rooms::create::{
                self,
                tests::{Signed, create_ok, quiet_state, signed},
            },
            state as state_area,
        },
        federation::hierarchy::mock::{federating_state, start},
    },
    rate_limit::ManualClock,
    state::AppState,
};

/// `text` as one URL path segment or query value.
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
        .merge(membership::router(state))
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

/// The summary of `target` as `who` with `query` (including its `?`), which must answer `want`.
async fn summary(
    state: &AppState,
    who: &Signed,
    target: &str,
    query: &str,
    want: StatusCode,
) -> Value {
    let uri = format!("/v1/room_summary/{}{query}", enc(target));
    let (status, answer) = call(state, "GET", &uri, Some(&who.bearer), None).await;
    assert_eq!(status, want, "GET {uri} answers: {answer}");
    answer
}

/// Sets the state event `kind` with the empty key of `room` as `who`.
async fn set_state(state: &AppState, who: &Signed, room: &str, kind: &str, body: &Value) {
    let uri = format!("/v3/rooms/{}/state/{kind}", enc(room));
    let (status, answer) = call(state, "PUT", &uri, Some(&who.bearer), Some(body)).await;
    assert_eq!(status, StatusCode::OK, "PUT {uri} answers: {answer}");
}

#[tokio::test]
async fn a_restricted_room_names_its_allowed_rooms() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rs_restricted").await;
    let space = create_ok(
        &state,
        &alice,
        &json!({"preset": "public_chat", "creation_content": {"type": "m.space"}}),
    )
    .await;
    let room = create_ok(&state, &alice, &json!({"preset": "public_chat"})).await;
    let rule = json!({
        "join_rule": "restricted",
        "allow": [{"type": "m.room_membership", "room_id": space}],
    });
    set_state(&state, &alice, &room, "m.room.join_rules", &rule).await;

    let answer = summary(&state, &alice, &room, "", StatusCode::OK).await;

    assert_eq!(answer["room_id"], room.as_str(), "{answer}");
    assert_eq!(answer["join_rule"], "restricted", "{answer}");
    assert_eq!(answer["allowed_room_ids"], json!([space]), "{answer}");
    assert_eq!(answer["membership"], "join", "{answer}");

    let of_space = summary(&state, &alice, &space, "", StatusCode::OK).await;
    assert_eq!(of_space["room_type"], "m.space", "{of_space}");
    assert!(of_space.get("children_state").is_none(), "{of_space}");
}

#[tokio::test]
async fn an_invite_only_room_is_described_to_its_members_and_invitees_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rs_owner").await;
    let bob = signed(db.pool(), &state, "rs_other").await;
    let body = json!({"preset": "private_chat", "name": "Quiet", "topic": "Hush"});
    let room = create_ok(&state, &alice, &body).await;
    let encryption = json!({"algorithm": "m.megolm.v1.aes-sha2"});
    set_state(&state, &alice, &room, "m.room.encryption", &encryption).await;

    let answer = summary(&state, &alice, &room, "", StatusCode::OK).await;

    assert_eq!(answer["join_rule"], "invite", "{answer}");
    assert_eq!(answer["membership"], "join", "{answer}");
    assert_eq!(answer["name"], "Quiet", "{answer}");
    assert_eq!(answer["topic"], "Hush", "{answer}");
    assert_eq!(answer["encryption"], "m.megolm.v1.aes-sha2", "{answer}");
    assert_eq!(answer["num_joined_members"], 1, "{answer}");
    assert_eq!(answer["world_readable"], false, "{answer}");
    assert!(answer["guest_can_join"].is_boolean(), "{answer}");
    assert!(answer["room_version"].is_string(), "{answer}");
    assert!(answer.get("allowed_room_ids").is_none(), "{answer}");
    assert!(answer.get("children_state").is_none(), "{answer}");

    let hidden = summary(&state, &bob, &room, "", StatusCode::NOT_FOUND).await;
    assert_eq!(hidden["errcode"], "M_NOT_FOUND", "{hidden}");

    let uri = format!("/v3/rooms/{}/invite", enc(&room));
    let invite = json!({"user_id": bob.user_id});
    let (status, reply) = call(&state, "POST", &uri, Some(&alice.bearer), Some(&invite)).await;
    assert_eq!(status, StatusCode::OK, "invite answers: {reply}");
    let invited = summary(&state, &bob, &room, "", StatusCode::OK).await;
    assert_eq!(invited["membership"], "invite", "{invited}");
}

#[tokio::test]
async fn an_alias_resolves_and_the_unstable_path_answers_too() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rs_alias").await;
    let bob = signed(db.pool(), &state, "rs_visitor").await;
    let body = json!({"preset": "public_chat", "room_alias_name": "rs_lobby"});
    let room = create_ok(&state, &alice, &body).await;
    let alias = format!("#rs_lobby:{}", state.config.matrix.server_name);

    let answer = summary(&state, &bob, &alias, "", StatusCode::OK).await;

    assert_eq!(answer["room_id"], room.as_str(), "{answer}");
    assert_eq!(answer["canonical_alias"], alias.as_str(), "{answer}");
    assert_eq!(answer["membership"], "leave", "{answer}");

    let uri = format!("/unstable/im.nheko.summary/rooms/{}/summary", enc(&alias));
    let (status, unstable) = call(&state, "GET", &uri, Some(&bob.bearer), None).await;
    assert_eq!(status, StatusCode::OK, "{unstable}");
    assert_eq!(unstable, answer, "the same answer");
}

#[tokio::test]
async fn unknown_targets_and_missing_tokens_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rs_refused").await;
    let server = &state.config.matrix.server_name;

    for target in [
        format!("!nowhere:{server}"),
        format!("#nobody:{server}"),
        "!far:remote.test".to_owned(),
    ] {
        let answer = summary(&state, &alice, &target, "", StatusCode::NOT_FOUND).await;
        assert_eq!(answer["errcode"], "M_NOT_FOUND", "{target}: {answer}");
    }
    let bad = summary(&state, &alice, "nonsense", "", StatusCode::BAD_REQUEST).await;
    assert_eq!(bad["errcode"], "M_INVALID_PARAM", "{bad}");
    let (status, body) = call(&state, "GET", "/v1/room_summary/%21a%3Ab", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["errcode"], "M_MISSING_TOKEN", "{body}");
}

/// A mock's hierarchy answer for the room `room_id` joinable by `join_rule`.
fn remote_answer(room_id: &str, join_rule: &str) -> Value {
    let room = json!({
        "room_id": room_id,
        "name": "Far away",
        "num_joined_members": 7,
        "join_rule": join_rule,
        "world_readable": false,
        "guest_can_join": false,
        "encryption": "m.megolm.v1.aes-sha2",
        "allowed_room_ids": ["!elsewhere:remote.test"],
        "children_state": [],
    });
    json!({"room": room, "children": [], "inaccessible_children": []})
}

#[tokio::test]
async fn a_remote_room_is_asked_of_the_via_servers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool(), Arc::new(ManualClock::new()));
    let alice = signed(db.pool(), &state, "rs_remote").await;
    let mock = start().await;
    let (open, closed) = ("!open:remote.test", "!closed:remote.test");
    mock.answer(open, 200, remote_answer(open, "public"));
    mock.answer(closed, 200, remote_answer(closed, "invite"));
    let via = format!("?via={}", enc(&mock.destination));

    let answer = summary(&state, &alice, open, &via, StatusCode::OK).await;

    assert_eq!(answer["room_id"], open, "{answer}");
    assert_eq!(answer["name"], "Far away", "{answer}");
    assert_eq!(answer["num_joined_members"], 7, "{answer}");
    assert_eq!(answer["encryption"], "m.megolm.v1.aes-sha2", "{answer}");
    assert_eq!(answer["membership"], "leave", "{answer}");
    assert!(answer.get("allowed_room_ids").is_none(), "{answer}");
    assert!(answer.get("children_state").is_none(), "{answer}");

    let hidden = summary(&state, &alice, closed, &via, StatusCode::NOT_FOUND).await;
    assert_eq!(hidden["errcode"], "M_NOT_FOUND", "{hidden}");
    assert_eq!(mock.asked(), [open, closed], "both were asked for");

    sqlx::query(
        "INSERT INTO matrix_memberships
           (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, 'invite', '$rs_invite', 1, '@a:remote.test')",
    )
    .bind(closed)
    .bind(&alice.user_id)
    .execute(&state.db)
    .await
    .map(drop)
    .expect("the invite row inserts");
    let invited = summary(&state, &alice, closed, &via, StatusCode::OK).await;
    assert_eq!(invited["membership"], "invite", "{invited}");
}
