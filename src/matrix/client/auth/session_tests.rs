//! Tests of the password login, logout and refresh endpoints, through the real router.

use std::{net::SocketAddr, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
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
    config::{Config, OauthProvider, Toggle},
    models::{
        matrix_account, matrix_device,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token, get_with_app},
        user::{
            self, NewUser, User,
            mfa::{self, MfaSettings},
        },
    },
    rate_limit::RateLimit,
    state::AppState,
    test_fixtures::local_new,
    test_support::{app_state, app_state_with, lazy_state},
    util::password::hash_password,
};

/// The password every fixture account has.
const PASSWORD: &str = "correct horse battery staple";

/// Sends `method` `path` (under `/_matrix/client`) to the auth router and reads the answer.
async fn send(
    state: &AppState,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let app = Router::new()
        .nest("/_matrix/client", router(state))
        .with_state(state.clone());
    let peer: SocketAddr = "192.0.2.7:4000".parse().expect("the peer parses");
    let mut builder = Request::builder()
        .method(method)
        .uri(format!("/_matrix/client{path}"))
        .extension(ConnectInfo(peer));
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let payload = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
    let request = builder
        .header(CONTENT_TYPE, "application/json")
        .body(payload)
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

/// `POST /v3/login` with `body`.
async fn post_login(state: &AppState, body: &Value) -> (StatusCode, Value) {
    send(state, Method::POST, "/v3/login", None, Some(body)).await
}

/// A password login body for the account `user`, with the extra members of `extra`.
fn login_body(user: &str, password: &str, extra: &Value) -> Value {
    let mut body = json!({
        "type": "m.login.password",
        "identifier": {"type": "m.id.user", "user": user},
        "password": password,
    });
    if let (Some(fields), Some(more)) = (body.as_object_mut(), extra.as_object()) {
        fields.extend(more.clone());
    }
    body
}

/// A local account called `nickname` with a password and the Matrix localpart `nickname`.
async fn account(pool: &PgPool, nickname: &str) -> User {
    let created = user::insert(
        pool,
        &NewUser {
            email: Some(format!("{nickname}@example.org")),
            password_hash: Some(hash_password(PASSWORD).expect("the password hashes")),
            ..local_new(nickname)
        },
    )
    .await
    .expect("the user inserts");
    let wrote = matrix_account::insert_new(pool, created.id, nickname)
        .await
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
    created
}

/// Logs `nickname` in as the extra members of `extra` say and returns the 200 body.
async fn log_in(state: &AppState, nickname: &str, extra: &Value) -> Value {
    let (status, body) = post_login(state, &login_body(nickname, PASSWORD, extra)).await;
    assert_eq!(status, StatusCode::OK, "login answered {body}");
    body
}

/// The string member `key` of `body`.
fn text<'a>(body: &'a Value, key: &str) -> &'a str {
    body[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is a string in {body}"))
}

/// How many tokens `user_id` holds.
async fn token_count(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM oauth_tokens WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("the tokens count")
}

/// Whether the access token `token` is still a stored token.
async fn token_exists(pool: &PgPool, token: &str) -> bool {
    get_with_app(pool, token)
        .await
        .expect("the lookup works")
        .is_some()
}

/// The flows of a server without external login: password only.
#[tokio::test]
async fn the_flows_are_password_only_without_external_login() {
    let (status, body) = send(&lazy_state(), Method::GET, "/v3/login", None, None).await;
    assert_eq!(status, StatusCode::OK, "answered");
    assert_eq!(
        body,
        json!({"flows": [{"type": "m.login.password"}]}),
        "only the password flow"
    );
}

/// A configured external login provider adds `m.login.sso`.
#[tokio::test]
async fn the_flows_add_sso_with_an_external_login_provider() {
    let mut config = Config::for_tests();
    config.oauth_providers = vec![OauthProvider {
        name: "github".to_owned(),
        client_id: "id".to_owned(),
        client_secret: "secret".to_owned(),
        authorize_url: "https://github.example/authorize".to_owned(),
        token_url: "https://github.example/token".to_owned(),
        userinfo_url: "https://github.example/userinfo".to_owned(),
        scopes: String::new(),
        uid_field: "id".to_owned(),
        nickname_field: String::new(),
        email_field: String::new(),
        name_field: String::new(),
    }];
    let state = AppState::lazy_for_tests(config);
    let (status, body) = send(&state, Method::GET, "/v3/login", None, None).await;
    assert_eq!(status, StatusCode::OK, "answered");
    assert_eq!(
        body,
        json!({"flows": [{"type": "m.login.password"}, {"type": "m.login.sso"}]}),
        "password and sso"
    );
}

/// A login by localpart answers the whole body and issues a Matrix token on a device.
#[tokio::test]
async fn a_login_by_localpart_issues_a_token_on_a_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let server = state.config.matrix.server_name.clone();

    let body = log_in(&state, "alice", &json!({})).await;

    assert_eq!(
        text(&body, "user_id"),
        format!("@alice:{server}"),
        "user_id"
    );
    assert_eq!(text(&body, "home_server"), server, "home_server");
    assert_eq!(
        body["well_known"],
        json!({"m.homeserver": {"base_url": "https://test.example"}}),
        "well_known"
    );
    assert!(body["expires_in_ms"].as_i64().unwrap_or(0) > 0, "{body}");
    assert!(
        body.get("refresh_token").is_none(),
        "none asked for: {body}"
    );
    let (token, _app) = get_with_app(db.pool(), text(&body, "access_token"))
        .await
        .expect("the lookup works")
        .expect("the access token is stored");
    assert_eq!(token.user_id, Some(alice.id), "the token is alice's");
    let device = matrix_device::by_token(db.pool(), token.id)
        .await
        .expect("the lookup works")
        .expect("the token is bound to a device");
    assert_eq!(device.device_id, text(&body, "device_id"), "device_id");
    assert!(
        token.scopes.contains("urn:matrix:client:api:*")
            && token
                .scopes
                .contains(&format!("urn:matrix:client:device:{}", device.device_id)),
        "the scopes carry the API and the device: {}",
        token.scopes
    );
}

/// The full user ID, in any case, and the deprecated top-level `user` log in too.
#[tokio::test]
async fn a_login_by_full_id_or_deprecated_user_works() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let _alice = account(db.pool(), "alice").await;
    let server = state.config.matrix.server_name.clone();

    let by_id = log_in(&state, &format!("@Alice:{server}"), &json!({})).await;
    assert_eq!(text(&by_id, "user_id"), format!("@alice:{server}"), "by id");
    let deprecated = json!({"type": "m.login.password", "user": "alice", "password": PASSWORD});
    let (status, body) = post_login(&state, &deprecated).await;
    assert_eq!(status, StatusCode::OK, "the deprecated form: {body}");
}

/// A user ID of another server is refused, whatever the password.
#[tokio::test]
async fn a_foreign_server_id_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;

    let body = login_body("@alice:other.example", PASSWORD, &json!({}));
    let (status, answer) = post_login(&state, &body).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "{answer}");
    assert_eq!(token_count(db.pool(), alice.id).await, 0, "no token issued");
}

/// A wrong password, an unknown user and an account without a Matrix identity are all refused alike.
#[tokio::test]
async fn bad_credentials_are_forbidden_alike() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let no_matrix = user::insert(
        db.pool(),
        &NewUser {
            password_hash: Some(hash_password(PASSWORD).expect("hash")),
            ..local_new("nomatrix")
        },
    )
    .await
    .expect("the user inserts");

    let mut answers = Vec::new();
    for (user, password) in [
        ("alice", "not the password"),
        ("nobody", PASSWORD),
        ("nomatrix", PASSWORD),
    ] {
        let (status, body) = post_login(&state, &login_body(user, password, &json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{user}: {body}");
        assert_eq!(body["errcode"], "M_FORBIDDEN", "{user}: {body}");
        answers.push(body["error"].clone());
    }
    let first_answer = answers.first();
    assert!(
        answers.iter().all(|answer| Some(answer) == first_answer),
        "one message for all: {answers:?}"
    );
    assert_eq!(token_count(db.pool(), alice.id).await, 0, "alice has none");
    assert_eq!(
        token_count(db.pool(), no_matrix.id).await,
        0,
        "nor nomatrix"
    );
}

/// A deactivated Matrix account and an account that may not sign in are refused.
#[tokio::test]
async fn deactivated_and_unready_accounts_are_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let gone = account(db.pool(), "gone").await;
    let held = account(db.pool(), "held").await;
    sqlx::query("UPDATE matrix_accounts SET deactivated_at = now() WHERE user_id = $1")
        .bind(gone.id)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the Matrix account deactivates");
    sqlx::query("UPDATE users SET is_active = false WHERE id = $1")
        .bind(held.id)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the user deactivates");

    for nickname in ["gone", "held"] {
        let (status, body) = post_login(&state, &login_body(nickname, PASSWORD, &json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{nickname}: {body}");
        assert_eq!(body["errcode"], "M_FORBIDDEN", "{nickname}: {body}");
    }
}

/// Two-factor authentication is refused with a clear message.
#[tokio::test]
async fn an_account_with_two_factor_authentication_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let settings = MfaSettings {
        enabled: true,
        ..MfaSettings::default()
    };
    mfa::save(db.pool(), alice.id, &settings)
        .await
        .expect("the settings save");

    let (status, body) = post_login(&state, &login_body("alice", PASSWORD, &json!({}))).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
    assert!(text(&body, "error").contains("two-factor"), "{body}");
    assert_eq!(token_count(db.pool(), alice.id).await, 0, "no token issued");
}

/// Bodies that are no password login are 400s in Matrix's shape.
#[tokio::test]
async fn malformed_logins_are_bad_requests() {
    let state = lazy_state();
    let cases = [
        (
            json!({"type": "m.login.token", "token": "x"}),
            "M_UNRECOGNIZED",
        ),
        (json!({"user": "a", "password": "b"}), "M_MISSING_PARAM"),
        (
            json!({"type": "m.login.password", "user": "a"}),
            "M_MISSING_PARAM",
        ),
        (
            json!({"type": "m.login.password", "password": "b"}),
            "M_MISSING_PARAM",
        ),
        (
            json!({"type": "m.login.password", "password": "b",
                   "identifier": {"type": "m.id.thirdparty", "medium": "email"}}),
            "M_INVALID_PARAM",
        ),
        (
            login_body("a", "b", &json!({"device_id": "bad id!"})),
            "M_INVALID_PARAM",
        ),
        (
            login_body("a", "b", &json!({"device_id": ""})),
            "M_INVALID_PARAM",
        ),
        (json!([1, 2]), "M_BAD_JSON"),
    ];
    for (body, errcode) in cases {
        let (status, answer) = post_login(&state, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {answer}");
        assert_eq!(answer["errcode"], errcode, "{body}: {answer}");
    }
}

/// A given `device_id` is reused: one device, the new token, the old token gone.
#[tokio::test]
async fn a_given_device_id_is_reused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let extra = json!({"device_id": "MYDEVICE", "initial_device_display_name": "Phone"});

    let first = log_in(&state, "alice", &extra).await;
    let second = log_in(&state, "alice", &json!({"device_id": "MYDEVICE"})).await;

    assert_eq!(text(&first, "device_id"), "MYDEVICE", "first");
    assert_eq!(text(&second, "device_id"), "MYDEVICE", "second");
    assert!(
        !token_exists(db.pool(), text(&first, "access_token")).await,
        "the first login's token is revoked"
    );
    let (token, _app) = get_with_app(db.pool(), text(&second, "access_token"))
        .await
        .expect("the lookup works")
        .expect("the second token is stored");
    let devices = matrix_device::list_for_user(db.pool(), alice.id)
        .await
        .expect("the devices list");
    assert_eq!(devices.len(), 1, "one device: {devices:?}");
    assert_eq!(
        devices[0].oauth_token_id,
        Some(token.id),
        "bound to the new token"
    );
    assert_eq!(
        devices[0].display_name.as_deref(),
        Some("Phone"),
        "the name survives a login that names none"
    );
}

/// Without `device_id` every login is a new device.
#[tokio::test]
async fn logins_without_a_device_id_are_new_devices() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;

    let first = log_in(&state, "alice", &json!({})).await;
    let second = log_in(&state, "alice", &json!({})).await;

    assert_ne!(
        text(&first, "device_id"),
        text(&second, "device_id"),
        "ids differ"
    );
    let devices = matrix_device::list_for_user(db.pool(), alice.id)
        .await
        .expect("the devices list");
    assert_eq!(devices.len(), 2, "two devices");
}

/// `POST /v3/logout` revokes the token and deletes its device, and only those.
#[tokio::test]
async fn logout_revokes_the_token_and_deletes_the_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let kept = log_in(&state, "alice", &json!({})).await;
    let gone = log_in(&state, "alice", &json!({})).await;
    let token = text(&gone, "access_token");

    let (status, body) = send(&state, Method::POST, "/v3/logout", Some(token), None).await;
    let (again, answer) = send(&state, Method::POST, "/v3/logout", Some(token), None).await;
    let (missing, none) = send(&state, Method::POST, "/v3/logout", None, None).await;

    assert_eq!((status, body), (StatusCode::OK, json!({})), "logged out");
    assert_eq!(again, StatusCode::UNAUTHORIZED, "{answer}");
    assert_eq!(answer["errcode"], "M_UNKNOWN_TOKEN", "{answer}");
    assert_eq!(missing, StatusCode::UNAUTHORIZED, "{none}");
    assert_eq!(none["errcode"], "M_MISSING_TOKEN", "{none}");
    assert!(!token_exists(db.pool(), token).await, "the token is gone");
    let devices = matrix_device::list_for_user(db.pool(), alice.id)
        .await
        .expect("the devices list");
    let ids: Vec<&str> = devices.iter().map(|d| d.device_id.as_str()).collect();
    assert_eq!(
        ids,
        vec![text(&kept, "device_id")],
        "only the other device is left"
    );
    assert!(
        token_exists(db.pool(), text(&kept, "access_token")).await,
        "kept"
    );
}

/// `POST /v3/logout/all` revokes every Matrix token and device of the user, and nobody else's.
#[tokio::test]
async fn logout_all_revokes_every_matrix_token_and_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let bob = account(db.pool(), "bob").await;
    let first = log_in(&state, "alice", &json!({})).await;
    let second = log_in(&state, "alice", &json!({})).await;
    let from_bob = log_in(&state, "bob", &json!({})).await;
    let app = create_app(
        db.pool(),
        &NewOauthApp {
            client_name: "Mastodon client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("the app inserts");
    let mastodon = create_token(
        db.pool(),
        &NewToken {
            user_id: Some(alice.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("the token inserts");

    let (status, body) = send(
        &state,
        Method::POST,
        "/v3/logout/all",
        Some(text(&first, "access_token")),
        None,
    )
    .await;

    assert_eq!((status, body), (StatusCode::OK, json!({})), "logged out");
    for login in [&first, &second] {
        assert!(
            !token_exists(db.pool(), text(login, "access_token")).await,
            "revoked"
        );
    }
    assert!(
        token_exists(db.pool(), &mastodon.token).await,
        "the Mastodon token stays"
    );
    assert!(
        token_exists(db.pool(), text(&from_bob, "access_token")).await,
        "bob's stays"
    );
    let left_for_alice = matrix_device::list_for_user(db.pool(), alice.id)
        .await
        .expect("list");
    assert!(
        left_for_alice.is_empty(),
        "no device is left: {left_for_alice:?}"
    );
    let left_for_bob = matrix_device::list_for_user(db.pool(), bob.id)
        .await
        .expect("list");
    assert_eq!(left_for_bob.len(), 1, "bob keeps his device");
}

/// A refresh gives a new pair on the same device and uses the old refresh token up.
#[tokio::test]
async fn refresh_rotates_the_pair_on_the_same_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let _alice = account(db.pool(), "alice").await;
    let login = log_in(&state, "alice", &json!({"refresh_token": true})).await;
    let old_refresh = json!({"refresh_token": text(&login, "refresh_token")});

    let (status, body) = send(
        &state,
        Method::POST,
        "/v3/refresh",
        None,
        Some(&old_refresh),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(
        text(&body, "access_token"),
        text(&login, "access_token"),
        "new token"
    );
    assert_ne!(
        text(&body, "refresh_token"),
        text(&login, "refresh_token"),
        "new refresh"
    );
    assert!(body["expires_in_ms"].as_i64().unwrap_or(0) > 0, "{body}");
    assert!(
        !token_exists(db.pool(), text(&login, "access_token")).await,
        "old gone"
    );
    let (token, _app) = get_with_app(db.pool(), text(&body, "access_token"))
        .await
        .expect("the lookup works")
        .expect("the new token is stored");
    let device = matrix_device::by_token(db.pool(), token.id)
        .await
        .expect("the lookup works")
        .expect("the new token is bound");
    assert_eq!(
        device.device_id,
        text(&login, "device_id"),
        "the same device"
    );
    let (again, answer) = send(
        &state,
        Method::POST,
        "/v3/refresh",
        None,
        Some(&old_refresh),
    )
    .await;
    assert_eq!(again, StatusCode::UNAUTHORIZED, "{answer}");
    assert_eq!(answer["errcode"], "M_UNKNOWN_TOKEN", "{answer}");
    let fresh = json!({"refresh_token": text(&body, "refresh_token")});
    let (chained, rotated) = send(&state, Method::POST, "/v3/refresh", None, Some(&fresh)).await;
    assert_eq!(
        chained,
        StatusCode::OK,
        "the new refresh token works: {rotated}"
    );
}

/// A refresh with no token, an unknown one, or another client's is refused.
#[tokio::test]
async fn refresh_refuses_what_is_not_a_password_logins_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let unknown = json!({"refresh_token": "nonsense"});
    let (before, _body) = send(&state, Method::POST, "/v3/refresh", None, Some(&unknown)).await;
    assert_eq!(before, StatusCode::UNAUTHORIZED, "no login app yet");
    let _login = log_in(&state, "alice", &json!({})).await;
    let app = create_app(
        db.pool(),
        &NewOauthApp {
            client_name: "Other".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("the app inserts");
    let foreign = create_token(
        db.pool(),
        &NewToken {
            user_id: Some(alice.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("the token inserts");

    let (missing, none) = send(&state, Method::POST, "/v3/refresh", None, Some(&json!({}))).await;
    let (other, nonsense) = send(&state, Method::POST, "/v3/refresh", None, Some(&unknown)).await;
    let theirs = json!({"refresh_token": foreign.refresh_token});
    let (foreign_status, answer) =
        send(&state, Method::POST, "/v3/refresh", None, Some(&theirs)).await;

    assert_eq!(missing, StatusCode::BAD_REQUEST, "{none}");
    assert_eq!(none["errcode"], "M_MISSING_PARAM", "{none}");
    assert_eq!(other, StatusCode::UNAUTHORIZED, "{nonsense}");
    assert_eq!(nonsense["errcode"], "M_UNKNOWN_TOKEN", "{nonsense}");
    assert_eq!(foreign_status, StatusCode::UNAUTHORIZED, "{answer}");
    assert!(token_exists(db.pool(), &foreign.token).await, "left alone");
}

/// Past the `authentication` bucket's budget a login is a 429 `M_LIMIT_EXCEEDED`.
#[tokio::test]
async fn logins_are_rate_limited() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state_with(db.pool(), |config| {
        config.rate_limit.enabled = Toggle::new(true);
        let _replaced: Option<RateLimit> = config.rate_limit.limits.insert(
            "authentication".to_owned(),
            RateLimit {
                max: 2,
                window: Duration::from_secs(600),
            },
        );
    });
    let _alice = account(db.pool(), "alice").await;
    let wrong = login_body("alice", "wrong", &json!({}));

    for _ in 0..2 {
        let (status, _body) = post_login(&state, &wrong).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "within the budget");
    }
    let (status, body) = post_login(&state, &wrong).await;
    let (flows, _flows) = send(&state, Method::GET, "/v3/login", None, None).await;

    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["errcode"], "M_LIMIT_EXCEEDED", "{body}");
    assert!(body["retry_after_ms"].as_u64().unwrap_or(0) > 0, "{body}");
    assert_eq!(flows, StatusCode::OK, "the flows are not limited");
}

/// The users of the device-list stream's rows, oldest first.
async fn device_list_rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT user_id FROM matrix_device_list_stream ORDER BY stream_id")
        .fetch_all(pool)
        .await
        .expect("the stream reads")
}

/// A new device is a device-list change, a login that reuses a device is not.
#[tokio::test]
async fn a_new_device_is_a_device_list_change() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let _alice = account(db.pool(), "alice").await;
    let alice_id = format!("@alice:{}", state.config.matrix.server_name);
    assert!(
        device_list_rows(db.pool()).await.is_empty(),
        "no changes yet"
    );

    let first = log_in(&state, "alice", &json!({})).await;
    assert_eq!(device_list_rows(db.pool()).await, vec![alice_id.clone()]);

    let reused = json!({"device_id": text(&first, "device_id")});
    let _again = log_in(&state, "alice", &reused).await;
    assert_eq!(
        device_list_rows(db.pool()).await,
        vec![alice_id.clone()],
        "the same device again changes nothing"
    );

    let _second = log_in(&state, "alice", &json!({})).await;
    assert_eq!(
        device_list_rows(db.pool()).await,
        vec![alice_id.clone(), alice_id],
        "another device is another change"
    );
}

/// Logging a device out, or every device, is a device-list change.
#[tokio::test]
async fn deleting_devices_is_a_device_list_change() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let _alice = account(db.pool(), "alice").await;
    let first = log_in(&state, "alice", &json!({})).await;
    let second = log_in(&state, "alice", &json!({})).await;
    let before = device_list_rows(db.pool()).await.len();
    assert_eq!(before, 2, "two devices were added");

    let (out_status, _out_body) = send(
        &state,
        Method::POST,
        "/v3/logout",
        Some(text(&first, "access_token")),
        None,
    )
    .await;
    assert_eq!(out_status, StatusCode::OK, "logout");
    assert_eq!(device_list_rows(db.pool()).await.len(), 3, "one deleted");

    let (all_status, _all_body) = send(
        &state,
        Method::POST,
        "/v3/logout/all",
        Some(text(&second, "access_token")),
        None,
    )
    .await;
    assert_eq!(all_status, StatusCode::OK, "logout all");
    assert_eq!(
        device_list_rows(db.pool()).await.len(),
        4,
        "the rest deleted"
    );
}

/// What a device owns besides its row: one device key, one-time key, fallback key and inbox row.
async fn give_keys_and_inbox(pool: &PgPool, user_id: Uuid, device_id: &str) {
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
}

/// How many of the rows [`give_keys_and_inbox`] stored `user_id` still has.
async fn keys_and_inbox_rows(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM matrix_device_keys WHERE user_id = $1)
              + (SELECT count(*) FROM matrix_one_time_keys WHERE user_id = $1)
              + (SELECT count(*) FROM matrix_fallback_keys WHERE user_id = $1)
              + (SELECT count(*) FROM matrix_device_inbox WHERE user_id = $1)",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("the rows count")
}

/// Logging out uses the shared device cleanup: keys and inbox go, other devices' stay.
#[tokio::test]
async fn logout_and_logout_all_delete_the_keys_and_inbox_of_the_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let first = log_in(&state, "alice", &json!({})).await;
    let second = log_in(&state, "alice", &json!({})).await;
    give_keys_and_inbox(db.pool(), alice.id, text(&first, "device_id")).await;
    give_keys_and_inbox(db.pool(), alice.id, text(&second, "device_id")).await;
    assert_eq!(
        keys_and_inbox_rows(db.pool(), alice.id).await,
        8,
        "both stocked"
    );

    let (status, _body) = send(
        &state,
        Method::POST,
        "/v3/logout",
        Some(text(&first, "access_token")),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "logout");
    assert_eq!(
        keys_and_inbox_rows(db.pool(), alice.id).await,
        4,
        "only the other device's rows are left"
    );

    let (all, _all_body) = send(
        &state,
        Method::POST,
        "/v3/logout/all",
        Some(text(&second, "access_token")),
        None,
    )
    .await;
    assert_eq!(all, StatusCode::OK, "logout all");
    assert_eq!(
        keys_and_inbox_rows(db.pool(), alice.id).await,
        0,
        "none left"
    );
}
