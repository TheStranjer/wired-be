//! Tests of the device management endpoints, through the real router.

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::router;
use crate::{
    matrix::uia::UiaSession,
    models::{
        matrix_account, matrix_device,
        matrix_pusher::{self, NewPusher},
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token, get_with_app},
        user::{self, NewUser, User},
    },
    state::AppState,
    test_fixtures::local_new,
    test_support::app_state,
    util::password::hash_password,
};

/// The password every fixture account with one has.
const PASSWORD: &str = "correct horse battery staple";

/// A fixture account: the user and the Matrix ID of the account.
struct Account {
    /// The `WiredBE` user.
    user: User,
    /// The account's Matrix user ID.
    matrix_id: String,
}

/// A local account called `nickname` with a Matrix localpart, and a password when `with_password`.
async fn account(pool: &PgPool, state: &AppState, nickname: &str, with_password: bool) -> Account {
    let password_hash =
        with_password.then(|| hash_password(PASSWORD).expect("the password hashes"));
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
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
    Account {
        user,
        matrix_id: format!("@{nickname}:{}", state.config.matrix.server_name),
    }
}

/// Gives `owner` the device `device_id` with a token, and returns the token string.
async fn sign_device(
    pool: &PgPool,
    owner: &Account,
    device_id: &str,
    display_name: Option<&str>,
) -> String {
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
            user_id: Some(owner.user.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let _device = matrix_device::upsert(pool, owner.user.id, device_id, display_name)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, owner.user.id, device_id, token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    token.token
}

/// Sends `method` `uri` with `token` and an optional JSON body to the device routes.
async fn call(
    state: &AppState,
    method: Method,
    uri: &str,
    token: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let payload = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(payload)
        .expect("the request is valid");
    let response = router()
        .with_state(state.clone())
        .oneshot(request)
        .await
        .expect("the router answers");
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

/// The `auth` body of a password attempt by `nickname` in `session`.
fn password_auth(nickname: &str, password: &str, session: &str) -> Value {
    json!({"auth": {
        "type": "m.login.password",
        "session": session,
        "identifier": {"type": "m.id.user", "user": nickname},
        "password": password,
    }})
}

/// Completes the password stage for `nickname` with `token` on `uri` and returns the final answer.
///
/// The first request, with no body, is the challenge that opens the session.
async fn delete_with_password(
    state: &AppState,
    uri: &str,
    token: &str,
    nickname: &str,
) -> (StatusCode, Value) {
    let (status, challenge) = call(state, Method::DELETE, uri, token, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{challenge}");
    let session = challenge["session"].as_str().expect("a session");
    let attempt = password_auth(nickname, PASSWORD, session);
    call(state, Method::DELETE, uri, token, Some(&attempt)).await
}

/// The users of the device-list stream's rows, oldest first.
async fn device_list_rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT user_id FROM matrix_device_list_stream ORDER BY stream_id")
        .fetch_all(pool)
        .await
        .expect("the stream reads")
}

/// Everything stored for one device besides its row: keys, inbox rows and pushers.
const LEFTOVERS_SQL: &str = "SELECT
    (SELECT count(*) FROM matrix_device_keys WHERE user_id = $1 AND device_id = $2)
  + (SELECT count(*) FROM matrix_one_time_keys WHERE user_id = $1 AND device_id = $2)
  + (SELECT count(*) FROM matrix_fallback_keys WHERE user_id = $1 AND device_id = $2)
  + (SELECT count(*) FROM matrix_device_inbox WHERE user_id = $1 AND device_id = $2)
  + (SELECT count(*) FROM matrix_pushers WHERE user_id = $1 AND device_id = $2)";

/// Stores one row of each kind for the device, so [`leftovers`] counts five.
async fn give_belongings(pool: &PgPool, user_id: Uuid, device_id: &str) {
    let key = json!({"key": "value"});
    for sql in [
        "INSERT INTO matrix_device_keys (user_id, device_id, key_json) VALUES ($1, $2, $3)",
        "INSERT INTO matrix_one_time_keys (user_id, device_id, algorithm, key_id, key_json)
           VALUES ($1, $2, 'signed_curve25519', 'AAAA', $3)",
        "INSERT INTO matrix_fallback_keys (user_id, device_id, algorithm, key_id, key_json)
           VALUES ($1, $2, 'signed_curve25519', 'BBBB', $3)",
        "INSERT INTO matrix_device_inbox (user_id, device_id, message_json) VALUES ($1, $2, $3)",
    ] {
        sqlx::query(sql)
            .bind(user_id)
            .bind(device_id)
            .bind(&key)
            .execute(pool)
            .await
            .map(drop)
            .expect("the row inserts");
    }
    matrix_pusher::set(
        pool,
        user_id,
        &NewPusher {
            app_id: "app.test",
            pushkey: device_id,
            kind: "http",
            app_display_name: "Test App",
            device_display_name: "Phone",
            profile_tag: None,
            lang: "en",
            data: &json!({"url": "https://push.example/_matrix/push/v1/notify"}),
            device_id,
        },
        false,
    )
    .await
    .expect("the pusher stores");
}

/// How many belongings [`give_belongings`] stored that the device still has.
async fn leftovers(pool: &PgPool, user_id: Uuid, device_id: &str) -> i64 {
    sqlx::query_scalar(LEFTOVERS_SQL)
        .bind(user_id)
        .bind(device_id)
        .fetch_one(pool)
        .await
        .expect("the belongings count")
}

/// Whether `token` is still a stored access token.
async fn token_exists(pool: &PgPool, token: &str) -> bool {
    get_with_app(pool, token)
        .await
        .expect("the lookup works")
        .is_some()
}

/// The ids of the devices `GET /v3/devices` lists for `token`, sorted.
async fn listed_ids(state: &AppState, token: &str) -> Vec<String> {
    let (status, body) = call(state, Method::GET, "/v3/devices", token, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut ids: Vec<String> = body["devices"]
        .as_array()
        .expect("a devices array")
        .iter()
        .map(|device| device["device_id"].as_str().expect("an id").to_owned())
        .collect();
    ids.sort();
    ids
}

/// The list holds the caller's devices with their names, and nobody else's.
#[tokio::test]
async fn listing_gives_the_callers_devices_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let bob = account(db.pool(), &state, "bob", true).await;
    let phone = sign_device(db.pool(), &alice, "PHONE", Some("Alice's phone")).await;
    let _laptop = sign_device(db.pool(), &alice, "LAPTOP", None).await;
    let _bobs = sign_device(db.pool(), &bob, "BOBS", None).await;

    let (status, body) = call(&state, Method::GET, "/v3/devices", &phone, None).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(listed_ids(&state, &phone).await, ["LAPTOP", "PHONE"]);
    let devices = body["devices"].as_array().expect("a devices array");
    let named = devices
        .iter()
        .find(|device| device["device_id"] == "PHONE")
        .expect("the phone is listed");
    assert_eq!(named["display_name"], "Alice's phone", "{named}");
    let unnamed = devices
        .iter()
        .find(|device| device["device_id"] == "LAPTOP")
        .expect("the laptop is listed");
    assert!(unnamed.get("display_name").is_none(), "{unnamed}");
}

/// A device is read by its id, with the last-seen fields once it has them.
#[tokio::test]
async fn getting_an_own_device_answers_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let token = sign_device(db.pool(), &alice, "PHONE", Some("Alice's phone")).await;
    let seen = chrono::DateTime::from_timestamp_millis(chrono::Utc::now().timestamp_millis())
        .expect("the time is in range");
    sqlx::query(
        "UPDATE matrix_devices SET last_seen_ts = $1, last_seen_ip = '192.0.2.9'
          WHERE user_id = $2",
    )
    .bind(seen)
    .bind(alice.user.id)
    .execute(db.pool())
    .await
    .map(drop)
    .expect("the device updates");

    let (status, body) = call(&state, Method::GET, "/v3/devices/PHONE", &token, None).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "device_id": "PHONE",
            "display_name": "Alice's phone",
            "last_seen_ip": "192.0.2.9",
            "last_seen_ts": seen.timestamp_millis(),
        })
    );
}

/// Another account's device and an unknown one are both 404.
#[tokio::test]
async fn getting_someone_elses_or_an_unknown_device_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let bob = account(db.pool(), &state, "bob", true).await;
    let token = sign_device(db.pool(), &alice, "PHONE", None).await;
    let _bobs = sign_device(db.pool(), &bob, "BOBS", Some("Bob's")).await;

    for id in ["BOBS", "NOPE"] {
        let uri = format!("/v3/devices/{id}");
        let (status, body) = call(&state, Method::GET, &uri, &token, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
        assert_eq!(body["errcode"], "M_NOT_FOUND", "{id}: {body}");
    }
    let (status, _body) = call(&state, Method::GET, "/v3/devices/PHONE", "bad-token", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no token, no devices");
}

/// A new display name is stored and is a device-list change; the same one is not.
#[tokio::test]
async fn renaming_sets_the_name_and_marks_the_device_list_changed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let token = sign_device(db.pool(), &alice, "PHONE", Some("Old")).await;
    assert!(
        device_list_rows(db.pool()).await.is_empty(),
        "no changes yet"
    );

    let rename = json!({"display_name": "Laptop"});
    let (status, body) = call(
        &state,
        Method::PUT,
        "/v3/devices/PHONE",
        &token,
        Some(&rename),
    )
    .await;
    assert_eq!((status, body), (StatusCode::OK, json!({})), "renamed");
    let stored = matrix_device::get(db.pool(), alice.user.id, "PHONE")
        .await
        .expect("the device reads")
        .expect("the device exists");
    assert_eq!(
        stored.display_name.as_deref(),
        Some("Laptop"),
        "the new name"
    );
    assert_eq!(
        device_list_rows(db.pool()).await,
        std::slice::from_ref(&alice.matrix_id),
        "one change"
    );

    let (again, _again_body) = call(
        &state,
        Method::PUT,
        "/v3/devices/PHONE",
        &token,
        Some(&rename),
    )
    .await;
    assert_eq!(again, StatusCode::OK, "the same name again");
    let (empty, _empty_body) = call(
        &state,
        Method::PUT,
        "/v3/devices/PHONE",
        &token,
        Some(&json!({})),
    )
    .await;
    assert_eq!(empty, StatusCode::OK, "no name at all");
    assert_eq!(
        device_list_rows(db.pool()).await.len(),
        1,
        "neither is a change"
    );
}

/// A rename refuses another account's device, an unknown one and a name that is too long.
#[tokio::test]
async fn renaming_refuses_foreign_unknown_and_overlong() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let bob = account(db.pool(), &state, "bob", true).await;
    let token = sign_device(db.pool(), &alice, "PHONE", Some("Mine")).await;
    let _bobs = sign_device(db.pool(), &bob, "BOBS", Some("Bob's")).await;
    let rename = json!({"display_name": "Hijacked"});

    for id in ["BOBS", "NOPE"] {
        let uri = format!("/v3/devices/{id}");
        let (status, body) = call(&state, Method::PUT, &uri, &token, Some(&rename)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
        assert_eq!(body["errcode"], "M_NOT_FOUND", "{id}: {body}");
    }
    let long = json!({"display_name": "x".repeat(101)});
    let (status, body) = call(
        &state,
        Method::PUT,
        "/v3/devices/PHONE",
        &token,
        Some(&long),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_TOO_LARGE", "{body}");

    let theirs = matrix_device::get(db.pool(), bob.user.id, "BOBS")
        .await
        .expect("the device reads")
        .expect("the device exists");
    assert_eq!(theirs.display_name.as_deref(), Some("Bob's"), "bob's name");
    assert!(device_list_rows(db.pool()).await.is_empty(), "no change");
}

/// Deleting asks for the password; with it the token, keys, inbox and pushers go.
#[tokio::test]
async fn deleting_a_device_needs_the_password_and_cleans_up() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let phone = sign_device(db.pool(), &alice, "PHONE", None).await;
    let laptop = sign_device(db.pool(), &alice, "LAPTOP", None).await;
    give_belongings(db.pool(), alice.user.id, "LAPTOP").await;
    give_belongings(db.pool(), alice.user.id, "PHONE").await;
    assert_eq!(leftovers(db.pool(), alice.user.id, "LAPTOP").await, 5);

    let (status, challenge) =
        call(&state, Method::DELETE, "/v3/devices/LAPTOP", &phone, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{challenge}");
    assert_eq!(
        challenge["flows"],
        json!([{"stages": ["m.login.password"]}]),
        "the password flow"
    );
    let session = challenge["session"].as_str().expect("a session").to_owned();
    assert!(
        token_exists(db.pool(), &laptop).await,
        "nothing is deleted yet"
    );

    let wrong = password_auth("alice", "not the password", &session);
    let (refused_status, refused) = call(
        &state,
        Method::DELETE,
        "/v3/devices/LAPTOP",
        &phone,
        Some(&wrong),
    )
    .await;
    assert_eq!(refused_status, StatusCode::UNAUTHORIZED, "{refused}");
    assert_eq!(refused["errcode"], "M_FORBIDDEN", "{refused}");
    assert_eq!(
        leftovers(db.pool(), alice.user.id, "LAPTOP").await,
        5,
        "kept"
    );

    let right = password_auth("alice", PASSWORD, &session);
    let (deleted_status, body) = call(
        &state,
        Method::DELETE,
        "/v3/devices/LAPTOP",
        &phone,
        Some(&right),
    )
    .await;

    assert_eq!(
        (deleted_status, body),
        (StatusCode::OK, json!({})),
        "deleted"
    );
    assert!(
        !token_exists(db.pool(), &laptop).await,
        "the token is revoked"
    );
    assert!(
        token_exists(db.pool(), &phone).await,
        "the other token stays"
    );
    assert_laptop_cleaned_up(&state, &alice, &phone, &session).await;
}

/// Asserts the laptop's belongings are gone, the phone's are not, and the session is used up.
async fn assert_laptop_cleaned_up(state: &AppState, alice: &Account, phone: &str, session: &str) {
    let pool = &state.db;
    assert_eq!(
        leftovers(pool, alice.user.id, "LAPTOP").await,
        0,
        "all gone"
    );
    assert_eq!(
        leftovers(pool, alice.user.id, "PHONE").await,
        5,
        "untouched"
    );
    assert_eq!(listed_ids(state, phone).await, ["PHONE"], "one device left");
    assert_eq!(
        device_list_rows(pool).await,
        std::slice::from_ref(&alice.matrix_id),
        "the deletion is a device-list change"
    );
    let used = UiaSession::get(pool, session, chrono::Utc::now())
        .await
        .expect("the session reads");
    assert!(used.is_none(), "the session is used up");
}

/// A device the caller does not have is skipped once the authentication is done.
#[tokio::test]
async fn deleting_someone_elses_device_changes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let bob = account(db.pool(), &state, "bob", true).await;
    let phone = sign_device(db.pool(), &alice, "PHONE", None).await;
    let bobs = sign_device(db.pool(), &bob, "BOBS", None).await;

    let (status, body) = delete_with_password(&state, "/v3/devices/BOBS", &phone, "alice").await;

    assert_eq!(
        (status, body),
        (StatusCode::OK, json!({})),
        "nothing to delete"
    );
    assert!(token_exists(db.pool(), &bobs).await, "bob's token stays");
    assert_eq!(
        listed_ids(&state, &bobs).await,
        ["BOBS"],
        "bob's device stays"
    );
    assert!(device_list_rows(db.pool()).await.is_empty(), "no change");
}

/// An account with no password cannot pass UIA and is pointed to account management.
#[tokio::test]
async fn an_account_without_a_password_is_sent_to_account_management() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let carol = account(db.pool(), &state, "carol", false).await;
    let phone = sign_device(db.pool(), &carol, "PHONE", None).await;
    let laptop = sign_device(db.pool(), &carol, "LAPTOP", None).await;

    let (single, one) = call(&state, Method::DELETE, "/v3/devices/LAPTOP", &phone, None).await;
    let bulk_body = json!({"devices": ["LAPTOP"]});
    let (bulk, many) = call(
        &state,
        Method::POST,
        "/v3/delete_devices",
        &phone,
        Some(&bulk_body),
    )
    .await;

    for (status, body) in [(single, one), (bulk, many)] {
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(
            body["flows"],
            json!([{"stages": ["m.login.password"]}]),
            "{body}"
        );
        assert!(
            body["msg"]
                .as_str()
                .is_some_and(|msg| msg.contains("/matrix/account?action=org.matrix.")),
            "{body}"
        );
    }
    assert!(
        token_exists(db.pool(), &laptop).await,
        "nothing was deleted"
    );
    assert_eq!(listed_ids(&state, &phone).await, ["LAPTOP", "PHONE"]);
}

/// `POST /v3/delete_devices` deletes every listed device of the caller after UIA.
#[tokio::test]
async fn bulk_delete_removes_the_listed_devices() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let phone = sign_device(db.pool(), &alice, "PHONE", None).await;
    let laptop = sign_device(db.pool(), &alice, "LAPTOP", None).await;
    let tablet = sign_device(db.pool(), &alice, "TABLET", None).await;
    give_belongings(db.pool(), alice.user.id, "LAPTOP").await;
    give_belongings(db.pool(), alice.user.id, "TABLET").await;
    let body = json!({"devices": ["LAPTOP", "TABLET", "NOPE"]});

    let (status, challenge) = call(
        &state,
        Method::POST,
        "/v3/delete_devices",
        &phone,
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{challenge}");
    assert_eq!(listed_ids(&state, &phone).await.len(), 3, "still three");
    let session = challenge["session"].as_str().expect("a session");
    let mut attempt = password_auth("alice", PASSWORD, session);
    attempt["devices"] = body["devices"].clone();

    let (answer_status, answer) = call(
        &state,
        Method::POST,
        "/v3/delete_devices",
        &phone,
        Some(&attempt),
    )
    .await;

    assert_eq!(
        (answer_status, answer),
        (StatusCode::OK, json!({})),
        "deleted"
    );
    assert_eq!(
        listed_ids(&state, &phone).await,
        ["PHONE"],
        "only the phone is left"
    );
    for token in [&laptop, &tablet] {
        assert!(!token_exists(db.pool(), token).await, "revoked");
    }
    for device in ["LAPTOP", "TABLET"] {
        assert_eq!(
            leftovers(db.pool(), alice.user.id, device).await,
            0,
            "{device}"
        );
    }
    assert_eq!(
        device_list_rows(db.pool()).await.len(),
        2,
        "each deleted device is a change"
    );
}

/// A bulk delete without a list of device ids is a bad request, before any challenge.
#[tokio::test]
async fn bulk_delete_needs_a_list_of_ids() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let phone = sign_device(db.pool(), &alice, "PHONE", None).await;

    for (body, errcode) in [
        (json!({}), "M_MISSING_PARAM"),
        (json!({"devices": "PHONE"}), "M_BAD_JSON"),
        (json!({"devices": [1]}), "M_BAD_JSON"),
    ] {
        let (status, answer) = call(
            &state,
            Method::POST,
            "/v3/delete_devices",
            &phone,
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {answer}");
        assert_eq!(answer["errcode"], errcode, "{body}: {answer}");
    }
    assert_eq!(
        listed_ids(&state, &phone).await,
        ["PHONE"],
        "nothing deleted"
    );
}

/// The caller may delete the device it is using; its token stops working.
#[tokio::test]
async fn deleting_the_current_device_revokes_the_callers_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let phone = sign_device(db.pool(), &alice, "PHONE", None).await;

    let (status, body) = delete_with_password(&state, "/v3/devices/PHONE", &phone, "alice").await;

    assert_eq!((status, body), (StatusCode::OK, json!({})), "deleted");
    let (after, answer) = call(&state, Method::GET, "/v3/devices", &phone, None).await;
    assert_eq!(after, StatusCode::UNAUTHORIZED, "{answer}");
    assert_eq!(answer["errcode"], "M_UNKNOWN_TOKEN", "{answer}");
}

/// A password attempt naming another user is 403 `M_FORBIDDEN` and deletes nothing.
#[tokio::test]
async fn deleting_with_another_users_name_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), &state, "alice", true).await;
    let _bob = account(db.pool(), &state, "bob", true).await;
    let phone = sign_device(db.pool(), &alice, "PHONE", None).await;
    let _laptop = sign_device(db.pool(), &alice, "LAPTOP", None).await;
    let (status, challenge) =
        call(&state, Method::DELETE, "/v3/devices/LAPTOP", &phone, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{challenge}");
    let session = challenge["session"].as_str().expect("a session");

    let attempt = password_auth("bob", PASSWORD, session);
    let (refused, body) = call(
        &state,
        Method::DELETE,
        "/v3/devices/LAPTOP",
        &phone,
        Some(&attempt),
    )
    .await;

    assert_eq!(refused, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
    assert!(body.get("flows").is_none(), "not a challenge: {body}");
    assert_eq!(listed_ids(&state, &phone).await, ["LAPTOP", "PHONE"]);
    let own = password_auth("alice", PASSWORD, session);
    let (deleted, answer) = call(
        &state,
        Method::DELETE,
        "/v3/devices/LAPTOP",
        &phone,
        Some(&own),
    )
    .await;
    assert_eq!(deleted, StatusCode::OK, "{answer}");
}
