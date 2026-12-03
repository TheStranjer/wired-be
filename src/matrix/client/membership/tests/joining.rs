//! Tests of join, leave, forget and `joined_rooms`, through the whole client router.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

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

use super::{Signed, membership, quiet_state, signed};
use crate::{
    config::{Config, Toggle},
    matrix::{
        client::router,
        events::{
            builder::{BuildRequest, build_event, room_version_of},
            check::Verdict,
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        media::test_rig::with_matrix,
        rate_limit::MATRIX_JOIN,
    },
    models::matrix_room_state,
    rate_limit::{RateLimit, RateLimiter},
    state::AppState,
};

/// Sends one request to the client router as `bearer`, reporting status and JSON body.
pub(super) async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    bearer: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let response = router(state)
        .with_state(state.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(CONTENT_TYPE, "application/json")
                .header(AUTHORIZATION, bearer)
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

/// `uri` for a room ID: its `!` and `:` percent-encoded.
pub(super) fn path_of(room_id: &str) -> String {
    room_id.replace('!', "%21").replace(':', "%3A")
}

/// A room made by `who` with `body`, as `createRoom` takes it.
pub(super) async fn make_room(state: &AppState, who: &Signed, body: &Value) -> String {
    let (status, answer) = call(state, "POST", "/v3/createRoom", &who.bearer, body).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"]
        .as_str()
        .expect("the answer has a room_id")
        .to_owned()
}

/// A public room made by `who`.
pub(super) async fn public_room(state: &AppState, who: &Signed) -> String {
    make_room(state, who, &json!({"preset": "public_chat"})).await
}

/// Sends `verb` (`join`, `leave` or `forget`) for the room as `who`.
pub(super) async fn room_action(
    state: &AppState,
    verb: &str,
    room_id: &str,
    who: &Signed,
) -> (StatusCode, Value) {
    let uri = format!("/v3/rooms/{}/{verb}", path_of(room_id));
    call(state, "POST", &uri, &who.bearer, &json!({})).await
}

/// How many member events of `user_id` the room holds.
async fn member_events(state: &AppState, room_id: &str, user_id: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM matrix_events
          WHERE room_id = $1 AND \"type\" = 'm.room.member' AND state_key = $2",
    )
    .bind(room_id)
    .bind(user_id)
    .fetch_one(&state.db)
    .await
    .expect("the events count")
}

/// The IDs `GET /joined_rooms` answers for `who`.
async fn joined_rooms(state: &AppState, who: &Signed) -> Vec<String> {
    let (status, answer) = call(state, "GET", "/v3/joined_rooms", &who.bearer, &json!({})).await;
    assert_eq!(status, StatusCode::OK, "joined_rooms answers: {answer}");
    let mut rooms: Vec<String> = answer["joined_rooms"]
        .as_array()
        .expect("a list")
        .iter()
        .map(|room| room.as_str().expect("a room ID").to_owned())
        .collect();
    rooms.sort();
    rooms
}

/// Bans `target` from the room, as `sender`, straight through the pipeline.
async fn ban(state: &AppState, room_id: &str, sender: &str, target: &str) {
    let version = room_version_of(&state.db, room_id)
        .await
        .expect("the version");
    let pdu = build_event(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id,
            sender,
            event_type: "m.room.member",
            state_key: Some(target),
            content: &json!({"membership": "ban"}),
            redacts: None,
        },
    )
    .await
    .expect("the ban builds");
    let outcome = persist_event(state, version, &pdu, PersistOptions::default())
        .await
        .expect("the ban persists");
    assert!(
        matches!(
            outcome,
            PersistOutcome::Persisted {
                verdict: Verdict::Accepted,
                ..
            }
        ),
        "the ban is accepted: {outcome:?}"
    );
}

#[tokio::test]
async fn joining_a_public_room_adds_the_caller() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_pub_a").await;
    let bob = signed(db.pool(), &state, "mj_pub_b").await;
    let room = public_room(&state, &alice).await;

    let (status, answer) = room_action(&state, "join", &room, &bob).await;

    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    assert_eq!(answer, json!({"room_id": room}), "the room ID");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is joined"
    );
    let row = matrix_room_state::membership_of(&state.db, &room, &bob.user_id)
        .await
        .expect("reads")
        .expect("a row");
    assert_eq!(
        row.display_name.as_deref(),
        Some("mj_pub_b"),
        "the display name is in the event"
    );
    assert_eq!(joined_rooms(&state, &bob).await, [room], "joined_rooms");
}

#[tokio::test]
async fn a_join_with_a_huge_integer_is_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_big_a").await;
    let bob = signed(db.pool(), &state, "mj_big_b").await;
    let room = public_room(&state, &alice).await;
    let uri = format!("/v3/rooms/{}/join", path_of(&room));
    let body = json!({"org.example.n": 9_007_199_254_740_992_i64});

    let (status, answer) = call(&state, "POST", &uri, &bob.bearer, &body).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "400: {answer}");
    assert_eq!(answer["errcode"], "M_BAD_JSON", "errcode");
    assert_eq!(
        member_events(&state, &room, &bob.user_id).await,
        0,
        "nothing was sent"
    );
}

#[tokio::test]
async fn joining_by_id_or_alias_route_takes_a_room_id_and_via() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_via_a").await;
    let bob = signed(db.pool(), &state, "mj_via_b").await;
    let room = public_room(&state, &alice).await;

    let uri = format!(
        "/v3/join/{}?via=other.test&server_name=more.test",
        path_of(&room)
    );
    let (status, answer) = call(&state, "POST", &uri, &bob.bearer, &json!({"reason": "hi"})).await;

    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    assert_eq!(answer["room_id"], room, "the room ID");
    let event =
        matrix_room_state::current_state_event(&state.db, &room, "m.room.member", &bob.user_id)
            .await
            .expect("reads")
            .expect("the member event");
    assert_eq!(event.json["content"]["reason"], "hi", "the reason is kept");
}

#[tokio::test]
async fn an_invite_only_room_refuses_an_uninvited_join() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_priv_a").await;
    let bob = signed(db.pool(), &state, "mj_priv_b").await;
    let room = make_room(&state, &alice, &json!({})).await;

    let (status, answer) = room_action(&state, "join", &room, &bob).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "join answers: {answer}");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "errcode");
    assert!(
        !answer["error"].as_str().unwrap_or_default().is_empty(),
        "the reason is given: {answer}"
    );
    assert!(
        !matrix_room_state::is_joined(&state.db, &room, &bob.user_id)
            .await
            .expect("reads"),
        "bob is not joined"
    );
}

#[tokio::test]
async fn an_invited_user_can_join_an_invite_only_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_inv_a").await;
    let bob = signed(db.pool(), &state, "mj_inv_b").await;
    let room = make_room(&state, &alice, &json!({"invite": [bob.user_id]})).await;
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("invite"),
        "bob is invited"
    );

    let (status, answer) = room_action(&state, "join", &room, &bob).await;

    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is joined"
    );
}

#[tokio::test]
async fn a_banned_user_cannot_join_even_a_public_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_ban_a").await;
    let bob = signed(db.pool(), &state, "mj_ban_b").await;
    let room = public_room(&state, &alice).await;
    ban(&state, &room, &alice.user_id, &bob.user_id).await;

    let (status, answer) = room_action(&state, "join", &room, &bob).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "join answers: {answer}");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "errcode");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("ban"),
        "bob stays banned"
    );
    let (left, _) = room_action(&state, "leave", &room, &bob).await;
    assert_eq!(left, StatusCode::FORBIDDEN, "a banned user cannot leave");
}

#[tokio::test]
async fn joining_by_a_local_alias_joins_the_room_it_names() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_alias_a").await;
    let bob = signed(db.pool(), &state, "mj_alias_b").await;
    let room = make_room(
        &state,
        &alice,
        &json!({"preset": "public_chat", "room_alias_name": "mjaliasroom"}),
    )
    .await;
    let alias = format!("%23mjaliasroom%3A{}", state.config.matrix.server_name);

    let (status, answer) = call(
        &state,
        "POST",
        &format!("/v3/join/{alias}"),
        &bob.bearer,
        &json!({}),
    )
    .await;
    let (missing, missing_answer) = call(
        &state,
        "POST",
        &format!("/v3/join/%23nobody%3A{}", state.config.matrix.server_name),
        &bob.bearer,
        &json!({}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "alias join answers: {answer}");
    assert_eq!(answer, json!({"room_id": room}), "the room the alias names");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is joined"
    );
    assert_eq!(
        missing,
        StatusCode::NOT_FOUND,
        "unknown alias: {missing_answer}"
    );
    assert_eq!(
        missing_answer["errcode"], "M_NOT_FOUND",
        "unknown alias errcode"
    );
}

#[tokio::test]
async fn an_unknown_room_and_an_alias_are_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let bob = signed(db.pool(), &state, "mj_unknown").await;

    let (status, answer) = room_action(&state, "join", "!nowhere:remote.test", &bob).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown room: {answer}");
    assert_eq!(answer["errcode"], "M_NOT_FOUND", "errcode");

    let (alias_status, alias_answer) = call(
        &state,
        "POST",
        "/v3/join/%23room%3Aremote.test?via=remote.test",
        &bob.bearer,
        &json!({}),
    )
    .await;
    assert_eq!(alias_status, StatusCode::NOT_FOUND, "alias: {alias_answer}");
    assert_eq!(alias_answer["errcode"], "M_NOT_FOUND", "alias errcode");

    let (bad_status, bad_answer) =
        call(&state, "POST", "/v3/join/nonsense", &bob.bearer, &json!({})).await;
    assert_eq!(bad_status, StatusCode::BAD_REQUEST, "neither: {bad_answer}");
    assert_eq!(bad_answer["errcode"], "M_INVALID_PARAM", "bad errcode");
}

#[tokio::test]
async fn leaving_sends_a_leave_with_the_reason() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_leave_a").await;
    let bob = signed(db.pool(), &state, "mj_leave_b").await;
    let room = public_room(&state, &alice).await;
    let _joined = room_action(&state, "join", &room, &bob).await;

    let uri = format!("/v3/rooms/{}/leave", path_of(&room));
    let (status, answer) = call(&state, "POST", &uri, &bob.bearer, &json!({"reason": "bye"})).await;

    assert_eq!(status, StatusCode::OK, "leave answers: {answer}");
    assert_eq!(answer, json!({}), "an empty object");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("leave"),
        "bob has left"
    );
    let event =
        matrix_room_state::current_state_event(&state.db, &room, "m.room.member", &bob.user_id)
            .await
            .expect("reads")
            .expect("the member event");
    assert_eq!(event.json["content"]["reason"], "bye", "the reason");
    assert!(
        joined_rooms(&state, &bob).await.is_empty(),
        "no joined rooms"
    );

    let events = member_events(&state, &room, &bob.user_id).await;
    let (again, _) = room_action(&state, "leave", &room, &bob).await;
    assert_eq!(again, StatusCode::OK, "leaving twice is fine");
    assert_eq!(
        member_events(&state, &room, &bob.user_id).await,
        events,
        "no new event"
    );
    let stranger = signed(db.pool(), &state, "mj_leave_c").await;
    let (unknown, unknown_answer) = room_action(&state, "leave", &room, &stranger).await;
    assert_eq!(
        unknown,
        StatusCode::NOT_FOUND,
        "no record: {unknown_answer}"
    );
}

#[tokio::test]
async fn leaving_rejects_an_invite() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_rej_a").await;
    let bob = signed(db.pool(), &state, "mj_rej_b").await;
    let room = make_room(&state, &alice, &json!({"invite": [bob.user_id]})).await;

    let (status, answer) = room_action(&state, "leave", &room, &bob).await;

    assert_eq!(status, StatusCode::OK, "leave answers: {answer}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("leave"),
        "the invite is rejected"
    );
    let (retry, _) = room_action(&state, "join", &room, &bob).await;
    assert_eq!(retry, StatusCode::FORBIDDEN, "the invite is gone");
}

#[tokio::test]
async fn forgetting_needs_a_left_room_and_hides_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_forget_a").await;
    let bob = signed(db.pool(), &state, "mj_forget_b").await;
    let room = public_room(&state, &alice).await;
    let _joined = room_action(&state, "join", &room, &bob).await;

    let (status, answer) = room_action(&state, "forget", &room, &bob).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "joined: {answer}");
    assert_eq!(answer["errcode"], "M_UNKNOWN", "errcode");
    assert_eq!(
        answer["error"],
        json!(format!("User {} is in room {room}", bob.user_id)),
        "Synapse's message"
    );

    let _left = room_action(&state, "leave", &room, &bob).await;
    let listed = matrix_room_state::rooms_for_user(&state.db, &bob.user_id, "leave")
        .await
        .expect("reads");
    assert_eq!(
        listed,
        std::slice::from_ref(&room),
        "the left room is listed"
    );

    let (forgot, forgot_answer) = room_action(&state, "forget", &room, &bob).await;
    assert_eq!(forgot, StatusCode::OK, "left: {forgot_answer}");
    assert_eq!(forgot_answer, json!({}), "an empty object");
    let after = matrix_room_state::rooms_for_user(&state.db, &bob.user_id, "leave")
        .await
        .expect("reads");
    assert!(after.is_empty(), "the forgotten room is hidden: {after:?}");
    let (again, _) = room_action(&state, "forget", &room, &bob).await;
    assert_eq!(again, StatusCode::OK, "forgetting twice is fine");

    let (rejoined, _) = room_action(&state, "join", &room, &bob).await;
    assert_eq!(rejoined, StatusCode::OK, "bob can join again");
    let row = matrix_room_state::membership_of(&state.db, &room, &bob.user_id)
        .await
        .expect("reads")
        .expect("a row");
    assert!(!row.forgotten, "a new member event clears the flag");
    assert_eq!(joined_rooms(&state, &bob).await, [room], "joined again");
}

#[tokio::test]
async fn forgetting_an_unknown_room_or_an_invite_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_fnf_a").await;
    let bob = signed(db.pool(), &state, "mj_fnf_b").await;
    let room = make_room(&state, &alice, &json!({"invite": [bob.user_id]})).await;

    let (status, answer) = room_action(&state, "forget", &room, &bob).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "invited: {answer}");

    let (missing, missing_answer) = room_action(&state, "forget", "!nowhere:home.test", &bob).await;
    assert_eq!(missing, StatusCode::NOT_FOUND, "unknown: {missing_answer}");
    assert_eq!(missing_answer["errcode"], "M_NOT_FOUND", "errcode");
}

#[tokio::test]
async fn joined_rooms_lists_only_joined_rooms() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_list_a").await;
    let bob = signed(db.pool(), &state, "mj_list_b").await;
    let first = public_room(&state, &alice).await;
    let second = public_room(&state, &alice).await;
    let invited = make_room(&state, &alice, &json!({"invite": [bob.user_id]})).await;
    let _joined_first = room_action(&state, "join", &first, &bob).await;
    let _joined_second = room_action(&state, "join", &second, &bob).await;
    let _left = room_action(&state, "leave", &second, &bob).await;

    let mut expected = vec![first.clone()];
    assert_eq!(joined_rooms(&state, &bob).await, expected, "bob");
    expected = vec![first, second, invited];
    expected.sort();
    assert_eq!(joined_rooms(&state, &alice).await, expected, "alice");
}

#[tokio::test]
async fn joining_again_is_a_no_op_until_the_profile_changes() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mj_same_a").await;
    let bob = signed(db.pool(), &state, "mj_same_b").await;
    let room = public_room(&state, &alice).await;
    let _joined = room_action(&state, "join", &room, &bob).await;
    let events = member_events(&state, &room, &bob.user_id).await;

    let (status, answer) = room_action(&state, "join", &room, &bob).await;

    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    assert_eq!(answer, json!({"room_id": room}), "the room ID");
    assert_eq!(
        member_events(&state, &room, &bob.user_id).await,
        events,
        "no new event"
    );

    let _renamed = sqlx::query("UPDATE users SET name = 'Bobby' WHERE nickname = $1")
        .bind("mj_same_b")
        .execute(&state.db)
        .await
        .expect("the name changes");
    let (renamed, renamed_answer) = room_action(&state, "join", &room, &bob).await;
    assert_eq!(renamed, StatusCode::OK, "join answers: {renamed_answer}");
    assert_eq!(
        member_events(&state, &room, &bob.user_id).await,
        events + 1,
        "a new event carries the new profile"
    );
    let row = matrix_room_state::membership_of(&state.db, &room, &bob.user_id)
        .await
        .expect("reads")
        .expect("a row");
    assert_eq!(row.display_name.as_deref(), Some("Bobby"), "the new name");
}

#[tokio::test]
async fn joining_is_rate_limited_per_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.rate_limit.enabled = Toggle::new(true);
    config.rate_limit.limits = BTreeMap::from([(
        MATRIX_JOIN.to_owned(),
        RateLimit {
            max: 1,
            window: Duration::from_secs(60),
        },
    )]);
    let state = with_matrix(
        AppState {
            rate_limiter: Arc::new(RateLimiter::from_config(&config)),
            ..AppState::for_tests(db.pool().clone(), config)
        },
        db.pool(),
    );
    let alice = signed(db.pool(), &state, "mj_rate_a").await;
    let bob = signed(db.pool(), &state, "mj_rate_b").await;
    let room = "!nowhere:remote.test";

    let first = room_action(&state, "join", room, &alice).await;
    assert_eq!(first.0, StatusCode::NOT_FOUND, "the first join is counted");
    let second = room_action(&state, "join", room, &alice).await;
    assert_eq!(
        second.0,
        StatusCode::TOO_MANY_REQUESTS,
        "the second is over"
    );
    assert_eq!(second.1["errcode"], "M_LIMIT_EXCEEDED", "errcode");
    let other = room_action(&state, "join", room, &bob).await;
    assert_eq!(other.0, StatusCode::NOT_FOUND, "bob has his own window");
}
