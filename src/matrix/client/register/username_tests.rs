//! Tests of registering localparts that are no valid nickname, through the real router.

use std::net::SocketAddr;

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{
        Method, Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::tests::{dummy_register, post_register, send, state_for, stored};
use crate::{
    config::MatrixRegistration,
    models::{
        matrix_account,
        user::{self, NewUser},
    },
    state::AppState,
    test_fixtures::local_new,
};

/// The password the registrations use.
const PASSWORD: &str = "correct horse battery staple";

/// `GET /v3/account/whoami` with `token`, through the whole Matrix router.
async fn whoami(state: &AppState, token: &str) -> (StatusCode, Value) {
    let app = crate::matrix::router(state).with_state(state.clone());
    let peer: SocketAddr = "192.0.2.7:4000".parse().expect("the peer parses");
    let request = Request::builder()
        .method(Method::GET)
        .uri("/_matrix/client/v3/account/whoami")
        .extension(ConnectInfo(peer))
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("the request is valid");
    let response = app.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body collects")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Localparts with `.`, `=` and `/` register under the exact name, with derived nicknames.
#[tokio::test]
async fn special_localparts_register_with_derived_nicknames() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let server = state.config.matrix.server_name.clone();

    for (localpart, nickname) in [
        ("chrtestuser.", "chrtestuser_"),
        ("chrtestuser=", "chrtestuser__2"),
        ("chrtestuser/", "chrtestuser__3"),
    ] {
        let (status, body) = dummy_register(&state, localpart, &json!({})).await;

        assert_eq!(status, StatusCode::OK, "{localpart}: {body}");
        let user_id = format!("@{localpart}:{server}");
        assert_eq!(body["user_id"], user_id, "{localpart}: {body}");
        let account = stored(db.pool(), nickname)
            .await
            .unwrap_or_else(|| panic!("an account named {nickname}"));
        let claimed = matrix_account::get_by_localpart(db.pool(), localpart)
            .await
            .expect("the lookup runs")
            .expect("the localpart is claimed");
        assert_eq!(claimed.user_id, account.id, "{localpart}: the account's");
        let token = body["access_token"].as_str().expect("an access token");
        let (who_status, who) = whoami(&state, token).await;
        assert_eq!(who_status, StatusCode::OK, "{localpart}: {who}");
        assert_eq!(who["user_id"], user_id, "{localpart}: {who}");
    }
}

/// A localpart that is a valid free nickname stays the nickname and needs no explicit identity.
#[tokio::test]
async fn a_valid_localpart_is_the_nickname() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let (status, body) = dummy_register(&state, "plain_one-2", &json!({})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let account = stored(db.pool(), "plain_one-2").await.expect("the account");
    let claimed = matrix_account::get_by_localpart(db.pool(), "plain_one-2")
        .await
        .expect("the lookup runs")
        .expect("the localpart is claimed");
    assert_eq!(claimed.user_id, account.id, "the Matrix identity");
}

/// A nickname someone holds already makes the new nickname take a numeric suffix.
#[tokio::test]
async fn a_taken_nickname_gets_a_suffix() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let server = state.config.matrix.server_name.clone();
    for (nickname, email) in [
        ("plainnick", "plain@example.org"),
        ("plainnick_2", "plain2@example.org"),
    ] {
        let _plain = user::insert(
            db.pool(),
            &NewUser {
                email: Some(email.to_owned()),
                ..local_new(nickname)
            },
        )
        .await
        .expect("the user inserts");
    }

    let (status, body) = dummy_register(&state, "PlainNick", &json!({})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user_id"], format!("@plainnick:{server}"), "{body}");
    let account = stored(db.pool(), "plainnick_3").await.expect("suffixed");
    let claimed = matrix_account::get_by_localpart(db.pool(), "plainnick")
        .await
        .expect("the lookup runs")
        .expect("the localpart is claimed");
    assert_eq!(claimed.user_id, account.id, "the Matrix identity");
}

/// A reserved nickname is not used; the account takes a suffixed one.
#[tokio::test]
async fn a_reserved_nickname_gets_a_suffix() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let (status, body) = dummy_register(&state, "admin", &json!({})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(stored(db.pool(), "admin_2").await.is_some(), "admin_2");
    assert!(stored(db.pool(), "admin").await.is_none(), "not admin");
}

/// A long localpart gets a nickname within the length limit, suffix included.
#[tokio::test]
async fn a_long_localpart_gets_a_short_nickname() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let long = format!("{}.", "a".repeat(40));

    let (status, body) = dummy_register(&state, &long, &json!({})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let claimed = matrix_account::get_by_localpart(db.pool(), &long)
        .await
        .expect("the lookup runs")
        .expect("the localpart is claimed");
    let account = user::get_by_id(db.pool(), claimed.user_id)
        .await
        .expect("the lookup runs")
        .expect("the account");
    assert_eq!(account.nickname, "a".repeat(30), "cut to the limit");
}

/// A special localpart that a Matrix account holds is `M_USER_IN_USE`.
#[tokio::test]
async fn a_taken_special_localpart_is_in_use() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let (first, _answer) = dummy_register(&state, "dup.name", &json!({})).await;

    let (status, body) = post_register(
        &state,
        &json!({"username": "dup.name", "password": PASSWORD}),
    )
    .await;

    assert_eq!(first, StatusCode::OK, "the first registration");
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_USER_IN_USE", "{body}");
}

/// `GET /v3/register/available` follows the same rule: free localpart, any nickname found.
#[tokio::test]
async fn availability_ignores_a_taken_nickname() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let _plain = user::insert(
        db.pool(),
        &NewUser {
            email: Some("plain@example.org".to_owned()),
            ..local_new("plainnick")
        },
    )
    .await
    .expect("the user inserts");
    let (registered, _answer) = dummy_register(&state, "held.", &json!({})).await;

    let (nickname_only, nickname_body) = send(
        &state,
        Method::GET,
        "/v3/register/available?username=plainnick",
        None,
    )
    .await;
    let (special, special_body) = send(
        &state,
        Method::GET,
        "/v3/register/available?username=free%2F",
        None,
    )
    .await;
    let (held, held_body) = send(
        &state,
        Method::GET,
        "/v3/register/available?username=held.",
        None,
    )
    .await;

    assert_eq!(registered, StatusCode::OK, "the setup registration");
    assert_eq!(nickname_only, StatusCode::OK, "{nickname_body}");
    assert_eq!(special, StatusCode::OK, "{special_body}");
    assert_eq!(special_body, json!({"available": true}), "free");
    assert_eq!(held, StatusCode::BAD_REQUEST, "{held_body}");
    assert_eq!(held_body["errcode"], "M_USER_IN_USE", "{held_body}");
}
