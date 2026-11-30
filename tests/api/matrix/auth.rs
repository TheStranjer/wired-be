//! Password login through the shared Matrix test helpers.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::json;

use crate::common::{
    self,
    matrix::{
        MATRIX_TEST_PASSWORD, MATRIX_TEST_SERVER_NAME, assert_errcode, matrix_app, matrix_login,
        matrix_user,
    },
};

/// The versions endpoint answers, and a login gives a user ID, device and token that work.
#[tokio::test]
async fn versions_and_a_successful_login() {
    let db = common::test_db().await;
    let app = matrix_app(&db);
    let alice = matrix_user(&app, "alice").await;

    let versions = alice.get("/versions").await;
    assert_eq!(versions.0, StatusCode::OK, "versions answered");
    assert!(
        versions.1["versions"].is_array(),
        "a versions list in {}",
        versions.1
    );

    assert_eq!(
        alice.user_id,
        format!("@alice:{MATRIX_TEST_SERVER_NAME}"),
        "the full Matrix ID"
    );
    assert!(!alice.device_id.is_empty(), "a device ID");
    assert!(!alice.token.is_empty(), "an access token");
}

/// The token a login issued authenticates, and a wrong password does not log in.
#[tokio::test]
async fn the_token_authenticates_and_a_wrong_password_is_refused() {
    let db = common::test_db().await;
    let app = matrix_app(&db);
    let alice = matrix_user(&app, "alice").await;

    let data_path = format!("/v3/user/{}/account_data/org.example.test", alice.user_id);
    let put = alice.put(&data_path, &json!({"a": 1})).await;
    assert_eq!(put.0, StatusCode::OK, "the token writes: {}", put.1);
    let got = alice.get(&data_path).await;
    assert_eq!(got, (StatusCode::OK, json!({"a": 1})), "and reads back");
    let room_tag = format!(
        "/v3/user/{}/rooms/!room:test.example/tags/u.x",
        alice.user_id
    );
    let removed = alice.delete(&room_tag).await;
    assert_eq!(removed.0, StatusCode::OK, "delete answered {}", removed.1);

    let refused = matrix_login(&app, "alice", "not the password").await;
    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    let good = matrix_login(&app, "alice", MATRIX_TEST_PASSWORD).await;
    assert_eq!(good.0, StatusCode::OK, "the right password logs in again");
}

/// A request without the token, or with another user's path, is refused.
#[tokio::test]
async fn a_missing_token_and_another_users_path_are_refused() {
    let db = common::test_db().await;
    let app = matrix_app(&db);
    let alice = matrix_user(&app, "alice").await;
    let bob = matrix_user(&app, "bob").await;

    let anonymous =
        common::TestRequest::post(&format!("/_matrix/client/v3/user/{}/filter", alice.user_id))
            .json(&json!({}))
            .send(&app.router)
            .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED, "no token");

    let other = bob
        .post(&format!("/v3/user/{}/filter", alice.user_id), &json!({}))
        .await;
    assert_errcode(&other, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// Two users get distinct devices and tokens.
#[tokio::test]
async fn two_users_get_distinct_devices() {
    let db = common::test_db().await;
    let app = matrix_app(&db);
    let alice = matrix_user(&app, "alice").await;
    let bob = matrix_user(&app, "bob").await;

    assert_ne!(alice.device_id, bob.device_id, "distinct devices");
    assert_ne!(alice.token, bob.token, "distinct tokens");
    assert_ne!(alice.user_id, bob.user_id, "distinct users");
}
