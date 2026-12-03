//! Tests of `POST /v3/knock/{roomIdOrAlias}`, through the whole client router.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{
    Signed, assert_forbidden,
    joining::{call, make_room, path_of, public_room, room_action},
    member_content, membership, quiet_state, signed,
};
use crate::{
    matrix::client::membership::leave::current_remote_knock,
    models::{
        matrix_event::{self, NewMatrixEvent},
        matrix_knock_room_state::{self, RemoteKnock},
        matrix_room_state::{StateChange, apply_current_state_delta, membership_of},
    },
    state::AppState,
};

/// A room of `owner` whose join rule is `content`, which is `{"join_rule": ...}`.
async fn room_with_rule(state: &AppState, owner: &Signed, content: &Value) -> String {
    make_room(
        state,
        owner,
        &json!({
            "preset": "private_chat",
            "initial_state": [{
                "type": "m.room.join_rules",
                "state_key": "",
                "content": content,
            }],
        }),
    )
    .await
}

/// A room of `owner` that takes knocks.
async fn knock_room(state: &AppState, owner: &Signed) -> String {
    room_with_rule(state, owner, &json!({"join_rule": "knock"})).await
}

/// `POST /v3/knock/{target}` as `who`, with `body`.
async fn knock_with(
    state: &AppState,
    who: &Signed,
    target: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let uri = format!("/v3/knock/{}", path_of(target).replace('#', "%23"));
    call(state, "POST", &uri, &who.bearer, body).await
}

/// `POST /v3/knock/{room}` as `who`, with no body.
async fn knock(state: &AppState, who: &Signed, room: &str) -> (StatusCode, Value) {
    knock_with(state, who, room, &json!({})).await
}

#[tokio::test]
async fn a_user_knocks_on_a_room_that_takes_knocks() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_ok_a").await;
    let bob = signed(db.pool(), &state, "mk_ok_b").await;
    let room = knock_room(&state, &alice).await;

    let (status, answer) = knock_with(&state, &bob, &room, &json!({"reason": "let me in"})).await;

    assert_eq!(status, StatusCode::OK, "knock answers: {answer}");
    assert_eq!(answer, json!({"room_id": room}), "the room ID");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("knock"),
        "bob is knocking"
    );
    let content = member_content(&state, &room, &bob.user_id).await;
    assert_eq!(content["membership"], json!("knock"), "the membership");
    assert_eq!(content["reason"], json!("let me in"), "the reason");
    assert!(content["displayname"].is_string(), "the display name");
}

#[tokio::test]
async fn the_knock_is_an_event_of_the_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_ev_a").await;
    let bob = signed(db.pool(), &state, "mk_ev_b").await;
    let room = knock_room(&state, &alice).await;
    let _answer = knock(&state, &bob, &room).await;

    let row = membership_of(&state.db, &room, &bob.user_id)
        .await
        .expect("the membership reads")
        .expect("bob has a membership");
    let event = matrix_event::get(&state.db, &row.event_id)
        .await
        .expect("the event reads")
        .expect("the knock is stored");

    assert!(!event.outlier, "a knock on our own room is in the graph");
    assert_eq!(event.sender, bob.user_id, "bob sent it");
    assert_eq!(event.state_key.as_deref(), Some(bob.user_id.as_str()));
    assert_eq!(event.room_id, room, "in the room");
}

#[tokio::test]
async fn a_knock_on_a_restricted_knock_room_is_taken() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_kr_a").await;
    let bob = signed(db.pool(), &state, "mk_kr_b").await;
    let space = public_room(&state, &alice).await;
    let rule = json!({
        "join_rule": "knock_restricted",
        "allow": [{"type": "m.room_membership", "room_id": space}],
    });
    let room = room_with_rule(&state, &alice, &rule).await;

    let (status, answer) = knock(&state, &bob, &room).await;

    assert_eq!(status, StatusCode::OK, "knock answers: {answer}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("knock"),
        "bob is knocking"
    );
}

#[tokio::test]
async fn a_knock_on_a_room_that_does_not_take_knocks_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_no_a").await;
    let bob = signed(db.pool(), &state, "mk_no_b").await;
    let public = public_room(&state, &alice).await;
    let invite_only = make_room(&state, &alice, &json!({"preset": "private_chat"})).await;

    for room in [public, invite_only] {
        let refused = knock(&state, &bob, &room).await;
        assert_forbidden(&refused);
        assert_eq!(
            membership(&state, &room, &bob.user_id).await,
            None,
            "nothing was stored for bob"
        );
    }
}

#[tokio::test]
async fn banned_invited_and_joined_users_cannot_knock() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_st_a").await;
    let bob = signed(db.pool(), &state, "mk_st_b").await;
    let carol = signed(db.pool(), &state, "mk_st_c").await;
    let dave = signed(db.pool(), &state, "mk_st_d").await;
    let room = room_with_rule(&state, &alice, &json!({"join_rule": "knock"})).await;
    for (target, action) in [(&bob, "ban"), (&carol, "invite")] {
        let uri = format!("/v3/rooms/{}/{action}", path_of(&room));
        let (status, answer) = call(
            &state,
            "POST",
            &uri,
            &alice.bearer,
            &json!({"user_id": target.user_id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{action} answers: {answer}");
    }
    let invited_to_join = knock_room(&state, &alice).await;
    let _invite = call(
        &state,
        "POST",
        &format!("/v3/rooms/{}/invite", path_of(&invited_to_join)),
        &alice.bearer,
        &json!({"user_id": dave.user_id}),
    )
    .await;
    let (joined, _) = room_action(&state, "join", &invited_to_join, &dave).await;
    assert_eq!(joined, StatusCode::OK, "dave joins on his invite");

    assert_forbidden(&knock(&state, &bob, &room).await);
    assert_forbidden(&knock(&state, &carol, &room).await);
    assert_forbidden(&knock(&state, &dave, &invited_to_join).await);
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("ban"),
        "bob is still banned"
    );
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("invite"),
        "carol is still invited"
    );
    assert_eq!(
        membership(&state, &invited_to_join, &dave.user_id)
            .await
            .as_deref(),
        Some("join"),
        "dave is still joined"
    );
}

#[tokio::test]
async fn a_room_can_be_knocked_on_by_its_alias() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_al_a").await;
    let bob = signed(db.pool(), &state, "mk_al_b").await;
    let room = make_room(
        &state,
        &alice,
        &json!({
            "preset": "private_chat",
            "room_alias_name": "mk_knockable",
            "initial_state": [{
                "type": "m.room.join_rules",
                "state_key": "",
                "content": {"join_rule": "knock"},
            }],
        }),
    )
    .await;
    let alias = format!("#mk_knockable:{}", state.config.matrix.server_name);

    let (status, answer) = knock(&state, &bob, &alias).await;

    assert_eq!(status, StatusCode::OK, "knock answers: {answer}");
    assert_eq!(answer, json!({"room_id": room}), "the alias's room");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("knock"),
        "bob is knocking"
    );
}

#[tokio::test]
async fn bad_targets_and_bodies_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_bad_a").await;
    let bob = signed(db.pool(), &state, "mk_bad_b").await;
    let room = knock_room(&state, &alice).await;

    let unknown_alias = format!("#nobody_has_this:{}", state.config.matrix.server_name);
    let (alias_status, alias_answer) = knock(&state, &bob, &unknown_alias).await;
    assert_eq!(
        alias_status,
        StatusCode::NOT_FOUND,
        "unknown alias: {alias_answer}"
    );
    assert_eq!(alias_answer["errcode"], "M_NOT_FOUND");

    let (target_status, target_answer) = knock(&state, &bob, "not-a-room").await;
    assert_eq!(
        target_status,
        StatusCode::BAD_REQUEST,
        "no room or alias: {target_answer}"
    );
    assert_eq!(target_answer["errcode"], "M_INVALID_PARAM");

    let (reason_status, reason_answer) =
        knock_with(&state, &bob, &room, &json!({"reason": 5})).await;
    assert_eq!(
        reason_status,
        StatusCode::BAD_REQUEST,
        "reason of a number: {reason_answer}"
    );
    assert_eq!(reason_answer["errcode"], "M_BAD_JSON");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await,
        None,
        "nothing was stored"
    );
}

#[tokio::test]
async fn a_knock_is_rescinded_by_leaving() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_rs_a").await;
    let bob = signed(db.pool(), &state, "mk_rs_b").await;
    let room = knock_room(&state, &alice).await;
    let _knocked = knock(&state, &bob, &room).await;

    let (status, answer) = room_action(&state, "leave", &room, &bob).await;

    assert_eq!(status, StatusCode::OK, "leave answers: {answer}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("leave"),
        "the knock is rescinded"
    );
    let (again, again_answer) = knock(&state, &bob, &room).await;
    assert_eq!(again, StatusCode::OK, "bob may knock again: {again_answer}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("knock"),
        "knocking again"
    );
}

#[tokio::test]
async fn a_knock_is_accepted_by_an_invite_and_denied_by_a_kick() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_ad_a").await;
    let bob = signed(db.pool(), &state, "mk_ad_b").await;
    let carol = signed(db.pool(), &state, "mk_ad_c").await;
    let room = knock_room(&state, &alice).await;
    let _bob_knocked = knock(&state, &bob, &room).await;
    let _carol_knocked = knock(&state, &carol, &room).await;
    let invite_uri = format!("/v3/rooms/{}/invite", path_of(&room));
    let kick_uri = format!("/v3/rooms/{}/kick", path_of(&room));

    let (invited, answer) = call(
        &state,
        "POST",
        &invite_uri,
        &alice.bearer,
        &json!({"user_id": bob.user_id}),
    )
    .await;
    assert_eq!(invited, StatusCode::OK, "invite answers: {answer}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("invite"),
        "the knock is accepted"
    );
    let (joined, join_answer) = room_action(&state, "join", &room, &bob).await;
    assert_eq!(joined, StatusCode::OK, "bob joins: {join_answer}");

    let (kicked, kick_answer) = call(
        &state,
        "POST",
        &kick_uri,
        &alice.bearer,
        &json!({"user_id": carol.user_id, "reason": "no"}),
    )
    .await;
    assert_eq!(kicked, StatusCode::OK, "kick answers: {kick_answer}");
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("leave"),
        "the knock is denied"
    );
}

#[tokio::test]
async fn the_state_endpoint_knocks_for_the_caller_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_sp_a").await;
    let bob = signed(db.pool(), &state, "mk_sp_b").await;
    let room = knock_room(&state, &alice).await;
    let uri = |user: &str| {
        format!(
            "/v3/rooms/{}/state/m.room.member/{}",
            path_of(&room),
            path_of(user)
        )
    };

    let other = call(
        &state,
        "PUT",
        &uri(&bob.user_id),
        &alice.bearer,
        &json!({"membership": "knock"}),
    )
    .await;
    assert_forbidden(&other);
    assert_eq!(
        membership(&state, &room, &bob.user_id).await,
        None,
        "alice cannot knock for bob"
    );

    let (status, answer) = call(
        &state,
        "PUT",
        &uri(&bob.user_id),
        &bob.bearer,
        &json!({"membership": "knock", "reason": "hi"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "state PUT answers: {answer}");
    assert!(answer["event_id"].is_string(), "the event ID: {answer}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("knock"),
        "bob is knocking"
    );
    assert_eq!(
        member_content(&state, &room, &bob.user_id).await["reason"],
        json!("hi"),
        "the reason"
    );
}

#[tokio::test]
async fn the_state_endpoint_does_not_knock_on_rooms_this_server_is_not_in() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let bob = signed(db.pool(), &state, "mk_sr_b").await;
    let uri = format!(
        "/v3/rooms/{}/state/m.room.member/{}",
        path_of("!elsewhere:far.test"),
        path_of(&bob.user_id)
    );

    let refused = call(
        &state,
        "PUT",
        &uri,
        &bob.bearer,
        &json!({"membership": "knock"}),
    )
    .await;

    assert_forbidden(&refused);
}

/// Stores `event_id` as an outlier member event of `user_id` in `room`, and makes it their membership.
async fn store_member(state: &AppState, room: &str, user_id: &str, event_id: &str, kind: &str) {
    let body = json!({
        "type": "m.room.member",
        "room_id": room,
        "state_key": user_id,
        "sender": user_id,
        "origin_server_ts": 1_700_000_000_000_i64,
        "content": {"membership": kind},
    });
    let new = NewMatrixEvent {
        event_id,
        room_id: room,
        kind: "m.room.member",
        state_key: Some(user_id),
        sender: user_id,
        origin_server_ts: 1_700_000_000_000,
        depth: 1,
        topological_ordering: 1,
        json: &body,
        outlier: true,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut conn = state.db.acquire().await.expect("a connection");
    let _stored = matrix_event::insert(&mut conn, &new)
        .await
        .expect("the event inserts");
    let slot = StateChange {
        kind: "m.room.member",
        state_key: user_id,
        event_id: Some(event_id),
    };
    apply_current_state_delta(&mut conn, room, &[slot])
        .await
        .expect("the membership applies");
}

#[tokio::test]
async fn leaving_a_remote_knock_keeps_the_reason() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let bob = signed(db.pool(), &state, "mk_rr_b").await;
    let room = "!far:127.0.0.1:1";
    store_member(&state, room, &bob.user_id, "$knock", "knock").await;
    let stub = RemoteKnock {
        room_id: room.to_owned(),
        user_id: bob.user_id.clone(),
        event_id: "$knock".to_owned(),
        server: "127.0.0.1:1".to_owned(),
        knock_room_state: json!([]),
    };
    matrix_knock_room_state::upsert(&state.db, &stub)
        .await
        .expect("the stub stores");

    let uri = format!("/v3/rooms/{}/leave", path_of(room));
    let body = json!({"reason": "never mind"});
    let (status, answer) = call(&state, "POST", &uri, &bob.bearer, &body).await;

    assert_eq!(status, StatusCode::OK, "leave answers: {answer}");
    assert_eq!(
        member_content(&state, room, &bob.user_id).await,
        json!({"membership": "leave", "reason": "never mind"}),
        "the leave carries the reason"
    );
}

#[tokio::test]
async fn a_stored_knock_is_found_only_while_the_membership_is_knock() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let bob = signed(db.pool(), &state, "mk_cr_b").await;
    let room = "!far:far.test";
    assert_eq!(
        current_remote_knock(&state, room, &bob.user_id)
            .await
            .expect("reads"),
        None,
        "no knock yet"
    );
    store_member(&state, room, &bob.user_id, "$knock", "knock").await;
    let stub = RemoteKnock {
        room_id: room.to_owned(),
        user_id: bob.user_id.clone(),
        event_id: "$knock".to_owned(),
        server: "far.test".to_owned(),
        knock_room_state: json!([]),
    };
    matrix_knock_room_state::upsert(&state.db, &stub)
        .await
        .expect("the stub stores");
    assert_eq!(
        current_remote_knock(&state, room, &bob.user_id)
            .await
            .expect("reads"),
        Some(stub),
        "knocking, with a stub"
    );

    store_member(&state, room, &bob.user_id, "$leave", "leave").await;
    assert_eq!(
        current_remote_knock(&state, room, &bob.user_id)
            .await
            .expect("reads"),
        None,
        "a stale stub is ignored once the user is not knocking"
    );
}
