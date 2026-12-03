//! Tests of the membership endpoints.
//!
//! The shared account helpers live here; the moderation tests (invite, kick,
//! ban, unban) are in `moderation`, the join, leave, forget and
//! `joined_rooms` tests are in `joining`, the request-body cases of join,
//! leave and forget are in `bodies`, the restricted-room joins are in
//! `restricted`, the knock tests are in `knocking` and the choice between
//! this server and another one is in `residency`.

mod bodies;
mod joining;
mod knocking;
mod moderation;
mod residency;
mod restricted;

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::router;
use crate::{
    config::{Config, Toggle},
    matrix::{
        client::rooms::create,
        events::{
            builder::{BuildRequest, build_event},
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        media::test_rig::with_matrix,
    },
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
pub(super) struct Signed {
    /// The `users` row ID of the account.
    pub(super) id: Uuid,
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

/// A user named `nickname` with a Matrix identity, a device and a token.
pub(super) async fn signed(pool: &PgPool, state: &AppState, nickname: &str) -> Signed {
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

/// Sends `body` to `uri` as `bearer`, reporting status and JSON body.
pub(super) async fn post_json(
    state: &AppState,
    bearer: &str,
    uri: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let app = router(state)
        .merge(create::router(state))
        .with_state(state.clone());
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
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

/// Does `action` (`invite`, `kick`, `ban` or `unban`) to `target` in `room` as `who`.
pub(super) async fn act(
    state: &AppState,
    who: &Signed,
    room: &str,
    action: &str,
    body: &Value,
) -> (StatusCode, Value) {
    post_json(
        state,
        &who.bearer,
        &format!("/v3/rooms/{room}/{action}"),
        body,
    )
    .await
}

/// A room made by `who`; `public` gives the `public_chat` preset, else `private_chat`.
pub(super) async fn make_room(state: &AppState, who: &Signed, public: bool) -> String {
    let visibility = if public { "public" } else { "private" };
    let (status, answer) = post_json(
        state,
        &who.bearer,
        "/v3/createRoom",
        &json!({"visibility": visibility}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"].as_str().expect("a room_id").to_owned()
}

/// Joins `who` to `room` by sending their join event directly.
pub(super) async fn join(state: &AppState, who: &Signed, room: &str) {
    let pdu = build_event(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id: room,
            sender: &who.user_id,
            event_type: "m.room.member",
            state_key: Some(&who.user_id),
            content: &json!({"membership": "join"}),
            redacts: None,
        },
    )
    .await
    .expect("the join builds");
    let outcome = persist_event(state, pdu.version, &pdu, PersistOptions::default())
        .await
        .expect("the join persists");
    assert!(
        matches!(&outcome, PersistOutcome::Persisted { verdict, .. } if verdict.reason().is_none()),
        "the join is accepted: {outcome:?}"
    );
}

/// The current membership of `user_id` in `room`.
pub(super) async fn membership(state: &AppState, room: &str, user_id: &str) -> Option<String> {
    matrix_room_state::membership_of(&state.db, room, user_id)
        .await
        .expect("the membership reads")
        .map(|row| row.membership)
}

/// The content of the current member event of `user_id` in `room`.
pub(super) async fn member_content(state: &AppState, room: &str, user_id: &str) -> Value {
    matrix_room_state::current_state_event(&state.db, room, "m.room.member", user_id)
        .await
        .expect("the state reads")
        .expect("the member event exists")
        .json["content"]
        .clone()
}

/// Asserts a 403 `M_FORBIDDEN`.
pub(super) fn assert_forbidden(result: &(StatusCode, Value)) {
    assert_eq!(result.0, StatusCode::FORBIDDEN, "status of {}", result.1);
    assert_eq!(
        result.1["errcode"], "M_FORBIDDEN",
        "errcode of {}",
        result.1
    );
}
