//! Tests of joining `restricted` and `knock_restricted` rooms, through the whole client router.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{
    Signed,
    joining::{call, make_room, path_of, public_room, room_action},
    membership, quiet_state, signed,
};
use crate::{models::matrix_room_state, state::AppState};

/// The `join_authorised_via_users_server` of the current join event of `user_id` in `room`.
async fn authoriser_of(state: &AppState, room: &str, user_id: &str) -> Value {
    let event = matrix_room_state::current_state_event(&state.db, room, "m.room.member", user_id)
        .await
        .expect("reads")
        .expect("the member event");
    event.json["content"]["join_authorised_via_users_server"].clone()
}

/// A room of `owner` whose join rule is `rule` and allows the members of `allowed`.
///
/// Inviting needs power level 50, which only the owner has; `invite` lists the
/// users invited at creation.
async fn restricted_room(
    state: &AppState,
    owner: &Signed,
    rule: &str,
    allowed: &str,
    invite: &[&str],
) -> String {
    make_room(
        state,
        owner,
        &json!({
            "preset": "private_chat",
            "invite": invite,
            "power_level_content_override": {"invite": 50},
            "initial_state": [{
                "type": "m.room.join_rules",
                "state_key": "",
                "content": {
                    "join_rule": rule,
                    "allow": [{"type": "m.room_membership", "room_id": allowed}],
                },
            }],
        }),
    )
    .await
}

#[tokio::test]
async fn a_member_of_an_allowed_room_joins_with_an_authoriser() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mr_ok_a").await;
    let bob = signed(db.pool(), &state, "mr_ok_b").await;
    let space = public_room(&state, &alice).await;
    let room = restricted_room(&state, &alice, "restricted", &space, &[]).await;
    let _in_space = room_action(&state, "join", &space, &bob).await;

    let (status, answer) = room_action(&state, "join", &room, &bob).await;

    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    assert_eq!(answer, json!({"room_id": room}), "the room ID");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is joined"
    );
    assert_eq!(
        authoriser_of(&state, &room, &bob.user_id).await,
        json!(alice.user_id),
        "alice vouches"
    );
}

#[tokio::test]
async fn the_authoriser_is_a_member_with_enough_power() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mr_z_pow_alice").await;
    let carol = signed(db.pool(), &state, "mr_a_pow_carol").await;
    let dave = signed(db.pool(), &state, "mr_pow_dave").await;
    let space = public_room(&state, &alice).await;
    let room = restricted_room(
        &state,
        &alice,
        "restricted",
        &space,
        &[carol.user_id.as_str()],
    )
    .await;
    let (carol_joined, _) = room_action(&state, "join", &room, &carol).await;
    assert_eq!(carol_joined, StatusCode::OK, "carol joins on her invite");
    let _in_space = room_action(&state, "join", &space, &dave).await;

    let (status, answer) = room_action(&state, "join", &room, &dave).await;

    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    assert_eq!(
        authoriser_of(&state, &room, &dave.user_id).await,
        json!(alice.user_id),
        "alice has the power; carol, first by ID, has none"
    );
}

#[tokio::test]
async fn no_member_with_enough_power_refuses_the_join() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mr_none_a").await;
    let carol = signed(db.pool(), &state, "mr_none_c").await;
    let dave = signed(db.pool(), &state, "mr_none_d").await;
    let space = public_room(&state, &alice).await;
    let room = restricted_room(
        &state,
        &alice,
        "restricted",
        &space,
        &[carol.user_id.as_str()],
    )
    .await;
    let _carol_joined = room_action(&state, "join", &room, &carol).await;
    let (left, _) = room_action(&state, "leave", &room, &alice).await;
    assert_eq!(left, StatusCode::OK, "alice leaves the room");
    let _in_space = room_action(&state, "join", &space, &dave).await;

    let (status, answer) = room_action(&state, "join", &room, &dave).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "join answers: {answer}");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "errcode");
    assert_eq!(
        answer["error"], "no local user can authorise this join",
        "the reason"
    );
    assert_eq!(
        membership(&state, &room, &dave.user_id).await,
        None,
        "dave is not in the room"
    );
}

#[tokio::test]
async fn a_user_outside_every_allowed_room_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mr_out_a").await;
    let eve = signed(db.pool(), &state, "mr_out_e").await;
    let space = public_room(&state, &alice).await;
    let room = restricted_room(&state, &alice, "restricted", &space, &[]).await;

    let (status, answer) = room_action(&state, "join", &room, &eve).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "join answers: {answer}");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "errcode");
    assert_eq!(membership(&state, &room, &eve.user_id).await, None, "eve");

    let _in_space = room_action(&state, "join", &space, &eve).await;
    let _left = room_action(&state, "leave", &space, &eve).await;
    let (after, _) = room_action(&state, "join", &room, &eve).await;
    assert_eq!(after, StatusCode::FORBIDDEN, "leaving the space revokes it");
}

#[tokio::test]
async fn an_allowed_room_this_server_is_not_in_answers_403() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mr_far_a").await;
    let bob = signed(db.pool(), &state, "mr_far_b").await;
    let room = restricted_room(&state, &alice, "restricted", "!elsewhere:remote.test", &[]).await;

    let (status, answer) = room_action(&state, "join", &room, &bob).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "join answers: {answer}");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "errcode");
}

/// Records that `user_id` is joined to the room `room`, as this server's copy of it holds.
pub(super) async fn copy_membership(state: &AppState, room: &str, user_id: &str) {
    sqlx::query(
        "INSERT INTO matrix_memberships
           (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, 'join', $3, 1, $2)",
    )
    .bind(room)
    .bind(user_id)
    .bind(format!("$copy{user_id}"))
    .execute(&state.db)
    .await
    .map(drop)
    .expect("the copy's membership row inserts");
}

#[tokio::test]
async fn membership_of_a_remote_allowed_room_comes_from_our_copy_of_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mr_copy_a").await;
    let bob = signed(db.pool(), &state, "mr_copy_b").await;
    let carol = signed(db.pool(), &state, "mr_copy_c").await;
    let remote_space = "!space:remote.test";
    let room = restricted_room(&state, &alice, "restricted", remote_space, &[]).await;
    copy_membership(&state, remote_space, "@founder:remote.test").await;
    copy_membership(&state, remote_space, &bob.user_id).await;

    let (status, answer) = room_action(&state, "join", &room, &bob).await;
    let (outsider, refusal) = room_action(&state, "join", &room, &carol).await;

    assert_eq!(status, StatusCode::OK, "bob is in our copy: {answer}");
    assert_eq!(
        authoriser_of(&state, &room, &bob.user_id).await,
        json!(alice.user_id),
        "alice vouches"
    );
    assert_eq!(outsider, StatusCode::FORBIDDEN, "carol is not: {refusal}");
    assert_eq!(refusal["errcode"], "M_FORBIDDEN", "errcode");
}

#[tokio::test]
async fn an_invited_user_joins_without_an_authoriser() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mr_inv_a").await;
    let bob = signed(db.pool(), &state, "mr_inv_b").await;
    let space = public_room(&state, &alice).await;
    let room = restricted_room(
        &state,
        &alice,
        "restricted",
        &space,
        &[bob.user_id.as_str()],
    )
    .await;

    let (status, answer) = room_action(&state, "join", &room, &bob).await;

    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is joined"
    );
    assert_eq!(
        authoriser_of(&state, &room, &bob.user_id).await,
        Value::Null,
        "the invite carries the join"
    );
}

#[tokio::test]
async fn knock_restricted_rooms_follow_the_restricted_path() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mr_knock_a").await;
    let bob = signed(db.pool(), &state, "mr_knock_b").await;
    let eve = signed(db.pool(), &state, "mr_knock_e").await;
    let space = public_room(&state, &alice).await;
    let room = restricted_room(&state, &alice, "knock_restricted", &space, &[]).await;
    let _in_space = room_action(&state, "join", &space, &bob).await;

    let (refused, refused_answer) = room_action(&state, "join", &room, &eve).await;
    assert_eq!(refused, StatusCode::FORBIDDEN, "eve: {refused_answer}");

    let uri = format!("/v3/join/{}", path_of(&room));
    let (status, answer) = call(&state, "POST", &uri, &bob.bearer, &json!({})).await;
    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
    assert_eq!(
        authoriser_of(&state, &room, &bob.user_id).await,
        json!(alice.user_id),
        "alice vouches"
    );
}
