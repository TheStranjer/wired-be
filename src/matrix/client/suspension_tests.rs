//! Tests of what a suspended or locked account may do, through the whole client router.

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::test_accounts::{Signed, call, quiet_state, send_to, user};
use crate::{matrix::media, models::user::set_activation, state::AppState};

/// The `error` of every `M_USER_SUSPENDED` answer.
const SUSPENDED_ERROR: &str = "You cannot perform this action while suspended.";

/// A public room `who` made; returns its ID.
async fn public_room(state: &AppState, who: &Signed) -> String {
    let body = json!({"preset": "public_chat"});
    let (status, answer) = call(state, "POST", "/v3/createRoom", &who.bearer, &body).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"].as_str().expect("a room_id").to_owned()
}

/// Sends the message `body` as `who` with the transaction `txn`; returns its event ID.
async fn message(
    state: &AppState,
    who: &Signed,
    room_id: &str,
    (txn, body): (&str, &str),
) -> String {
    let path = format!("/v3/rooms/{room_id}/send/m.room.message/{txn}");
    let content = json!({"msgtype": "m.text", "body": body});
    let (status, answer) = call(state, "PUT", &path, &who.bearer, &content).await;
    assert_eq!(status, StatusCode::OK, "send answers: {answer}");
    answer["event_id"].as_str().expect("an event_id").to_owned()
}

/// Two users in one public room, with an event each, and the second one suspended.
struct Scene {
    /// The test state.
    state: AppState,
    /// A user in good standing.
    alice: Signed,
    /// The user who is suspended.
    bob: Signed,
    /// The room both are in.
    room_id: String,
    /// An event of alice's.
    alice_event: String,
    /// An event of bob's.
    bob_event: String,
}

/// Builds a [`Scene`] named after `tag`, with bob already suspended.
async fn scene(pool: &PgPool, tag: &str) -> Scene {
    let state = quiet_state(pool);
    let alice = user(pool, &state, &format!("{tag}_alice")).await;
    let bob = user(pool, &state, &format!("{tag}_bob")).await;
    let room_id = public_room(&state, &alice).await;
    let join = format!("/v3/rooms/{room_id}/join");
    let (status, answer) = call(&state, "POST", &join, &bob.bearer, &json!({})).await;
    assert_eq!(status, StatusCode::OK, "bob joins: {answer}");
    let alice_event = message(&state, &alice, &room_id, ("a1", "hello")).await;
    let bob_event = message(&state, &bob, &room_id, ("b1", "hi")).await;
    set_activation(pool, bob.user.id, false)
        .await
        .expect("suspend bob");
    Scene {
        state,
        alice,
        bob,
        room_id,
        alice_event,
        bob_event,
    }
}

/// Asserts `result` is the 403 `M_USER_SUSPENDED` answer.
fn assert_suspended(what: &str, result: &(StatusCode, Value)) {
    assert_eq!(result.0, StatusCode::FORBIDDEN, "{what}: {}", result.1);
    assert_eq!(
        result.1,
        json!({"errcode": "M_USER_SUSPENDED", "error": SUSPENDED_ERROR}),
        "{what}: the body"
    );
}

/// A suspended account still signs in as a suspended caller.
#[tokio::test]
async fn a_suspended_account_still_authenticates() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool(), "susp_auth").await;

    let (status, body) = call(
        &scene.state,
        "GET",
        "/v3/account/whoami",
        &scene.bob.bearer,
        &json!({}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user_id"], scene.bob.user_id, "bob");
}

/// A request the spec forbids to a suspended user: method, name, path and body.
type Case = (&'static str, &'static str, String, Value);

/// Every request of bob's the spec forbids, with `other` a public room he is not in.
fn forbidden_cases(scene: &Scene, other: &str) -> Vec<Case> {
    let mut cases = room_cases(scene);
    cases.extend(account_cases(scene, other));
    cases
}

/// The forbidden requests that act inside bob's own room.
fn room_cases(scene: &Scene) -> Vec<Case> {
    let room = &scene.room_id;
    let alice = &scene.alice.user_id;
    vec![
        (
            "PUT",
            "send",
            format!("/v3/rooms/{room}/send/m.room.message/b2"),
            json!({"msgtype": "m.text", "body": "x"}),
        ),
        (
            "PUT",
            "redact another's event",
            format!("/v3/rooms/{room}/redact/{}/r1", scene.alice_event),
            json!({}),
        ),
        (
            "PUT",
            "state change",
            format!("/v3/rooms/{room}/state/m.room.topic"),
            json!({"topic": "x"}),
        ),
        (
            "POST",
            "invite",
            format!("/v3/rooms/{room}/invite"),
            json!({"user_id": alice}),
        ),
        (
            "POST",
            "kick",
            format!("/v3/rooms/{room}/kick"),
            json!({"user_id": alice}),
        ),
        (
            "POST",
            "ban",
            format!("/v3/rooms/{room}/ban"),
            json!({"user_id": alice}),
        ),
        (
            "POST",
            "unban",
            format!("/v3/rooms/{room}/unban"),
            json!({"user_id": alice}),
        ),
    ]
}

/// The forbidden joins, room creation, profile and alias requests.
fn account_cases(scene: &Scene, other: &str) -> Vec<Case> {
    let room = &scene.room_id;
    let me = &scene.bob.user_id;
    vec![
        (
            "POST",
            "join by room ID",
            format!("/v3/rooms/{other}/join"),
            json!({}),
        ),
        (
            "POST",
            "join by ID or alias",
            format!("/v3/join/{other}"),
            json!({}),
        ),
        (
            "POST",
            "create a room",
            "/v3/createRoom".to_owned(),
            json!({}),
        ),
        (
            "POST",
            "upgrade a room",
            format!("/v3/rooms/{room}/upgrade"),
            json!({"new_version": "11"}),
        ),
        (
            "PUT",
            "set the display name",
            format!("/v3/profile/{me}/displayname"),
            json!({"displayname": "Bob"}),
        ),
        (
            "PUT",
            "set the avatar",
            format!("/v3/profile/{me}/avatar_url"),
            json!({"avatar_url": "mxc://example.org/abc"}),
        ),
        (
            "PUT",
            "create an alias",
            "/v3/directory/room/%23susp_deny:example.org".to_owned(),
            json!({"room_id": room}),
        ),
    ]
}

/// The endpoints the spec forbids to a suspended user answer 403 `M_USER_SUSPENDED`.
#[tokio::test]
async fn a_suspended_user_is_refused_the_forbidden_actions() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool(), "susp_deny").await;
    let other = public_room(&scene.state, &scene.alice).await;

    for (method, what, path, body) in &forbidden_cases(&scene, &other) {
        let result = call(&scene.state, method, path, &scene.bob.bearer, body).await;
        assert_suspended(what, &result);
    }
}

/// A suspended user may not upload media.
#[tokio::test]
async fn a_suspended_user_cannot_upload() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool(), "susp_upload").await;
    let app = media::router(&scene.state).with_state(scene.state.clone());

    let result = send_to(
        app,
        ("POST", "/v3/upload"),
        &scene.bob.bearer,
        &json!({"not": "a file"}),
    )
    .await;

    assert_suspended("upload", &result);
}

/// A suspended user keeps reading: sync, messages and the rooms they are in.
#[tokio::test]
async fn a_suspended_user_can_read_and_sync() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool(), "susp_read").await;

    let (status, body) = call(
        &scene.state,
        "GET",
        "/v3/sync?timeout=0",
        &scene.bob.bearer,
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync: {body}");
    assert!(
        body["rooms"]["join"][&scene.room_id].is_object(),
        "the room is in the sync: {body}"
    );

    let (rooms_status, rooms_body) = call(
        &scene.state,
        "GET",
        "/v3/joined_rooms",
        &scene.bob.bearer,
        &json!({}),
    )
    .await;
    assert_eq!(rooms_status, StatusCode::OK, "joined_rooms: {rooms_body}");
    assert_eq!(
        rooms_body["joined_rooms"],
        json!([scene.room_id]),
        "the room"
    );
}

/// A suspended user may redact their own event, and then leave.
#[tokio::test]
async fn a_suspended_user_can_redact_their_own_event_and_leave() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool(), "susp_own").await;
    let room = &scene.room_id;

    let redact = format!("/v3/rooms/{room}/redact/{}/r1", scene.bob_event);
    let (redact_status, redact_body) =
        call(&scene.state, "PUT", &redact, &scene.bob.bearer, &json!({})).await;
    assert_eq!(
        redact_status,
        StatusCode::OK,
        "redacting their own event: {redact_body}"
    );
    assert!(
        redact_body["event_id"].is_string(),
        "the redaction's ID: {redact_body}"
    );

    let leave = format!("/v3/rooms/{room}/leave");
    let (leave_status, leave_body) =
        call(&scene.state, "POST", &leave, &scene.bob.bearer, &json!({})).await;
    assert_eq!(leave_status, StatusCode::OK, "leaving: {leave_body}");
    let forget = format!("/v3/rooms/{room}/forget");
    let (forget_status, forget_body) =
        call(&scene.state, "POST", &forget, &scene.bob.bearer, &json!({})).await;
    assert_eq!(forget_status, StatusCode::OK, "forgetting: {forget_body}");
}

/// A suspended user may reject an invite.
#[tokio::test]
async fn a_suspended_user_can_reject_an_invite() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "susp_inv_alice").await;
    let bob = user(db.pool(), &state, "susp_inv_bob").await;
    let room = public_room(&state, &alice).await;
    let invite = format!("/v3/rooms/{room}/invite");
    let (invite_status, invite_body) = call(
        &state,
        "POST",
        &invite,
        &alice.bearer,
        &json!({"user_id": bob.user_id}),
    )
    .await;
    assert_eq!(
        invite_status,
        StatusCode::OK,
        "alice invites bob: {invite_body}"
    );
    set_activation(db.pool(), bob.user.id, false)
        .await
        .expect("suspend bob");

    let leave = format!("/v3/rooms/{room}/leave");
    let (status, body) = call(&state, "POST", &leave, &bob.bearer, &json!({})).await;

    assert_eq!(status, StatusCode::OK, "rejecting the invite: {body}");
}

/// A user in good standing is not affected by another's suspension.
#[tokio::test]
async fn a_user_in_good_standing_still_sends() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool(), "susp_ok").await;

    let sent = message(&scene.state, &scene.alice, &scene.room_id, ("a2", "again")).await;

    assert!(sent.starts_with('$'), "an event ID: {sent}");
}

/// A suspended user may log out.
#[tokio::test]
async fn a_suspended_user_can_log_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool(), "susp_out").await;

    let (status, body) = call(
        &scene.state,
        "POST",
        "/v3/logout",
        &scene.bob.bearer,
        &json!({}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
}

/// An account an admin disabled is locked: 401 `M_USER_LOCKED` with `soft_logout`.
#[tokio::test]
async fn a_locked_user_is_refused_everywhere_but_logout() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let bob = user(db.pool(), &state, "locked_bob").await;
    sqlx::query("UPDATE users SET disabled_at = now() WHERE id = $1")
        .bind(bob.user.id)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("lock bob");

    for (method, path) in [
        ("GET", "/v3/sync?timeout=0"),
        ("GET", "/v3/account/whoami"),
        ("POST", "/v3/createRoom"),
        ("GET", "/v3/joined_rooms"),
    ] {
        let (status, body) = call(&state, method, path, &bob.bearer, &json!({})).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
        assert_eq!(
            body,
            json!({
                "errcode": "M_USER_LOCKED",
                "error": "This account has been locked",
                "soft_logout": true,
            }),
            "{path}: the body"
        );
    }

    let (out_status, out_body) = call(&state, "POST", "/v3/logout", &bob.bearer, &json!({})).await;
    assert_eq!(out_status, StatusCode::OK, "logout: {out_body}");
    assert_eq!(out_body, json!({}), "logout's body");
    let (gone_status, gone_body) =
        call(&state, "GET", "/v3/account/whoami", &bob.bearer, &json!({})).await;
    assert_eq!(
        gone_status,
        StatusCode::UNAUTHORIZED,
        "the token is gone: {gone_body}"
    );
    assert_eq!(
        gone_body["errcode"], "M_UNKNOWN_TOKEN",
        "revoked by the logout"
    );
}

/// A locked user may also log out of every session.
#[tokio::test]
async fn a_locked_user_can_log_out_everywhere() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let bob = user(db.pool(), &state, "locked_all").await;
    sqlx::query("UPDATE users SET disabled_at = now() WHERE id = $1")
        .bind(bob.user.id)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("lock bob");

    let (status, body) = call(&state, "POST", "/v3/logout/all", &bob.bearer, &json!({})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
}
