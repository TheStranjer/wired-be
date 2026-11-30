//! Tests of invite, kick, ban and unban, through the area's own router.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::http::StatusCode;
use serde_json::json;

use super::{
    act, assert_forbidden, join, make_room, member_content, membership, quiet_state, signed,
};
use crate::{
    config::{Config, Toggle},
    matrix::{media::test_rig::with_matrix, rate_limit::MATRIX_JOIN},
    models::{matrix_profile, user},
    rate_limit::{RateLimit, RateLimiter},
    state::AppState,
};

#[tokio::test]
async fn a_moderator_may_invite_and_a_plain_member_may_not() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_inv_a").await;
    let bob = signed(db.pool(), &state, "mb_inv_b").await;
    let carol = signed(db.pool(), &state, "mb_inv_c").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;

    let refused = act(
        &state,
        &bob,
        &room,
        "invite",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_forbidden(&refused);
    assert_eq!(
        membership(&state, &room, &carol.user_id).await,
        None,
        "nothing was stored for carol"
    );

    let allowed = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_eq!(
        allowed,
        (StatusCode::OK, json!({})),
        "the invite answers {{}}"
    );
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("invite"),
        "carol is invited"
    );
}

#[tokio::test]
async fn an_invite_carries_the_reason_and_the_target_profile() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_prof_a").await;
    let carol = signed(db.pool(), &state, "mb_prof_c").await;
    let named = user::get_by_id(db.pool(), carol.id)
        .await
        .expect("read")
        .expect("the row exists");
    let _renamed = user::update_display_name(db.pool(), &named, "Carol Profile")
        .await
        .expect("rename");
    matrix_profile::set_avatar_mxc(db.pool(), carol.id, "mxc://test.example/carol")
        .await
        .expect("avatar");
    let room = make_room(&state, &alice, false).await;

    let sent = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": carol.user_id, "reason": "come in"}),
    )
    .await;

    assert_eq!(sent.0, StatusCode::OK, "answers {}", sent.1);
    assert_eq!(
        member_content(&state, &room, &carol.user_id).await,
        json!({
            "membership": "invite",
            "reason": "come in",
            "displayname": "Carol Profile",
            "avatar_url": "mxc://test.example/carol",
        }),
        "the invite has the profile"
    );
}

#[tokio::test]
async fn inviting_someone_who_is_joined_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_dup_a").await;
    let bob = signed(db.pool(), &state, "mb_dup_b").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;

    let result = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": bob.user_id}),
    )
    .await;

    assert_forbidden(&result);
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is still joined"
    );
}

#[tokio::test]
async fn a_bad_user_id_is_an_invalid_param() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_bad_a").await;
    let room = make_room(&state, &alice, false).await;

    let result = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": "nobody"}),
    )
    .await;

    assert_eq!(result.0, StatusCode::BAD_REQUEST, "status of {}", result.1);
    assert_eq!(result.1["errcode"], "M_INVALID_PARAM", "errcode");
}

#[tokio::test]
async fn inviting_a_local_user_without_an_account_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_ghost_a").await;
    let room = make_room(&state, &alice, false).await;
    let ghost = format!("@mb_ghost:{}", state.config.matrix.server_name);

    let result = act(&state, &alice, &room, "invite", &json!({"user_id": ghost})).await;

    assert_eq!(result.0, StatusCode::NOT_FOUND, "status of {}", result.1);
    assert_eq!(result.1["errcode"], "M_NOT_FOUND", "errcode");
}

#[tokio::test]
async fn invites_use_the_join_bucket() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.rate_limit.enabled = Toggle::new(true);
    config.rate_limit.limits = BTreeMap::from([(
        MATRIX_JOIN.to_owned(),
        RateLimit {
            max: 2,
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
    let alice = signed(db.pool(), &state, "mb_rate_a").await;
    let bob = signed(db.pool(), &state, "mb_rate_b").await;
    let carol = signed(db.pool(), &state, "mb_rate_c").await;
    let room = make_room(&state, &alice, false).await;

    let first = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": bob.user_id}),
    )
    .await;
    assert_eq!(
        first.0,
        StatusCode::OK,
        "the first invite fits: {}",
        first.1
    );
    let second = act(
        &state,
        &alice,
        &room,
        "invite",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_eq!(
        second.0,
        StatusCode::TOO_MANY_REQUESTS,
        "the second is over"
    );
    assert_eq!(second.1["errcode"], "M_LIMIT_EXCEEDED", "errcode");
}

#[tokio::test]
async fn kicking_is_allowed_by_power_and_refused_without_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_kick_a").await;
    let bob = signed(db.pool(), &state, "mb_kick_b").await;
    let carol = signed(db.pool(), &state, "mb_kick_c").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;
    join(&state, &carol, &room).await;

    let refused = act(
        &state,
        &bob,
        &room,
        "kick",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_forbidden(&refused);
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("join"),
        "carol stays"
    );

    let kicked = act(
        &state,
        &alice,
        &room,
        "kick",
        &json!({"user_id": carol.user_id, "reason": "spam"}),
    )
    .await;
    assert_eq!(kicked, (StatusCode::OK, json!({})), "the kick answers {{}}");
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("leave"),
        "carol left"
    );
    assert_eq!(
        member_content(&state, &room, &carol.user_id).await,
        json!({"membership": "leave", "reason": "spam"}),
        "the event has the reason"
    );
}

#[tokio::test]
async fn kicking_someone_who_is_not_in_the_room_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_out_a").await;
    let carol = signed(db.pool(), &state, "mb_out_c").await;
    let room = make_room(&state, &alice, true).await;

    let result = act(
        &state,
        &alice,
        &room,
        "kick",
        &json!({"user_id": carol.user_id}),
    )
    .await;

    assert_forbidden(&result);
    assert_eq!(
        membership(&state, &room, &carol.user_id).await,
        None,
        "no event was stored for carol"
    );
}

#[tokio::test]
async fn banning_is_allowed_by_power_and_refused_without_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_ban_a").await;
    let bob = signed(db.pool(), &state, "mb_ban_b").await;
    let carol = signed(db.pool(), &state, "mb_ban_c").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;
    join(&state, &carol, &room).await;

    let refused = act(
        &state,
        &bob,
        &room,
        "ban",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_forbidden(&refused);

    let banned = act(
        &state,
        &alice,
        &room,
        "ban",
        &json!({"user_id": carol.user_id, "reason": "abuse"}),
    )
    .await;
    assert_eq!(banned, (StatusCode::OK, json!({})), "the ban answers {{}}");
    assert_eq!(
        member_content(&state, &room, &carol.user_id).await,
        json!({"membership": "ban", "reason": "abuse"}),
        "carol is banned with the reason"
    );
}

#[tokio::test]
async fn a_user_who_is_not_in_the_room_may_be_banned_ahead_of_time() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_pre_a").await;
    let room = make_room(&state, &alice, true).await;
    let stranger = format!("@stranger:{}", state.config.matrix.server_name);

    let result = act(&state, &alice, &room, "ban", &json!({"user_id": stranger})).await;

    assert_eq!(result.0, StatusCode::OK, "answers {}", result.1);
    assert_eq!(
        membership(&state, &room, &stranger).await.as_deref(),
        Some("ban"),
        "the stranger is banned"
    );
}

#[tokio::test]
async fn unbanning_is_allowed_by_power_and_refused_without_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_unban_a").await;
    let bob = signed(db.pool(), &state, "mb_unban_b").await;
    let carol = signed(db.pool(), &state, "mb_unban_c").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;
    join(&state, &carol, &room).await;
    let banned = act(
        &state,
        &alice,
        &room,
        "ban",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_eq!(
        banned.0,
        StatusCode::OK,
        "the setup ban answers {}",
        banned.1
    );

    let refused = act(
        &state,
        &bob,
        &room,
        "unban",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_forbidden(&refused);
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("ban"),
        "carol is still banned"
    );

    let unbanned = act(
        &state,
        &alice,
        &room,
        "unban",
        &json!({"user_id": carol.user_id}),
    )
    .await;
    assert_eq!(
        unbanned,
        (StatusCode::OK, json!({})),
        "the unban answers {{}}"
    );
    assert_eq!(
        membership(&state, &room, &carol.user_id).await.as_deref(),
        Some("leave"),
        "carol may come back"
    );
}

#[tokio::test]
async fn unbanning_someone_who_is_not_banned_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_nb_a").await;
    let bob = signed(db.pool(), &state, "mb_nb_b").await;
    let room = make_room(&state, &alice, true).await;
    join(&state, &bob, &room).await;

    let result = act(
        &state,
        &alice,
        &room,
        "unban",
        &json!({"user_id": bob.user_id}),
    )
    .await;

    assert_forbidden(&result);
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is untouched"
    );
}

#[tokio::test]
async fn a_caller_outside_the_room_is_refused_and_an_unknown_room_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mb_ext_a").await;
    let mallory = signed(db.pool(), &state, "mb_ext_m").await;
    let room = make_room(&state, &alice, true).await;

    let outsider = act(
        &state,
        &mallory,
        &room,
        "ban",
        &json!({"user_id": alice.user_id}),
    )
    .await;
    assert_forbidden(&outsider);
    assert_eq!(
        membership(&state, &room, &alice.user_id).await.as_deref(),
        Some("join"),
        "alice is untouched"
    );

    let unknown = act(
        &state,
        &alice,
        "!nowhere:test.example",
        "kick",
        &json!({"user_id": mallory.user_id}),
    )
    .await;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND, "status of {}", unknown.1);
}
