//! Tests of the request bodies of join, leave and forget: empty, custom, malformed.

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

use super::{
    joining::{path_of, public_room},
    member_content, membership, quiet_state, signed,
};
use crate::{matrix::client::router, state::AppState};

/// Posts the raw `body` to `uri` as `bearer`, reporting status and JSON body.
async fn post_raw(state: &AppState, uri: &str, bearer: &str, body: &str) -> (StatusCode, Value) {
    let response = router(state)
        .with_state(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(CONTENT_TYPE, "application/json")
                .header(AUTHORIZATION, bearer)
                .body(Body::from(body.to_owned()))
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

#[tokio::test]
async fn join_by_room_id_with_no_body_joins() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_nobody_a").await;
    let bob = signed(db.pool(), &state, "mb_nobody_b").await;
    let room = public_room(&state, &alice).await;

    let uri = format!("/v3/rooms/{}/join", path_of(&room));
    let (status, answer) = post_raw(&state, &uri, &bob.bearer, "").await;

    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    assert_eq!(answer, json!({"room_id": room}), "the room ID");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is joined"
    );
}

#[tokio::test]
async fn join_by_id_or_alias_with_no_body_joins() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_alias_a").await;
    let bob = signed(db.pool(), &state, "mb_alias_b").await;
    let room = public_room(&state, &alice).await;

    let uri = format!("/v3/join/{}", path_of(&room));
    let (status, answer) = post_raw(&state, &uri, &bob.bearer, "").await;

    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is joined"
    );
}

#[tokio::test]
async fn a_join_body_that_is_not_json_is_m_not_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_bad_a").await;
    let bob = signed(db.pool(), &state, "mb_bad_b").await;
    let room = public_room(&state, &alice).await;

    let uri = format!("/v3/rooms/{}/join", path_of(&room));
    let (status, answer) = post_raw(&state, &uri, &bob.bearer, "not json").await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "status: {answer}");
    assert_eq!(answer["errcode"], "M_NOT_JSON", "errcode");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await,
        None,
        "bob did not join"
    );
}

#[tokio::test]
async fn join_with_custom_content_copies_it_into_the_member_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_custom_a").await;
    let bob = signed(db.pool(), &state, "mb_custom_b").await;
    let carol = signed(db.pool(), &state, "mb_custom_c").await;
    let room = public_room(&state, &alice).await;

    let uri = format!("/v3/rooms/{}/join", path_of(&room));
    let body = json!({"foo": "bar", "membership": "ban", "reason": "because"}).to_string();
    let (status, answer) = post_raw(&state, &uri, &bob.bearer, &body).await;
    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    let content = member_content(&state, &room, &bob.user_id).await;
    assert_eq!(content["foo"], "bar", "the custom key: {content}");
    assert_eq!(content["membership"], "join", "never overridden: {content}");
    assert_eq!(content["reason"], "because", "reason: {content}");
    assert!(
        content["displayname"].is_string(),
        "the profile's name stays: {content}"
    );

    let by_id = format!("/v3/join/{}", path_of(&room));
    let named_body = json!({"foo": "baz", "displayname": "Chosen"}).to_string();
    let (named_status, named_answer) = post_raw(&state, &by_id, &carol.bearer, &named_body).await;
    assert_eq!(
        named_status,
        StatusCode::OK,
        "join by ID answers: {named_answer}"
    );
    let named = member_content(&state, &room, &carol.user_id).await;
    assert_eq!(named["foo"], "baz", "the custom key: {named}");
    assert_eq!(
        named["displayname"], "Chosen",
        "the body's name wins: {named}"
    );
}

#[tokio::test]
async fn leave_with_no_body_leaves_and_a_bad_body_does_not() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_leave_a").await;
    let bob = signed(db.pool(), &state, "mb_leave_b").await;
    let room = public_room(&state, &alice).await;
    let join = format!("/v3/rooms/{}/join", path_of(&room));
    let leave = format!("/v3/rooms/{}/leave", path_of(&room));
    let _joined = post_raw(&state, &join, &bob.bearer, "").await;

    let (bad, bad_answer) = post_raw(&state, &leave, &bob.bearer, "nope").await;
    assert_eq!(bad, StatusCode::BAD_REQUEST, "not JSON: {bad_answer}");
    assert_eq!(bad_answer["errcode"], "M_NOT_JSON", "errcode");

    let (status, answer) = post_raw(&state, &leave, &bob.bearer, "").await;
    assert_eq!(status, StatusCode::OK, "leave answers: {answer}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("leave"),
        "bob left"
    );
}

#[tokio::test]
async fn forget_with_no_body_forgets_a_left_room_and_refuses_a_joined_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_forget_a").await;
    let bob = signed(db.pool(), &state, "mb_forget_b").await;
    let room = public_room(&state, &alice).await;
    let join = format!("/v3/rooms/{}/join", path_of(&room));
    let leave = format!("/v3/rooms/{}/leave", path_of(&room));
    let hide = format!("/v3/rooms/{}/forget", path_of(&room));
    let _joined = post_raw(&state, &join, &bob.bearer, "").await;

    let (status, answer) = post_raw(&state, &hide, &bob.bearer, "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "joined: {answer}");
    assert_eq!(answer["errcode"], "M_UNKNOWN", "errcode");
    assert_eq!(
        answer["error"],
        json!(format!("User {} is in room {room}", bob.user_id)),
        "Synapse's message"
    );

    let _left = post_raw(&state, &leave, &bob.bearer, "").await;
    let (done, done_answer) = post_raw(&state, &hide, &bob.bearer, "").await;
    assert_eq!(done, StatusCode::OK, "left: {done_answer}");
    assert_eq!(done_answer, json!({}), "an empty object");
}
