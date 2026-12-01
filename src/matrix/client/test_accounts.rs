//! Test support: Matrix accounts with tokens, and requests through the whole client router.

use axum::{
    Router,
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT},
    },
};
use http_body_util::BodyExt as _;
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::router;
use crate::{
    config::{Config, Toggle},
    matrix::media::test_rig::with_matrix,
    models::{
        matrix_account, matrix_device,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
        user::User,
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// The `User-Agent` every [`call`] sends.
pub(super) const TEST_AGENT: &str = "matrix-test/1.0";

/// A Matrix account's device with an access token.
pub(super) struct Signed {
    /// The `WiredBE` account.
    pub(super) user: User,
    /// The Matrix user ID of the account.
    pub(super) user_id: String,
    /// The `Authorization` header value of its token.
    pub(super) bearer: String,
}

/// Test state with Matrix on and the rate limiter off.
pub(super) fn quiet_state(pool: &PgPool) -> AppState {
    with_matrix(
        app_state_with(pool, |config: &mut Config| {
            config.rate_limit.enabled = Toggle::new(false);
        }),
        pool,
    )
}

/// A local user named `nickname` with a Matrix identity and a token bound to the device `DEVICE1`.
pub(super) async fn user(pool: &PgPool, state: &AppState, nickname: &str) -> Signed {
    let user = local_user(pool, nickname).await;
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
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
            user_id: Some(user.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        user,
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
        bearer: format!("Bearer {}", token.token),
    }
}

/// Sends a request to `app` as `bearer`, reporting status and JSON body.
pub(super) async fn send_to(
    app: Router,
    (method, path): (&str, &str),
    bearer: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(CONTENT_TYPE, "application/json")
                .header(AUTHORIZATION, bearer)
                .header(USER_AGENT, TEST_AGENT)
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

/// Sends a request through the whole client router as `bearer`.
pub(super) async fn call(
    state: &AppState,
    method: &str,
    path: &str,
    bearer: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let app = router(state).with_state(state.clone());
    send_to(app, (method, path), bearer, body).await
}
