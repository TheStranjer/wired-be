//! Tests of the registration endpoints, through the real router.

use std::{net::SocketAddr, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header::CONTENT_TYPE},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::router;
use crate::{
    config::{
        BASE_URL_VAR, Config, DATABASE_URL_VAR, MatrixRegistration, PROTOCOLS_VAR, TEST_BASE_URL,
        TEST_DATABASE_URL, Toggle,
    },
    models::{
        invite_token::{self, InviteParams},
        matrix_account,
        oauth_token::get_with_app,
        user::{self, NewUser, User},
    },
    rate_limit::RateLimit,
    state::AppState,
    test_fixtures::local_new,
};

/// The password the registrations use.
const PASSWORD: &str = "correct horse battery staple";

/// The test config with Matrix enabled and `registration` as its policy.
fn config_for(registration: MatrixRegistration) -> Config {
    let mut config = Config::from_lookup(|key| match key {
        DATABASE_URL_VAR => Some(TEST_DATABASE_URL.to_owned()),
        BASE_URL_VAR => Some(TEST_BASE_URL.to_owned()),
        PROTOCOLS_VAR => Some("activitypub,matrix".to_owned()),
        _ => None,
    })
    .expect("the fixed Matrix test config is valid");
    config.matrix.registration = registration;
    config.rate_limit.enabled = Toggle::new(false);
    config
}

/// A test state over `pool` whose Matrix registration policy is `registration`.
fn state_for(pool: &PgPool, registration: MatrixRegistration) -> AppState {
    AppState::for_tests(pool.clone(), config_for(registration))
}

/// Sends `method` `path` (under `/_matrix/client`, query included) and reads the answer.
async fn send(
    state: &AppState,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let app = Router::new()
        .nest("/_matrix/client", router(state))
        .with_state(state.clone());
    let peer: SocketAddr = "192.0.2.7:4000".parse().expect("the peer parses");
    let payload = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
    let request = Request::builder()
        .method(method)
        .uri(format!("/_matrix/client{path}"))
        .extension(ConnectInfo(peer))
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

/// `POST /v3/register` with `body`.
async fn post_register(state: &AppState, body: &Value) -> (StatusCode, Value) {
    send(state, Method::POST, "/v3/register", Some(body)).await
}

/// `body` with the `auth` member `auth` added.
fn with_auth(body: &Value, auth: &Value) -> Value {
    let mut full = body.clone();
    if let Some(fields) = full.as_object_mut() {
        let _previous: Option<Value> = fields.insert("auth".to_owned(), auth.clone());
    }
    full
}

/// The `session` of a 401 body.
fn session_of(body: &Value) -> &str {
    body["session"]
        .as_str()
        .unwrap_or_else(|| panic!("a session in {body}"))
}

/// Registers `username` through the whole dummy flow and returns the final answer.
async fn dummy_register(state: &AppState, username: &str, extra: &Value) -> (StatusCode, Value) {
    let mut body = json!({"username": username, "password": PASSWORD});
    if let (Some(fields), Some(more)) = (body.as_object_mut(), extra.as_object()) {
        fields.extend(more.clone());
    }
    let (status, challenge) = post_register(state, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "challenged: {challenge}");
    let auth = json!({"type": "m.login.dummy", "session": session_of(&challenge)});
    post_register(state, &with_auth(&body, &auth)).await
}

/// The stored account called `nickname`, if any.
async fn stored(pool: &PgPool, nickname: &str) -> Option<User> {
    user::get_by_nickname(pool, nickname)
        .await
        .expect("the lookup runs")
}

/// How many tokens `user_id` holds.
async fn token_count(pool: &PgPool, user_id: uuid::Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM oauth_tokens WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("the tokens count")
}

/// How many UIA sessions are stored.
async fn session_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM matrix_uia_sessions")
        .fetch_one(pool)
        .await
        .expect("the sessions count")
}

/// A new invite token's text.
async fn invite(pool: &PgPool) -> String {
    invite_token::create(pool, &InviteParams::one_time())
        .await
        .expect("the invite mints")
        .token
}

/// Open registration offers the dummy flow, with a session and nothing completed.
#[tokio::test]
async fn open_registration_offers_the_dummy_flow() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let (status, body) = post_register(&state, &json!({})).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        body["flows"],
        json!([{"stages": ["m.login.dummy"]}]),
        "{body}"
    );
    assert_eq!(body["completed"], json!([]), "{body}");
    assert!(body.get("errcode").is_none(), "a challenge has no errcode");
    assert!(body["params"].is_object(), "params: {body}");
    assert!(!session_of(&body).is_empty(), "a session: {body}");
}

/// Token registration offers the registration token flow.
#[tokio::test]
async fn token_registration_offers_the_token_flow() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Token);

    let (status, body) = post_register(&state, &json!({})).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        body["flows"],
        json!([{"stages": ["m.login.registration_token"]}]),
        "{body}"
    );
}

/// Closed registration is a 403 `M_FORBIDDEN`, with or without a body.
#[tokio::test]
async fn closed_registration_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Closed);

    let (status, body) = post_register(&state, &json!({})).await;
    let full = json!({"username": "nobody", "password": PASSWORD,
        "auth": {"type": "m.login.dummy"}});
    let (full_status, full_body) = post_register(&state, &full).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
    assert_eq!(full_status, StatusCode::FORBIDDEN, "{full_body}");
    assert!(stored(db.pool(), "nobody").await.is_none(), "no account");
}

/// The whole dummy flow registers an account and signs it in.
#[tokio::test]
async fn the_dummy_flow_registers_and_signs_in() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let server = state.config.matrix.server_name.clone();

    let (status, body) = dummy_register(
        &state,
        "newbie",
        &json!({"initial_device_display_name": "Laptop", "refresh_token": true}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user_id"], format!("@newbie:{server}"), "{body}");
    assert_eq!(body["home_server"], server, "{body}");
    assert!(body["device_id"].is_string(), "a device: {body}");
    assert!(body["refresh_token"].is_string(), "a refresh token: {body}");
    assert!(body["expires_in_ms"].as_i64().unwrap_or(0) > 0, "{body}");
    let token = body["access_token"].as_str().expect("an access token");
    let issued = get_with_app(db.pool(), token)
        .await
        .expect("the lookup works")
        .expect("the token is stored");
    let account = stored(db.pool(), "newbie").await.expect("the account");
    assert_eq!(
        issued.0.user_id,
        Some(account.id),
        "the token is the account's"
    );
    assert_eq!(account.email, None, "no email was needed");
    let claimed = matrix_account::get_by_localpart(db.pool(), "newbie")
        .await
        .expect("the lookup runs")
        .expect("the localpart is claimed");
    assert_eq!(
        claimed.user_id, account.id,
        "the Matrix identity is the account's"
    );
    assert_eq!(session_count(db.pool()).await, 0, "the session is used up");
}

/// A requested `device_id` is the device the token is on.
#[tokio::test]
async fn a_requested_device_id_is_used() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let (status, body) = dummy_register(&state, "devicey", &json!({"device_id": "MYDEVICE"})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["device_id"], "MYDEVICE", "{body}");
}

/// The dummy flow also completes in a single request.
#[tokio::test]
async fn a_dummy_flow_completes_in_one_request() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let body = json!({"username": "oneshot", "password": PASSWORD,
        "auth": {"type": "m.login.dummy"}});
    let (status, answer) = post_register(&state, &body).await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(stored(db.pool(), "oneshot").await.is_some(), "registered");
}

/// After a challenge, an `auth` without its `session` is challenged again, not completed.
#[tokio::test]
async fn a_session_is_required_once_issued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let body = json!({"username": "sessionless", "password": PASSWORD});
    let (status, challenge) = post_register(&state, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "challenged: {challenge}");

    let dummy = with_auth(&body, &json!({"type": "m.login.dummy"}));
    let (again_status, again) = post_register(&state, &dummy).await;

    assert_eq!(again_status, StatusCode::UNAUTHORIZED, "{again}");
    assert!(again["flows"].is_array(), "a challenge: {again}");
    assert_eq!(session_of(&again), session_of(&challenge), "{again}");
    assert!(
        stored(db.pool(), "sessionless").await.is_none(),
        "no account"
    );

    let with_session = with_auth(
        &body,
        &json!({"type": "m.login.dummy", "session": session_of(&challenge)}),
    );
    let (done_status, done) = post_register(&state, &with_session).await;
    assert_eq!(
        done_status,
        StatusCode::OK,
        "the session still works: {done}"
    );
}

/// A request without a username gets a generated one.
#[tokio::test]
async fn a_missing_username_is_generated() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let body = json!({"password": PASSWORD, "auth": {"type": "m.login.dummy"}});
    let (status, answer) = post_register(&state, &body).await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    let user_id = answer["user_id"].as_str().expect("a user id");
    assert!(user_id.starts_with('@'), "a user id: {user_id}");
}

/// No password after the authentication is a 400 `M_MISSING_PARAM` that creates nothing.
#[tokio::test]
async fn a_missing_password_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let body = json!({"username": "nopass", "auth": {"type": "m.login.dummy"}});
    let (status, answer) = post_register(&state, &body).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(answer["errcode"], "M_MISSING_PARAM", "{answer}");
    assert!(stored(db.pool(), "nopass").await.is_none(), "no account");
}

/// A password under the instance's minimum is a 400 `M_WEAK_PASSWORD`.
#[tokio::test]
async fn a_short_password_is_weak() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let body = json!({"username": "weakling", "password": "x",
        "auth": {"type": "m.login.dummy"}});
    let (status, answer) = post_register(&state, &body).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(answer["errcode"], "M_WEAK_PASSWORD", "{answer}");
    assert!(stored(db.pool(), "weakling").await.is_none(), "no account");
}

/// A valid registration token registers the account and spends the invite.
#[tokio::test]
async fn a_valid_token_registers_and_spends_the_invite() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Token);
    let token = invite(db.pool()).await;
    let body = json!({"username": "invited", "password": PASSWORD});
    let (_status, challenge) = post_register(&state, &body).await;

    let auth = json!({"type": "m.login.registration_token", "token": token,
        "session": session_of(&challenge)});
    let (status, answer) = post_register(&state, &with_auth(&body, &auth)).await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(stored(db.pool(), "invited").await.is_some(), "registered");
    let invites = invite_token::list(db.pool()).await.expect("the list runs");
    assert!(
        invites.iter().all(|spent| spent.used),
        "the one-time invite is spent"
    );
    let (again_status, again) = post_register(&state, &with_auth(&body, &auth)).await;
    assert_eq!(
        again_status,
        StatusCode::BAD_REQUEST,
        "the name is taken now: {again}"
    );
}

/// A wrong registration token is a 401 failure that creates nothing and leaves the session usable.
#[tokio::test]
async fn an_invalid_token_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Token);
    let token = invite(db.pool()).await;
    let body = json!({"username": "uninvited", "password": PASSWORD});
    let (_status, challenge) = post_register(&state, &body).await;
    let session = session_of(&challenge);

    let wrong = json!({"type": "m.login.registration_token", "token": "nope", "session": session});
    let (status, answer) = post_register(&state, &with_auth(&body, &wrong)).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "{answer}");
    assert_eq!(answer["session"], session, "the session goes on: {answer}");
    assert!(stored(db.pool(), "uninvited").await.is_none(), "no account");
    let right = json!({"type": "m.login.registration_token", "token": token, "session": session});
    let (retry, retried) = post_register(&state, &with_auth(&body, &right)).await;
    assert_eq!(
        retry,
        StatusCode::OK,
        "the same session finishes: {retried}"
    );
}

/// An invite skips the moderator approval an instance asks for.
#[tokio::test]
async fn an_invite_skips_approval() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut config = config_for(MatrixRegistration::Token);
    config.registrations_approval_required = Toggle::new(true);
    let state = AppState::for_tests(db.pool().clone(), config);
    let token = invite(db.pool()).await;

    let body = json!({"username": "vouched", "password": PASSWORD,
        "auth": {"type": "m.login.registration_token", "token": token}});
    let (status, answer) = post_register(&state, &body).await;

    assert_eq!(status, StatusCode::OK, "{answer}");
}

/// An account that awaits a moderator is created, and the answer is a 403 that says so.
#[tokio::test]
async fn approval_required_answers_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut config = config_for(MatrixRegistration::Open);
    config.registrations_approval_required = Toggle::new(true);
    let state = AppState::for_tests(db.pool().clone(), config);

    let (status, answer) = dummy_register(&state, "waiting", &json!({})).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "{answer}");
    assert!(
        answer["error"]
            .as_str()
            .unwrap_or_default()
            .contains("approval"),
        "the message names the approval: {answer}"
    );
    let account = stored(db.pool(), "waiting")
        .await
        .expect("the account exists");
    assert!(account.approval_pending.get(), "it awaits approval");
    assert_eq!(token_count(db.pool(), account.id).await, 0, "no token");
}

/// A guest registration is a 403 `M_GUEST_ACCESS_FORBIDDEN`.
#[tokio::test]
async fn guests_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let (status, body) = send(
        &state,
        Method::POST,
        "/v3/register?kind=guest",
        Some(&json!({})),
    )
    .await;
    let (other, other_body) = send(
        &state,
        Method::POST,
        "/v3/register?kind=robot",
        Some(&json!({})),
    )
    .await;
    let (user_kind, _challenge) = send(
        &state,
        Method::POST,
        "/v3/register?kind=user",
        Some(&json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_GUEST_ACCESS_FORBIDDEN", "{body}");
    assert_eq!(other, StatusCode::BAD_REQUEST, "{other_body}");
    assert_eq!(other_body["errcode"], "M_INVALID_PARAM", "{other_body}");
    assert_eq!(
        user_kind,
        StatusCode::UNAUTHORIZED,
        "kind=user is the default"
    );
}

/// A taken name is a 400 `M_USER_IN_USE`, whether a Matrix account or only a nickname holds it.
#[tokio::test]
async fn a_taken_name_is_in_use() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let (first, _answer) = dummy_register(&state, "taken", &json!({})).await;
    let _plain = user::insert(
        db.pool(),
        &NewUser {
            email: Some("plain@example.org".to_owned()),
            ..local_new("plainnick")
        },
    )
    .await
    .expect("the user inserts");

    let by_matrix =
        post_register(&state, &json!({"username": "taken", "password": PASSWORD})).await;
    let by_nickname = post_register(
        &state,
        &json!({"username": "PlainNick", "password": PASSWORD}),
    )
    .await;

    assert_eq!(first, StatusCode::OK, "the first registration");
    for (status, body) in [by_matrix, by_nickname] {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["errcode"], "M_USER_IN_USE", "{body}");
    }
}

/// A name the rules refuse is a 400 `M_INVALID_USERNAME`.
#[tokio::test]
async fn an_invalid_name_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let too_long = "a".repeat(300);

    for name in [
        "bad name!",
        "",
        "a.b",
        "admin",
        "ünïcode",
        too_long.as_str(),
    ] {
        let (status, body) =
            post_register(&state, &json!({"username": name, "password": PASSWORD})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert_eq!(body["errcode"], "M_INVALID_USERNAME", "{name}: {body}");
    }
}

/// `inhibit_login` answers the user id only and issues no token.
#[tokio::test]
async fn inhibit_login_answers_only_the_user_id() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let server = state.config.matrix.server_name.clone();

    let (status, body) = dummy_register(&state, "quiet", &json!({"inhibit_login": true})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"user_id": format!("@quiet:{server}")}),
        "only the user id"
    );
    let account = stored(db.pool(), "quiet")
        .await
        .expect("the account exists");
    assert_eq!(token_count(db.pool(), account.id).await, 0, "no token");
}

/// A body that is not JSON is the Matrix `M_NOT_JSON`, and a bad field type `M_BAD_JSON`.
#[tokio::test]
async fn a_malformed_body_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let (status, body) = post_register(&state, &json!({"username": 12})).await;
    let (bad_device, device_body) = post_register(&state, &json!({"device_id": "bad id"})).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_BAD_JSON", "{body}");
    assert_eq!(bad_device, StatusCode::BAD_REQUEST, "{device_body}");
    assert_eq!(device_body["errcode"], "M_INVALID_PARAM", "{device_body}");
}

/// An unknown session id is a 400, not a fresh challenge.
#[tokio::test]
async fn an_unknown_session_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);

    let body = json!({"username": "ghost", "password": PASSWORD,
        "auth": {"type": "m.login.dummy", "session": "made-up"}});
    let (status, answer) = post_register(&state, &body).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(answer["errcode"], "M_UNKNOWN", "{answer}");
}

/// `GET /v3/register/available` answers for a free, a taken, an invalid and a missing name.
#[tokio::test]
async fn availability_answers_for_each_kind_of_name() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Open);
    let (registered, _answer) = dummy_register(&state, "present", &json!({})).await;
    assert_eq!(registered, StatusCode::OK, "the setup registration");

    let (free, free_body) = send(
        &state,
        Method::GET,
        "/v3/register/available?username=absent",
        None,
    )
    .await;
    let (taken, taken_body) = send(
        &state,
        Method::GET,
        "/v3/register/available?username=present",
        None,
    )
    .await;
    let (bad, bad_body) = send(
        &state,
        Method::GET,
        "/v3/register/available?username=no%20way",
        None,
    )
    .await;
    let (none, none_body) = send(&state, Method::GET, "/v3/register/available", None).await;

    assert_eq!(free, StatusCode::OK, "{free_body}");
    assert_eq!(free_body, json!({"available": true}), "free");
    assert_eq!(taken, StatusCode::BAD_REQUEST, "{taken_body}");
    assert_eq!(taken_body["errcode"], "M_USER_IN_USE", "{taken_body}");
    assert_eq!(bad, StatusCode::BAD_REQUEST, "{bad_body}");
    assert_eq!(bad_body["errcode"], "M_INVALID_USERNAME", "{bad_body}");
    assert_eq!(none, StatusCode::BAD_REQUEST, "{none_body}");
    assert_eq!(none_body["errcode"], "M_MISSING_PARAM", "{none_body}");
}

/// The registration token validity check says whether a token can still register.
#[tokio::test]
async fn token_validity_follows_the_invite() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), MatrixRegistration::Token);
    let token = invite(db.pool()).await;
    let path = "/v1/register/m.login.registration_token/validity";

    let (status, valid) = send(&state, Method::GET, &format!("{path}?token={token}"), None).await;
    let (_invalid_status, invalid) =
        send(&state, Method::GET, &format!("{path}?token=nope"), None).await;
    let (missing, missing_body) = send(&state, Method::GET, path, None).await;
    let (_registered, _answer) = dummy_register_with_token(&state, "spender", &token).await;
    let (_spent_status, spent) =
        send(&state, Method::GET, &format!("{path}?token={token}"), None).await;

    assert_eq!(status, StatusCode::OK, "{valid}");
    assert_eq!(valid, json!({"valid": true}), "a fresh token");
    assert_eq!(invalid, json!({"valid": false}), "an unknown token");
    assert_eq!(spent, json!({"valid": false}), "a spent token");
    assert_eq!(missing, StatusCode::BAD_REQUEST, "{missing_body}");
    assert_eq!(missing_body["errcode"], "M_MISSING_PARAM", "{missing_body}");
}

/// Registers `username` in one request with the registration token `token`.
async fn dummy_register_with_token(
    state: &AppState,
    username: &str,
    token: &str,
) -> (StatusCode, Value) {
    let body = json!({"username": username, "password": PASSWORD,
        "auth": {"type": "m.login.registration_token", "token": token}});
    post_register(state, &body).await
}

/// All three routes count in the `matrix_registration` bucket and are refused past it.
#[tokio::test]
async fn registration_is_rate_limited() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut config = config_for(MatrixRegistration::Open);
    config.rate_limit.enabled = Toggle::new(true);
    let _replaced: Option<RateLimit> = config.rate_limit.limits.insert(
        "matrix_registration".to_owned(),
        RateLimit {
            max: 2,
            window: Duration::from_secs(600),
        },
    );
    let state = AppState::for_tests(db.pool().clone(), config);

    for _ in 0..2 {
        let (status, _body) = post_register(&state, &json!({})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "within the budget");
    }
    let (status, body) = post_register(&state, &json!({})).await;
    let (available, available_body) = send(
        &state,
        Method::GET,
        "/v3/register/available?username=x",
        None,
    )
    .await;

    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["errcode"], "M_LIMIT_EXCEEDED", "{body}");
    assert!(body["retry_after_ms"].as_u64().unwrap_or(0) > 0, "{body}");
    assert_eq!(
        available,
        StatusCode::TOO_MANY_REQUESTS,
        "availability shares the bucket: {available_body}"
    );
}
