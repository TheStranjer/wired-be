//! Matrix helpers: an app with the homeserver on, and a logged-in client.
//!
//! [`matrix_app`] builds the router with `PROTOCOLS=activitypub,matrix`;
//! [`matrix_user`] creates a local account and logs it in through
//! `POST /_matrix/client/v3/login`, so a test gets a [`MatrixClient`] that calls the
//! client API in one line each.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use wired_be::{
    config::{
        BASE_URL_VAR, Config, DATABASE_URL_VAR, MATRIX_FEDERATION_VAR, MATRIX_SERVER_NAME_VAR,
        PROTOCOLS_VAR, RATE_LIMITS_ENABLED_VAR, TEST_BASE_URL, TEST_DATABASE_URL,
    },
    models::matrix_account,
    test_db::TestDb,
};

use super::{TestRequest, TestResponse, create_user_with_password, test_app_with_config};

/// The server name every Matrix test app runs under.
pub const MATRIX_TEST_SERVER_NAME: &str = "test.example";

/// The password of every account [`matrix_user`] creates.
pub const MATRIX_TEST_PASSWORD: &str = "correct horse battery staple";

/// The peer address every Matrix test request comes from.
const PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)), 4000);

/// The router and the database it serves, for tests that need both.
#[derive(Clone, Debug)]
pub struct TestApp {
    /// The real application router.
    pub router: Router,
    /// The pool the router and its fixtures use.
    pub pool: PgPool,
}

/// The configuration of [`matrix_app`]: Matrix on, federation off, no rate limits.
///
/// # Panics
///
/// Never for the fixed values it sets.
#[must_use]
pub fn matrix_config() -> Config {
    matrix_config_with_federation(false)
}

/// [`matrix_config`] with federation switched `on` or off.
///
/// # Panics
///
/// Never for the fixed values it sets.
#[must_use]
pub fn matrix_config_with_federation(federation: bool) -> Config {
    Config::from_lookup(|key| match key {
        DATABASE_URL_VAR => Some(TEST_DATABASE_URL.to_owned()),
        BASE_URL_VAR => Some(TEST_BASE_URL.to_owned()),
        PROTOCOLS_VAR => Some("activitypub,matrix".to_owned()),
        MATRIX_SERVER_NAME_VAR => Some(MATRIX_TEST_SERVER_NAME.to_owned()),
        MATRIX_FEDERATION_VAR => Some(federation.to_string()),
        RATE_LIMITS_ENABLED_VAR => Some("false".to_owned()),
        _ => None,
    })
    .expect("the fixed matrix test config is valid")
}

/// The app with `PROTOCOLS=activitypub,matrix`, server name `test.example` and federation off.
#[must_use]
pub fn matrix_app(db: &TestDb) -> TestApp {
    let pool = db.pool().clone();
    TestApp {
        router: test_app_with_config(pool.clone(), matrix_config()),
        pool,
    }
}

/// A logged-in Matrix user: the app, the identity and the access token.
#[derive(Clone, Debug)]
pub struct MatrixClient {
    /// The app the client calls.
    pub app: TestApp,
    /// The full Matrix user ID, `@nickname:test.example`.
    pub user_id: String,
    /// The device the login created.
    pub device_id: String,
    /// The access token the login issued.
    pub token: String,
}

/// Reads a captured response as its status and JSON body (`null` when it has none).
fn reply(response: &TestResponse) -> (StatusCode, Value) {
    (
        response.status,
        serde_json::from_slice(&response.body).unwrap_or(Value::Null),
    )
}

/// `POST /_matrix/client/v3/login` for `nickname` with `password`, unauthenticated.
pub async fn matrix_login(app: &TestApp, nickname: &str, password: &str) -> (StatusCode, Value) {
    let body = json!({
        "type": "m.login.password",
        "identifier": {"type": "m.id.user", "user": nickname},
        "password": password,
    });
    let response = TestRequest::post("/_matrix/client/v3/login")
        .peer(PEER)
        .json(&body)
        .send(&app.router)
        .await;
    reply(&response)
}

/// Creates the local account `nickname` with a Matrix identity and logs it in.
///
/// # Panics
///
/// If the account cannot be created or the login is not a 200 with a token and a device.
pub async fn matrix_user(app: &TestApp, nickname: &str) -> MatrixClient {
    let user = create_user_with_password(&app.pool, nickname, MATRIX_TEST_PASSWORD).await;
    let claimed = matrix_account::insert_new(&app.pool, user.id, nickname)
        .await
        .expect("the Matrix account inserts");
    assert!(claimed, "the localpart {nickname} was free");
    let (status, body) = matrix_login(app, nickname, MATRIX_TEST_PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "login answered {body}");
    let text = |key: &str| {
        body[key]
            .as_str()
            .unwrap_or_else(|| panic!("{key} is a string in {body}"))
            .to_owned()
    };
    MatrixClient {
        app: app.clone(),
        user_id: text("user_id"),
        device_id: text("device_id"),
        token: text("access_token"),
    }
}

impl MatrixClient {
    /// Sends `request` with this client's token and reads the answer.
    async fn send(&self, request: TestRequest) -> (StatusCode, Value) {
        let response = request
            .peer(PEER)
            .bearer(&self.token)
            .send(&self.app.router)
            .await;
        reply(&response)
    }

    /// `GET`s `path`, relative to `/_matrix/client`.
    pub async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.send(TestRequest::get(&format!("/_matrix/client{path}")))
            .await
    }

    /// `PUT`s `body` to `path`, relative to `/_matrix/client`.
    pub async fn put(&self, path: &str, body: &Value) -> (StatusCode, Value) {
        self.send(TestRequest::put(&format!("/_matrix/client{path}")).json(body))
            .await
    }

    /// `POST`s `body` to `path`, relative to `/_matrix/client`.
    pub async fn post(&self, path: &str, body: &Value) -> (StatusCode, Value) {
        self.send(TestRequest::post(&format!("/_matrix/client{path}")).json(body))
            .await
    }

    /// `DELETE`s `path`, relative to `/_matrix/client`.
    pub async fn delete(&self, path: &str) -> (StatusCode, Value) {
        self.send(TestRequest::delete(&format!("/_matrix/client{path}")))
            .await
    }
}

/// Asserts that `response` is `status` with the Matrix error code `errcode`.
///
/// # Panics
///
/// If the status or the `errcode` differs.
pub fn assert_errcode(response: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    let (got_status, body) = response;
    assert_eq!(*got_status, status, "status of {body}");
    assert_eq!(body["errcode"].as_str(), Some(errcode), "errcode of {body}");
}
