//! Tests of the membership endpoints.
//!
//! The shared account helpers live here; the moderation tests (invite, kick,
//! ban, unban) are in `moderation`, the join, leave, forget and
//! `joined_rooms` tests are in `joining` and the restricted-room joins are in
//! `restricted`.

mod joining;
mod moderation;
mod restricted;

use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    config::{Config, Toggle},
    matrix::media::test_rig::with_matrix,
    models::{
        matrix_account, matrix_device, matrix_room_state,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// A Matrix-capable account with an access token.
struct Signed {
    /// The `users` row ID of the account.
    id: Uuid,
    /// The Matrix user ID of the account.
    user_id: String,
    /// The `Authorization` header value of its token.
    bearer: String,
}

/// Test state with Matrix on and the rate limiter off.
fn quiet_state(pool: &PgPool) -> AppState {
    with_matrix(
        app_state_with(pool, |config: &mut Config| {
            config.rate_limit.enabled = Toggle::new(false);
        }),
        pool,
    )
}

/// A user named `nickname` with a Matrix identity, a device and a token.
async fn signed(pool: &PgPool, state: &AppState, nickname: &str) -> Signed {
    let account = local_user(pool, nickname).await;
    let app = create_app(
        pool,
        &NewOauthApp {
            client_name: "matrix-client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("app");
    let token = create_token(
        pool,
        &NewToken {
            user_id: Some(account.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let wrote = matrix_account::insert_new(pool, account.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, account.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, account.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        id: account.id,
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
        bearer: format!("Bearer {}", token.token),
    }
}

/// The current membership of `user_id` in `room`.
async fn membership(state: &AppState, room: &str, user_id: &str) -> Option<String> {
    matrix_room_state::membership_of(&state.db, room, user_id)
        .await
        .expect("the membership reads")
        .map(|row| row.membership)
}
