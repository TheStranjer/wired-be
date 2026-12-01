//! Tests of the account endpoints, through the area's own router.

use axum::{
    body::Body,
    http::{
        Method, Request, StatusCode,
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
    matrix::room_version::capabilities_room_versions,
    models::{
        matrix_account, matrix_device,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{self, NewToken, create_token},
        user::{self, NewUser, User},
    },
    oauth::matrix_scopes,
    protocols::{
        events::AccountEvent,
        fixture::{Recorded, recorded_for},
    },
    state::AppState,
    test_fixtures::local_new,
    test_support::{app_state, app_state_with, app_state_with_fixture},
    util::password::{hash_password, verify_password},
};

/// The password the fixture accounts have.
const OLD_PASSWORD: &str = "old horse battery staple";
/// The password the changes set.
const NEW_PASSWORD: &str = "new horse battery staple";

/// A Matrix-capable account with a device and a token.
struct Signed {
    /// The account.
    user: User,
    /// The Matrix user ID of the account.
    user_id: String,
    /// The `Authorization` header value of its token.
    bearer: String,
    /// The row id of its token.
    token_id: Uuid,
}

/// Sends one request to the account router, reporting status and JSON body.
async fn send(
    state: &AppState,
    method: Method,
    path: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(value) = bearer {
        builder = builder.header(AUTHORIZATION, value);
    }
    if body.is_some() {
        builder = builder.header(CONTENT_TYPE, "application/json");
    }
    let payload = body.map_or_else(Body::empty, |json| Body::from(json.to_string()));
    let response = router()
        .with_state(state.clone())
        .oneshot(builder.body(payload).expect("a request"))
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

/// An access token of `user_id` with `scopes`, as its string and row id.
async fn issue_token(pool: &PgPool, user_id: Uuid, scopes: &str) -> (String, Uuid) {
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
            user_id: Some(user_id),
            app_id: app.id,
            scopes: scopes.to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    (token.token, token.id)
}

/// Binds a new token to the device `device_id` of `user_id`, returning the token's row id.
async fn add_device(pool: &PgPool, user_id: Uuid, device_id: &str) -> Uuid {
    let (_token, token_id) = issue_token(pool, user_id, "read").await;
    let _device = matrix_device::upsert(pool, user_id, device_id, None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user_id, device_id, token_id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    token_id
}

/// A user named `nickname` with a Matrix identity, the device `DEVICE1` and its token.
///
/// The password is [`OLD_PASSWORD`] unless `with_password` is false.
async fn signed(pool: &PgPool, state: &AppState, nickname: &str, with_password: bool) -> Signed {
    let password_hash = with_password.then(|| hash_password(OLD_PASSWORD).expect("hash"));
    let user = user::insert(
        pool,
        &NewUser {
            password_hash,
            ..local_new(nickname)
        },
    )
    .await
    .expect("the user inserts");
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let (token, token_id) = issue_token(pool, user.id, "read").await;
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token_id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        user,
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
        bearer: format!("Bearer {token}"),
        token_id,
    }
}

/// The `auth` member of a password stage in `session`, or in none.
fn password_auth(password: &str, session: Option<&str>) -> Value {
    let mut auth = json!({"type": "m.login.password", "password": password});
    if let (Some(id), Some(fields)) = (session, auth.as_object_mut()) {
        let _previous = fields.insert("session".to_owned(), json!(id));
    }
    auth
}

/// Asserts a status and, for an error, its `errcode`.
fn assert_error(result: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(result.0, status, "status of {}", result.1);
    assert_eq!(result.1["errcode"], errcode, "errcode of {}", result.1);
}

/// The stored row of `user_id`.
async fn stored(pool: &PgPool, user_id: Uuid) -> User {
    user::get_by_id(pool, user_id)
        .await
        .expect("read")
        .expect("the row exists")
}

/// How many tokens with row id `token_id` exist.
async fn token_rows(pool: &PgPool, token_id: Uuid) -> usize {
    usize::from(
        oauth_token::get_by_id(pool, token_id)
            .await
            .expect("read")
            .is_some(),
    )
}

/// The device ids of `user_id`, oldest first.
async fn device_ids(pool: &PgPool, user_id: Uuid) -> Vec<String> {
    matrix_device::list_for_user(pool, user_id)
        .await
        .expect("list")
        .into_iter()
        .map(|device| device.device_id)
        .collect()
}

#[tokio::test]
async fn whoami_names_the_caller_and_the_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_whoami", true).await;

    let result = send(
        &state,
        Method::GET,
        "/v3/account/whoami",
        Some(&who.bearer),
        None,
    )
    .await;

    assert_eq!(
        result,
        (
            StatusCode::OK,
            json!({"user_id": who.user_id, "device_id": "DEVICE1", "is_guest": false})
        ),
        "whoami"
    );
}

#[tokio::test]
async fn the_endpoints_need_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    for (method, path) in [
        (Method::GET, "/v3/account/whoami"),
        (Method::GET, "/v3/capabilities"),
        (Method::POST, "/v3/account/password"),
        (Method::POST, "/v3/account/deactivate"),
        (Method::GET, "/v3/account/3pid"),
        (Method::POST, "/v3/account/3pid/add"),
    ] {
        let body = json!({});
        let result = send(&state, method.clone(), path, None, Some(&body)).await;
        assert_error(&result, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
    }
}

#[tokio::test]
async fn the_capabilities_document_lists_what_the_server_allows() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_caps", true).await;

    let result = send(
        &state,
        Method::GET,
        "/v3/capabilities",
        Some(&who.bearer),
        None,
    )
    .await;

    assert_eq!(
        result,
        (
            StatusCode::OK,
            json!({"capabilities": {
                "m.change_password": {"enabled": true},
                "m.room_versions": capabilities_room_versions(),
                "m.set_displayname": {"enabled": true},
                "m.set_avatar_url": {"enabled": true},
                "m.3pid_changes": {"enabled": false},
                "m.get_login_token": {"enabled": false},
                "m.preview_url": {"enabled": true},
            }})
        ),
        "capabilities"
    );
}

#[tokio::test]
async fn an_account_without_a_password_cannot_change_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_nopass", false).await;

    let caps = send(
        &state,
        Method::GET,
        "/v3/capabilities",
        Some(&who.bearer),
        None,
    )
    .await;
    assert_eq!(
        caps.1["capabilities"]["m.change_password"],
        json!({"enabled": false}),
        "the capability is off"
    );

    let body = json!({"new_password": NEW_PASSWORD});
    let change = send(
        &state,
        Method::POST,
        "/v3/account/password",
        Some(&who.bearer),
        Some(&body),
    )
    .await;
    assert_error(&change, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    let deactivate = send(
        &state,
        Method::POST,
        "/v3/account/deactivate",
        Some(&who.bearer),
        Some(&json!({})),
    )
    .await;
    assert_error(&deactivate, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert!(
        stored(db.pool(), who.user.id).await.is_active.get(),
        "nothing was deactivated"
    );
}

#[tokio::test]
async fn a_password_change_is_challenged_then_succeeds_and_signs_out_the_others() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_pass", true).await;
    let other_token = add_device(db.pool(), who.user.id, "DEVICE2").await;
    let (_scoped, scoped_id) = issue_token(db.pool(), who.user.id, matrix_scopes::API).await;
    let (_mastodon, mastodon_id) = issue_token(db.pool(), who.user.id, "read write").await;
    let path = "/v3/account/password";

    let challenge = send(
        &state,
        Method::POST,
        path,
        Some(&who.bearer),
        Some(&json!({"new_password": NEW_PASSWORD})),
    )
    .await;
    assert_eq!(challenge.0, StatusCode::UNAUTHORIZED, "challenged");
    assert_eq!(
        challenge.1["flows"],
        json!([{"stages": ["m.login.password"]}]),
        "the flow"
    );
    let session = challenge.1["session"].as_str().expect("a session");
    assert!(
        verify_password(
            OLD_PASSWORD,
            stored(db.pool(), who.user.id)
                .await
                .password_hash
                .as_deref()
                .expect("hash")
        ),
        "the password did not change yet"
    );

    let body = json!({
        "new_password": NEW_PASSWORD,
        "auth": password_auth(OLD_PASSWORD, Some(session)),
    });
    let done = send(&state, Method::POST, path, Some(&who.bearer), Some(&body)).await;

    assert_eq!(done, (StatusCode::OK, json!({})), "changed");
    let hash = stored(db.pool(), who.user.id).await.password_hash;
    assert!(
        verify_password(NEW_PASSWORD, hash.as_deref().expect("hash")),
        "the new password is stored"
    );
    assert_eq!(
        token_rows(db.pool(), who.token_id).await,
        1,
        "caller's token"
    );
    assert_eq!(token_rows(db.pool(), other_token).await, 0, "device token");
    assert_eq!(token_rows(db.pool(), scoped_id).await, 0, "Matrix token");
    assert_eq!(token_rows(db.pool(), mastodon_id).await, 1, "other token");
    assert_eq!(
        device_ids(db.pool(), who.user.id).await,
        ["DEVICE1"],
        "only the caller's device is left"
    );
    let again = send(&state, Method::POST, path, Some(&who.bearer), Some(&body)).await;
    assert_error(&again, StatusCode::BAD_REQUEST, "M_UNKNOWN");
}

#[tokio::test]
async fn logout_devices_false_keeps_the_other_devices() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_keep", true).await;
    let other_token = add_device(db.pool(), who.user.id, "DEVICE2").await;

    let body = json!({
        "new_password": NEW_PASSWORD,
        "logout_devices": false,
        "auth": password_auth(OLD_PASSWORD, None),
    });
    let done = send(
        &state,
        Method::POST,
        "/v3/account/password",
        Some(&who.bearer),
        Some(&body),
    )
    .await;

    assert_eq!(done, (StatusCode::OK, json!({})), "changed");
    assert_eq!(token_rows(db.pool(), other_token).await, 1, "device token");
    assert_eq!(
        device_ids(db.pool(), who.user.id).await,
        ["DEVICE1", "DEVICE2"],
        "both devices are left"
    );
    let hash = stored(db.pool(), who.user.id).await.password_hash;
    assert!(
        verify_password(NEW_PASSWORD, hash.as_deref().expect("hash")),
        "the new password is stored"
    );
}

#[tokio::test]
async fn a_wrong_password_or_a_bad_new_one_changes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_bad", true).await;
    let path = "/v3/account/password";

    let wrong = json!({
        "new_password": NEW_PASSWORD,
        "auth": password_auth("not the password", None),
    });
    let refused = send(&state, Method::POST, path, Some(&who.bearer), Some(&wrong)).await;
    assert_error(&refused, StatusCode::UNAUTHORIZED, "M_FORBIDDEN");

    let weak = json!({"new_password": "short", "auth": password_auth(OLD_PASSWORD, None)});
    let too_short = send(&state, Method::POST, path, Some(&who.bearer), Some(&weak)).await;
    assert_error(&too_short, StatusCode::BAD_REQUEST, "M_WEAK_PASSWORD");

    let none = json!({"auth": password_auth(OLD_PASSWORD, None)});
    let missing = send(&state, Method::POST, path, Some(&who.bearer), Some(&none)).await;
    assert_error(&missing, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");

    let bad = json!({"new_password": 7});
    let malformed = send(&state, Method::POST, path, Some(&who.bearer), Some(&bad)).await;
    assert_error(&malformed, StatusCode::BAD_REQUEST, "M_BAD_JSON");

    let hash = stored(db.pool(), who.user.id).await.password_hash;
    assert!(
        verify_password(OLD_PASSWORD, hash.as_deref().expect("hash")),
        "the password is unchanged"
    );
}

#[tokio::test]
async fn a_password_change_tells_the_protocols() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state_with_fixture(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_events", true).await;

    let body = json!({
        "new_password": NEW_PASSWORD,
        "auth": password_auth(OLD_PASSWORD, None),
    });
    let done = send(
        &state,
        Method::POST,
        "/v3/account/password",
        Some(&who.bearer),
        Some(&body),
    )
    .await;

    assert_eq!(done.0, StatusCode::OK, "changed: {}", done.1);
    assert_eq!(
        recorded_for(who.user.id),
        vec![
            Recorded::PasswordChangedInTx,
            Recorded::Event(AccountEvent::PasswordChanged),
        ],
        "the fixture protocol heard the change"
    );
}

#[tokio::test]
async fn a_deactivation_is_challenged_then_refuses_the_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_gone", true).await;
    let path = "/v3/account/deactivate";

    let challenge = send(
        &state,
        Method::POST,
        path,
        Some(&who.bearer),
        Some(&json!({})),
    )
    .await;
    assert_eq!(challenge.0, StatusCode::UNAUTHORIZED, "challenged");
    assert_eq!(
        challenge.1["flows"],
        json!([{"stages": ["m.login.password"]}]),
        "the flow"
    );
    assert!(
        stored(db.pool(), who.user.id).await.is_active.get(),
        "still active"
    );
    let session = challenge.1["session"].as_str().expect("a session");

    let body = json!({"auth": password_auth(OLD_PASSWORD, Some(session))});
    let done = send(&state, Method::POST, path, Some(&who.bearer), Some(&body)).await;

    assert_eq!(
        done,
        (
            StatusCode::OK,
            json!({"id_server_unbind_result": "no-support"})
        ),
        "deactivated"
    );
    let account = matrix_account::get(db.pool(), who.user.id)
        .await
        .expect("read")
        .expect("the Matrix row stays");
    assert!(account.deactivated_at.is_some(), "deactivated_at is set");
    assert!(!account.erased, "not erased without the flag");
    let row = stored(db.pool(), who.user.id).await;
    assert!(!row.is_active.get(), "the account is inactive");
    assert!(row.deleted_at.is_some(), "the deletion started");
    assert!(
        device_ids(db.pool(), who.user.id).await.is_empty(),
        "no devices are left"
    );
    let refused = send(
        &state,
        Method::GET,
        "/v3/account/whoami",
        Some(&who.bearer),
        None,
    )
    .await;
    assert_eq!(refused.0, StatusCode::UNAUTHORIZED, "the token is refused");
}

#[tokio::test]
async fn erase_sets_the_erased_flag() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_erase", true).await;

    let body = json!({"erase": true, "auth": password_auth(OLD_PASSWORD, None)});
    let done = send(
        &state,
        Method::POST,
        "/v3/account/deactivate",
        Some(&who.bearer),
        Some(&body),
    )
    .await;

    assert_eq!(done.0, StatusCode::OK, "deactivated: {}", done.1);
    let account = matrix_account::get(db.pool(), who.user.id)
        .await
        .expect("read")
        .expect("the Matrix row stays");
    assert!(account.erased, "erased");
    assert!(account.deactivated_at.is_some(), "deactivated_at is set");
}

#[tokio::test]
async fn a_wrong_password_does_not_deactivate() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_stay", true).await;

    let body = json!({"auth": password_auth("not the password", None)});
    let refused = send(
        &state,
        Method::POST,
        "/v3/account/deactivate",
        Some(&who.bearer),
        Some(&body),
    )
    .await;

    assert_error(&refused, StatusCode::UNAUTHORIZED, "M_FORBIDDEN");
    assert!(
        stored(db.pool(), who.user.id).await.is_active.get(),
        "still active"
    );
    let account = matrix_account::get(db.pool(), who.user.id)
        .await
        .expect("read")
        .expect("row");
    assert!(account.deactivated_at.is_none(), "not deactivated");
}

#[tokio::test]
async fn deactivation_follows_the_instance_setting() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state_with(db.pool(), |config| {
        config.allow_account_deletion = crate::config::Toggle::new(false);
    });
    let who = signed(db.pool(), &state, "matrix_acct_locked", true).await;

    let body = json!({"auth": password_auth(OLD_PASSWORD, None)});
    let refused = send(
        &state,
        Method::POST,
        "/v3/account/deactivate",
        Some(&who.bearer),
        Some(&body),
    )
    .await;

    assert_error(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert!(
        stored(db.pool(), who.user.id).await.is_active.get(),
        "still active"
    );
}

#[tokio::test]
async fn the_third_party_identifiers_are_empty_and_read_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_acct_3pid", true).await;

    let listed = send(
        &state,
        Method::GET,
        "/v3/account/3pid",
        Some(&who.bearer),
        None,
    )
    .await;
    assert_eq!(listed, (StatusCode::OK, json!({"threepids": []})), "list");

    let body = json!({"client_secret": "secret", "sid": "1"});
    for (method, path) in [
        (Method::POST, "/v3/account/3pid"),
        (Method::DELETE, "/v3/account/3pid"),
        (Method::POST, "/v3/account/3pid/add"),
        (Method::POST, "/v3/account/3pid/bind"),
        (Method::POST, "/v3/account/3pid/delete"),
        (Method::POST, "/v3/account/3pid/unbind"),
    ] {
        let result = send(&state, method, path, Some(&who.bearer), Some(&body)).await;
        assert_error(&result, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    }
}
