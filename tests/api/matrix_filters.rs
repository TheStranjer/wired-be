//! `POST` and `GET` of `/_matrix/client/v3/user/{userId}/filter`: upload and read back client filters.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use wired_be::{
    config::{
        BASE_URL_VAR, Config, DATABASE_URL_VAR, PROTOCOLS_VAR, TEST_BASE_URL, TEST_DATABASE_URL,
    },
    models::{matrix_account, matrix_device},
};

use crate::common;

/// The device id every test account signs in with.
const DEVICE_ID: &str = "FILTERDEV1";

/// The test configuration running `ActivityPub` and Matrix.
///
/// # Panics
///
/// If the fixed values are not a valid configuration.
fn matrix_config() -> Config {
    Config::from_lookup(|key| match key {
        DATABASE_URL_VAR => Some(TEST_DATABASE_URL.to_owned()),
        BASE_URL_VAR => Some(TEST_BASE_URL.to_owned()),
        PROTOCOLS_VAR => Some("activitypub,matrix".to_owned()),
        _ => None,
    })
    .expect("the fixed matrix test config is valid")
}

/// A signed-in Matrix account.
struct Account {
    /// The access token to present.
    token: String,
    /// The Matrix user ID, percent-encoded for a path segment.
    path_id: String,
}

/// Creates the account `nickname` with a Matrix identity and a device bound to a token.
///
/// # Panics
///
/// If any fixture insert fails.
async fn account(pool: &PgPool, nickname: &str) -> Account {
    let user = common::create_local_user(pool, nickname).await;
    let app = common::create_app(pool, "read").await;
    let token = common::create_token(pool, &user, &app, "read").await;
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("matrix account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, DEVICE_ID, None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, DEVICE_ID, token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    let user_id = format!("@{nickname}:{}", matrix_config().matrix.server_name);
    Account {
        token: token.token,
        path_id: user_id.replace('@', "%40").replace(':', "%3A"),
    }
}

/// The app with Matrix enabled.
fn matrix_app(pool: &PgPool) -> Router {
    common::test_app_with_config(pool.clone(), matrix_config())
}

/// The path of the filter collection of the user whose encoded ID is `path_id`.
fn filters_path(path_id: &str) -> String {
    format!("/_matrix/client/v3/user/{path_id}/filter")
}

/// Uploads `filter` as `who` to the filters of `owner_path_id`.
async fn upload(
    app: &Router,
    who: &Account,
    owner_path_id: &str,
    filter: &Value,
) -> common::TestResponse {
    common::api_post(app, Some(&who.token), &filters_path(owner_path_id), filter).await
}

/// Reads filter `id` as `who` from the filters of `owner_path_id`.
async fn read(app: &Router, who: &Account, owner_path_id: &str, id: &str) -> common::TestResponse {
    let path = format!("{}/{id}", filters_path(owner_path_id));
    common::api_get(app, Some(&who.token), &path).await
}

/// Asserts `response` has `status` and the Matrix `errcode`.
fn assert_matrix_error(response: &common::TestResponse, status: StatusCode, errcode: &str) {
    common::assert_answer(response, status, errcode);
    assert_eq!(response.json_value()["errcode"], errcode, "errcode");
}

/// An uploaded filter reads back as sent, under the id the upload answered.
#[tokio::test]
async fn an_uploaded_filter_is_stored_and_fetched() {
    let db = common::test_db().await;
    let alice = account(db.pool(), "filter_alice").await;
    let app = matrix_app(db.pool());
    let filter = json!({
        "event_fields": ["type", "content.body"],
        "room": {"timeline": {"limit": 5, "types": ["m.room.*"]}},
    });

    let created = upload(&app, &alice, &alice.path_id, &filter).await;
    common::assert_answer(&created, StatusCode::OK, "the upload");
    let id = created.json_value()["filter_id"]
        .as_str()
        .expect("the id is a string")
        .to_owned();
    let fetched = read(&app, &alice, &alice.path_id, &id).await;

    common::assert_answer(&fetched, StatusCode::OK, "the read");
    assert_eq!(fetched.json_value(), filter, "the filter as uploaded");
}

/// Two uploads get two ids, each reading back its own filter.
#[tokio::test]
async fn each_upload_gets_its_own_id() {
    let db = common::test_db().await;
    let alice = account(db.pool(), "filter_twice").await;
    let app = matrix_app(db.pool());
    let first = json!({"room": {"timeline": {"limit": 1}}});
    let second = json!({"presence": {"types": ["m.presence"]}});

    let first_id = upload(&app, &alice, &alice.path_id, &first)
        .await
        .json_value()["filter_id"]
        .clone();
    let second_id = upload(&app, &alice, &alice.path_id, &second)
        .await
        .json_value()["filter_id"]
        .clone();

    assert_ne!(first_id, second_id, "distinct ids");
    let first_read = read(&app, &alice, &alice.path_id, first_id.as_str().expect("id")).await;
    let second_read = read(
        &app,
        &alice,
        &alice.path_id,
        second_id.as_str().expect("id"),
    )
    .await;
    assert_eq!(first_read.json_value(), first, "the first");
    assert_eq!(second_read.json_value(), second, "the second");
}

/// Uploading to another user's filters is 403 `M_FORBIDDEN`, and stores nothing.
#[tokio::test]
async fn uploading_for_another_user_is_refused() {
    let db = common::test_db().await;
    let alice = account(db.pool(), "filter_owner").await;
    let mallory = account(db.pool(), "filter_mallory").await;
    let app = matrix_app(db.pool());

    let response = upload(&app, &mallory, &alice.path_id, &json!({})).await;

    assert_matrix_error(&response, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_filters")
        .fetch_one(db.pool())
        .await
        .expect("count");
    assert_eq!(stored, 0, "nothing was stored");
}

/// Another user's filters cannot be read, by their path or by id under one's own.
#[tokio::test]
async fn another_users_filter_is_not_readable() {
    let db = common::test_db().await;
    let alice = account(db.pool(), "filter_private").await;
    let mallory = account(db.pool(), "filter_snoop").await;
    let app = matrix_app(db.pool());
    let created = upload(
        &app,
        &alice,
        &alice.path_id,
        &json!({"event_fields": ["type"]}),
    )
    .await;
    let id = created.json_value()["filter_id"]
        .as_str()
        .expect("id")
        .to_owned();

    let by_path = read(&app, &mallory, &alice.path_id, &id).await;
    let by_id = read(&app, &mallory, &mallory.path_id, &id).await;

    assert_matrix_error(&by_path, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_matrix_error(&by_id, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// An id nobody uploaded is 404 `M_NOT_FOUND`; one that is no number is 400 `M_INVALID_PARAM`.
#[tokio::test]
async fn an_unknown_filter_id_is_not_found() {
    let db = common::test_db().await;
    let alice = account(db.pool(), "filter_unknown").await;
    let app = matrix_app(db.pool());

    let unknown = read(&app, &alice, &alice.path_id, "987654321").await;
    let garbled = read(&app, &alice, &alice.path_id, "abc").await;

    assert_matrix_error(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_matrix_error(&garbled, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

/// A body that is no valid filter is 400 `M_BAD_JSON`, and is not stored.
#[tokio::test]
async fn an_invalid_filter_is_refused() {
    let db = common::test_db().await;
    let alice = account(db.pool(), "filter_invalid").await;
    let app = matrix_app(db.pool());

    let array = common::TestRequest::post(&filters_path(&alice.path_id))
        .bearer(&alice.token)
        .json(&json!([]))
        .send(&app)
        .await;
    assert_matrix_error(&array, StatusCode::BAD_REQUEST, "M_BAD_JSON");

    for bad in [
        json!({"room": {"timeline": {"limit": "many"}}}),
        json!({"event_format": "bogus"}),
    ] {
        let response = upload(&app, &alice, &alice.path_id, &bad).await;
        assert_matrix_error(&response, StatusCode::BAD_REQUEST, "M_BAD_JSON");
    }

    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_filters")
        .fetch_one(db.pool())
        .await
        .expect("count");
    assert_eq!(stored, 0, "nothing was stored");
}

/// A room or sender list entry that is no ID is 400 `M_INVALID_PARAM`, and is not stored.
#[tokio::test]
async fn a_filter_with_a_non_id_list_entry_is_refused() {
    let db = common::test_db().await;
    let alice = account(db.pool(), "filter_ids").await;
    let app = matrix_app(db.pool());

    for bad in [
        json!({"room": {"timeline": {"rooms": ["not_a_room_id"]}}}),
        json!({"room": {"state": {"not_rooms": ["not_a_room_id"]}}}),
        json!({"room": {"rooms": ["not_a_room_id"]}}),
        json!({"room": {"timeline": {"senders": ["not_a_sender_id"]}}}),
        json!({"presence": {"not_senders": ["not_a_sender_id"]}}),
    ] {
        let response = upload(&app, &alice, &alice.path_id, &bad).await;
        assert_matrix_error(&response, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    }
    let good = json!({"room": {"timeline": {"rooms": ["!a:x"], "senders": ["@b:x"]}}});
    let response = upload(&app, &alice, &alice.path_id, &good).await;
    common::assert_answer(&response, StatusCode::OK, "valid IDs");

    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_filters")
        .fetch_one(db.pool())
        .await
        .expect("count");
    assert_eq!(stored, 1, "only the valid filter was stored");
}

/// Both endpoints need a token: 401 `M_MISSING_TOKEN` without one.
#[tokio::test]
async fn the_endpoints_need_a_token() {
    let db = common::test_db().await;
    let alice = account(db.pool(), "filter_anon").await;
    let app = matrix_app(db.pool());
    let path = filters_path(&alice.path_id);

    let post = common::api_post(&app, None, &path, &json!({})).await;
    let get = common::api_get(&app, None, &format!("{path}/1")).await;

    assert_matrix_error(&post, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
    assert_matrix_error(&get, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}
