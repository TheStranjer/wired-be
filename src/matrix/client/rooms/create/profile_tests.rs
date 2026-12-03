//! Tests of the profile fields in the member events `POST /createRoom` sends.

use chrono::Utc;
use serde_json::json;
use sqlx::PgPool;

use super::tests::{create_ok, current, quiet_state, signed};
use crate::{
    matrix::client::membership::remote_invite::tests::{Behaviour, federating_state, start},
    models::{
        matrix_account, matrix_profile,
        matrix_remote_profile::{self, RemoteProfile},
    },
};

/// Gives the account `nickname` the display name `name`.
pub(in crate::matrix::client::rooms) async fn set_name(pool: &PgPool, nickname: &str, name: &str) {
    let changed = sqlx::query("UPDATE users SET name = $1 WHERE nickname = $2")
        .bind(name)
        .bind(nickname)
        .execute(pool)
        .await
        .expect("the name is set")
        .rows_affected();
    assert_eq!(changed, 1, "one account was renamed");
}

/// Gives the account `nickname` the Matrix avatar `mxc`.
pub(in crate::matrix::client::rooms) async fn set_avatar(pool: &PgPool, nickname: &str, mxc: &str) {
    let account = matrix_account::get_by_localpart(pool, nickname)
        .await
        .expect("the account reads")
        .expect("the account exists");
    matrix_profile::set_avatar_mxc(pool, account.user_id, mxc)
        .await
        .expect("the avatar is set");
}

#[tokio::test]
async fn the_creators_join_carries_their_display_name_and_avatar() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let wanda = signed(db.pool(), &state, "cp_wanda").await;
    set_name(db.pool(), "cp_wanda", "Wanda").await;
    set_avatar(db.pool(), "cp_wanda", "mxc://wired.test/wanda").await;

    let room = create_ok(&state, &wanda, &json!({})).await;

    assert_eq!(
        current(&state, &room, "m.room.member", &wanda.user_id).await,
        json!({
            "membership": "join",
            "displayname": "Wanda",
            "avatar_url": "mxc://wired.test/wanda",
        }),
        "the join carries the creator's profile"
    );
}

#[tokio::test]
async fn the_creators_join_leaves_out_an_unset_avatar() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let wanda = signed(db.pool(), &state, "cp_plain").await;
    set_name(db.pool(), "cp_plain", "Plain").await;

    let room = create_ok(&state, &wanda, &json!({"visibility": "public"})).await;

    assert_eq!(
        current(&state, &room, "m.room.member", &wanda.user_id).await,
        json!({"membership": "join", "displayname": "Plain"}),
        "no avatar_url key without an avatar"
    );
}

#[tokio::test]
async fn a_local_invitees_invite_carries_their_profile() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "cp_inv_a").await;
    let bob = signed(db.pool(), &state, "cp_inv_b").await;
    set_name(db.pool(), "cp_inv_b", "Bobby").await;
    set_avatar(db.pool(), "cp_inv_b", "mxc://wired.test/bob").await;

    let room = create_ok(
        &state,
        &alice,
        &json!({"invite": [bob.user_id], "is_direct": true}),
    )
    .await;

    assert_eq!(
        current(&state, &room, "m.room.member", &bob.user_id).await,
        json!({
            "membership": "invite",
            "is_direct": true,
            "displayname": "Bobby",
            "avatar_url": "mxc://wired.test/bob",
        }),
        "the invite carries the invitee's profile and is_direct"
    );
}

#[tokio::test]
async fn a_remote_invite_carries_a_cached_profile() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "cp_rem_a").await;
    let (mock, destination) = start(db.pool(), Behaviour::Countersign).await;
    let bob = format!("@bob:{destination}");
    let cached = RemoteProfile {
        displayname: Some("Remote Bob".to_owned()),
        avatar_url: None,
        fetched_at: None,
    };
    matrix_remote_profile::upsert(db.pool(), &bob, &cached, Utc::now())
        .await
        .expect("the profile is cached");

    let _room = create_ok(&state, &alice, &json!({"invite": [bob]})).await;

    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "the invitee's server got one invite");
    assert_eq!(
        seen.first().expect("one request").body["event"]["content"],
        json!({"membership": "invite", "displayname": "Remote Bob"}),
        "the cached name is sent, the unset avatar is left out"
    );
}

#[tokio::test]
async fn a_remote_invite_without_a_cached_profile_sends_none() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = federating_state(db.pool());
    let alice = signed(db.pool(), &state, "cp_nocache").await;
    let (mock, destination) = start(db.pool(), Behaviour::Countersign).await;
    let bob = format!("@bob:{destination}");

    let _room = create_ok(&state, &alice, &json!({"invite": [bob]})).await;

    let seen = mock.seen();
    assert_eq!(
        seen.first().expect("one request").body["event"]["content"],
        json!({"membership": "invite"}),
        "nothing is fetched, so no profile is sent"
    );
}
