//! Tests of membership changes made by `PUT` of an `m.room.member` state event.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{Signed, bring_in, count_of, enc, get, make_room, put, quiet_state, signed, slot_path};
use crate::{models::matrix_room_state, state::AppState};

/// The path of the member slot of `user_id` in `room`.
fn member_path(room: &str, user_id: &str) -> String {
    slot_path(room, "m.room.member", user_id)
}

/// The member event of `user_id` in the `/members` list `who` reads.
async fn listed(state: &AppState, room: &str, who: &Signed, user_id: &str) -> Value {
    let uri = format!("/v3/rooms/{}/members", enc(room));
    let list = get(state, &uri, who, StatusCode::OK).await;
    list["chunk"]
        .as_array()
        .and_then(|events| events.iter().find(|event| event["state_key"] == user_id))
        .cloned()
        .unwrap_or(Value::Null)
}

/// A `PUT` of a refused change; checks it is 403 `M_FORBIDDEN`.
async fn put_refused(state: &AppState, uri: &str, who: &Signed, body: &Value) {
    let refused = put(state, uri, who, body, StatusCode::FORBIDDEN).await;
    assert_eq!(refused["errcode"], "M_FORBIDDEN", "{body}");
}

#[tokio::test]
async fn an_invite_through_the_state_api_invites() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "stm_inviter").await;
    let bob = signed(db.pool(), &state, "stm_invitee").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let uri = member_path(&room, &bob.user_id);
    let body = json!({"membership": "invite", "reason": "come in", "foo": "bar"});

    let answer = put(&state, &uri, &alice, &body, StatusCode::OK).await;

    let event = listed(&state, &room, &alice, &bob.user_id).await;
    assert_eq!(event["content"]["membership"], "invite", "listed: {event}");
    assert_eq!(event["content"]["reason"], "come in", "the reason");
    assert_eq!(event["content"]["foo"], "bar", "custom content");
    assert!(event["content"]["displayname"].is_string(), "the profile");
    assert_eq!(answer["event_id"], event["event_id"], "the answer names it");
    assert_eq!(event["sender"], alice.user_id.as_str(), "alice sent it");
}

#[tokio::test]
async fn a_kick_through_the_state_api_removes_the_member() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "stm_kicker").await;
    let bob = signed(db.pool(), &state, "stm_kicked").await;
    let room = make_room(&state, &alice, &json!({})).await;
    bring_in(&state, &room, &alice, &bob).await;
    let uri = member_path(&room, &bob.user_id);

    let answer = put(
        &state,
        &uri,
        &alice,
        &json!({"membership": "leave", "reason": "bye"}),
        StatusCode::OK,
    )
    .await;

    let event = listed(&state, &room, &alice, &bob.user_id).await;
    assert_eq!(event["content"]["membership"], "leave", "listed: {event}");
    assert_eq!(event["content"]["reason"], "bye", "the reason");
    assert_eq!(event["sender"], alice.user_id.as_str(), "a kick by alice");
    assert_eq!(answer["event_id"], event["event_id"], "the answer names it");
}

#[tokio::test]
async fn a_ban_then_an_unban_through_the_state_api() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "stm_banner").await;
    let bob = signed(db.pool(), &state, "stm_banned").await;
    let room = make_room(&state, &alice, &json!({})).await;
    bring_in(&state, &room, &alice, &bob).await;
    let uri = member_path(&room, &bob.user_id);

    let banned = put(
        &state,
        &uri,
        &alice,
        &json!({"membership": "ban"}),
        StatusCode::OK,
    )
    .await;
    let after_ban = listed(&state, &room, &alice, &bob.user_id).await;
    assert_eq!(after_ban["content"]["membership"], "ban", "{after_ban}");
    assert_eq!(banned["event_id"], after_ban["event_id"], "the ban's ID");

    let unbanned = put(
        &state,
        &uri,
        &alice,
        &json!({"membership": "leave"}),
        StatusCode::OK,
    )
    .await;
    let after_unban = listed(&state, &room, &alice, &bob.user_id).await;
    assert_eq!(
        after_unban["content"]["membership"], "leave",
        "{after_unban}"
    );
    assert_eq!(
        unbanned["event_id"], after_unban["event_id"],
        "the unban's ID"
    );
}

#[tokio::test]
async fn leaving_through_the_state_api_leaves() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "stm_stays").await;
    let bob = signed(db.pool(), &state, "stm_leaves").await;
    let room = make_room(&state, &alice, &json!({})).await;
    bring_in(&state, &room, &alice, &bob).await;
    let uri = member_path(&room, &bob.user_id);

    let answer = put(
        &state,
        &uri,
        &bob,
        &json!({"membership": "leave", "reason": "tired"}),
        StatusCode::OK,
    )
    .await;

    let event = listed(&state, &room, &alice, &bob.user_id).await;
    assert_eq!(event["content"]["membership"], "leave", "listed: {event}");
    assert_eq!(event["content"]["reason"], "tired", "the reason");
    assert_eq!(event["sender"], bob.user_id.as_str(), "bob's own leave");
    assert_eq!(answer["event_id"], event["event_id"], "the answer names it");
}

#[tokio::test]
async fn joining_through_the_state_api_accepts_an_invite() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "stm_host").await;
    let bob = signed(db.pool(), &state, "stm_guest").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let uri = member_path(&room, &bob.user_id);
    let _invite = put(
        &state,
        &uri,
        &alice,
        &json!({"membership": "invite"}),
        StatusCode::OK,
    )
    .await;

    let answer = put(
        &state,
        &uri,
        &bob,
        &json!({"membership": "join", "foo": "bar"}),
        StatusCode::OK,
    )
    .await;

    let event = listed(&state, &room, &alice, &bob.user_id).await;
    assert_eq!(event["content"]["membership"], "join", "listed: {event}");
    assert_eq!(event["content"]["foo"], "bar", "custom content");
    assert!(event["content"]["displayname"].is_string(), "the profile");
    assert_eq!(answer["event_id"], event["event_id"], "the answer names it");
}

#[tokio::test]
async fn a_member_without_the_power_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "stm_boss").await;
    let bob = signed(db.pool(), &state, "stm_weak").await;
    let carol = signed(db.pool(), &state, "stm_third").await;
    let room = make_room(&state, &alice, &json!({})).await;
    bring_in(&state, &room, &alice, &bob).await;
    bring_in(&state, &room, &alice, &carol).await;

    for (target, membership) in [(&alice, "leave"), (&alice, "ban"), (&carol, "leave")] {
        let uri = member_path(&room, &target.user_id);
        put_refused(&state, &uri, &bob, &json!({"membership": membership})).await;
    }
    let outsider = member_path(&room, "@outsider:home.test");
    put_refused(&state, &outsider, &bob, &json!({"membership": "ban"})).await;

    for member in [&alice, &bob, &carol] {
        let current = matrix_room_state::membership_of(&state.db, &room, &member.user_id)
            .await
            .expect("the membership reads")
            .expect("a row");
        assert_eq!(current.membership, "join", "{} stays", member.user_id);
    }
}

#[tokio::test]
async fn a_bad_membership_is_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "stm_bad").await;
    let bob = signed(db.pool(), &state, "stm_target").await;
    let room = make_room(&state, &alice, &json!({})).await;
    bring_in(&state, &room, &alice, &bob).await;
    let uri = member_path(&room, &bob.user_id);

    for body in [
        json!({"membership": "banana"}),
        json!({"membership": 7}),
        json!({"reason": "no membership"}),
        json!({"membership": "leave", "reason": 5}),
    ] {
        let refused = put(&state, &uri, &alice, &body, StatusCode::BAD_REQUEST).await;
        assert_eq!(refused["errcode"], "M_BAD_JSON", "{body}");
    }
    let current = matrix_room_state::membership_of(&state.db, &room, &bob.user_id)
        .await
        .expect("the membership reads")
        .expect("bob has a row");
    assert_eq!(current.membership, "join", "nothing changed for bob");
}

#[tokio::test]
async fn a_state_key_that_is_no_user_is_invalid() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "stm_key").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let uri = member_path(&room, "not a user");

    let refused = put(
        &state,
        &uri,
        &alice,
        &json!({"membership": "ban"}),
        StatusCode::BAD_REQUEST,
    )
    .await;

    assert_eq!(refused["errcode"], "M_INVALID_PARAM");
}

#[tokio::test]
async fn changes_the_membership_endpoints_refuse_are_refused_here_too() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "stm_rules").await;
    let bob = signed(db.pool(), &state, "stm_member").await;
    let room = make_room(&state, &alice, &json!({})).await;
    bring_in(&state, &room, &alice, &bob).await;
    let members_before = count_of(&state, &room, "m.room.member").await;

    let for_bob = member_path(&room, &bob.user_id);
    put_refused(&state, &for_bob, &alice, &json!({"membership": "knock"})).await;
    put_refused(&state, &for_bob, &alice, &json!({"membership": "join"})).await;
    put_refused(&state, &for_bob, &alice, &json!({"membership": "invite"})).await;
    let stranger = member_path(&room, "@stranger:home.test");
    put_refused(&state, &stranger, &alice, &json!({"membership": "leave"})).await;

    let after = count_of(&state, &room, "m.room.member").await;
    assert_eq!(after, members_before, "nothing was sent");
}

#[tokio::test]
async fn joining_a_room_this_server_is_not_in_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "stm_remote").await;
    let uri = member_path("!elsewhere:far.test", &alice.user_id);

    put_refused(&state, &uri, &alice, &json!({"membership": "join"})).await;
}
