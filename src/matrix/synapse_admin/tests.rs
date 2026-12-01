//! Tests of the shared-secret registration, through the real Matrix router.

use std::net::SocketAddr;

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header::CONTENT_TYPE},
};
use chrono::{Duration, Utc};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::*;
use crate::{
    config::{
        BASE_URL_VAR, Config, DATABASE_URL_VAR, PROTOCOLS_VAR, TEST_BASE_URL, TEST_DATABASE_URL,
        Toggle,
    },
    models::{matrix_account, oauth_token::get_with_app},
};

/// The path of the endpoint.
const PATH: &str = "/_synapse/admin/v1/register";
/// The shared secret the tests configure.
const SECRET: &str = "s3cret-shared-with-the-harness";
/// The password the registered accounts have.
const PASSWORD: &str = "correct horse battery staple";

/// A test state over `pool` whose shared secret is `secret`.
fn state_for(pool: &PgPool, secret: Option<&str>) -> AppState {
    let mut config = Config::from_lookup(|key| match key {
        DATABASE_URL_VAR => Some(TEST_DATABASE_URL.to_owned()),
        BASE_URL_VAR => Some(TEST_BASE_URL.to_owned()),
        PROTOCOLS_VAR => Some("activitypub,matrix".to_owned()),
        _ => None,
    })
    .expect("the fixed Matrix test config is valid");
    config.matrix.registration_shared_secret = secret.map(str::to_owned);
    config.rate_limit.enabled = Toggle::new(false);
    AppState::for_tests(pool.clone(), config)
}

/// Sends `method` to [`PATH`] through the Matrix router and reads the answer.
async fn send(state: &AppState, method: Method, body: Option<&Value>) -> (StatusCode, Value) {
    let app = crate::matrix::router(state).with_state(state.clone());
    let peer: SocketAddr = "192.0.2.7:4000".parse().expect("the peer parses");
    let payload = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
    let request = Request::builder()
        .method(method)
        .uri(PATH)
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

/// `GET` of the endpoint: the nonce it hands out.
async fn get_nonce(state: &AppState) -> String {
    let (status, body) = send(state, Method::GET, None).await;
    assert_eq!(status, StatusCode::OK, "a nonce is issued: {body}");
    body["nonce"]
        .as_str()
        .unwrap_or_else(|| panic!("a nonce in {body}"))
        .to_owned()
}

/// The `mac` of the fields, computed from the spec's description rather than by [`expected_mac`].
fn mac_for(nonce: &str, username: &str, password: &str, admin: bool) -> String {
    let role = if admin { "admin" } else { "notadmin" };
    let message = format!("{nonce}\0{username}\0{password}\0{role}");
    let mut mac = HmacSha1::new_from_slice(SECRET.as_bytes()).expect("HMAC takes any key");
    mac.update(message.as_bytes());
    to_hex(&mac.finalize().into_bytes())
}

/// The body of a correctly signed registration.
fn signed_body(nonce: &str, username: &str, admin: bool) -> Value {
    json!({
        "nonce": nonce,
        "username": username,
        "password": PASSWORD,
        "admin": admin,
        "mac": mac_for(nonce, username, PASSWORD, admin),
    })
}

/// Registers `username` with a fresh nonce and a right mac.
async fn register_user(state: &AppState, username: &str, admin: bool) -> (StatusCode, Value) {
    let nonce = get_nonce(state).await;
    send(
        state,
        Method::POST,
        Some(&signed_body(&nonce, username, admin)),
    )
    .await
}

/// The stored account called `nickname`, if any.
async fn stored(pool: &PgPool, nickname: &str) -> Option<User> {
    user::get_by_nickname(pool, nickname)
        .await
        .expect("the lookup runs")
}

/// How many nonces are stored.
async fn nonce_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM matrix_register_nonces")
        .fetch_one(pool)
        .await
        .expect("the nonces count")
}

/// The `mac` the code computes is the one the spec describes.
#[test]
fn the_mac_is_the_hmac_of_the_nul_joined_fields() {
    for admin in [true, false] {
        let signed = Signed {
            nonce: "abc123",
            username: "alice",
            password: PASSWORD,
            admin,
        };
        assert_eq!(
            expected_mac(SECRET, &signed),
            Some(mac_for("abc123", "alice", PASSWORD, admin)),
            "admin={admin}"
        );
    }
}

/// The admin flag is part of what the `mac` covers.
#[test]
fn the_admin_flag_changes_the_mac() {
    let mut signed = Signed {
        nonce: "abc123",
        username: "alice",
        password: PASSWORD,
        admin: false,
    };
    let plain = mac_for("abc123", "alice", PASSWORD, false);
    assert!(mac_matches(SECRET, &signed, &plain), "the plain mac fits");
    signed.admin = true;
    assert!(!mac_matches(SECRET, &signed, &plain), "not for an admin");
    assert!(
        !mac_matches(SECRET, &signed, ""),
        "an empty mac fits nothing"
    );
    assert!(
        !mac_matches(SECRET, &signed, &plain.to_uppercase()),
        "the mac is lowercase hex"
    );
}

/// `GET` issues distinct random nonces and stores them.
#[tokio::test]
async fn a_nonce_is_issued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));

    let first = get_nonce(&state).await;
    let second = get_nonce(&state).await;

    assert!(!first.is_empty(), "a nonce");
    assert_ne!(first, second, "nonces differ");
    assert_eq!(nonce_count(db.pool()).await, 2, "both are stored");
}

/// A non-admin registration creates the account, signs it in and answers with the session.
#[tokio::test]
async fn a_plain_registration_creates_a_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));
    let server = state.config.matrix.server_name.clone();

    let (status, body) = register_user(&state, "alice", false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user_id"], format!("@alice:{server}"), "{body}");
    assert_eq!(body["home_server"], server, "{body}");
    assert!(
        body["device_id"].as_str().is_some_and(|id| !id.is_empty()),
        "a device: {body}"
    );
    let token = body["access_token"].as_str().expect("an access token");
    let account = stored(db.pool(), "alice").await.expect("the account");
    assert!(!account.is_admin.get(), "not an admin");
    let issued = get_with_app(db.pool(), token)
        .await
        .expect("the lookup works")
        .expect("the token is stored");
    assert_eq!(issued.0.user_id, Some(account.id), "the token is alice's");
}

/// `admin: true` makes the account a `WiredBE` admin.
#[tokio::test]
async fn an_admin_registration_grants_the_admin_flag() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));

    let (status, body) = register_user(&state, "sysop", true).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let account = stored(db.pool(), "sysop").await.expect("the account");
    assert!(account.is_admin.get(), "an admin");
    assert!(body["access_token"].is_string(), "signed in: {body}");
}

/// A missing `admin` member means not an admin, and the `displayname` is stored.
#[tokio::test]
async fn admin_defaults_to_false_and_a_displayname_is_stored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));
    let nonce = get_nonce(&state).await;
    let body = json!({
        "nonce": nonce,
        "username": "bob",
        "password": PASSWORD,
        "displayname": "Bob the Builder",
        "mac": mac_for(&nonce, "bob", PASSWORD, false),
    });

    let (status, answer) = send(&state, Method::POST, Some(&body)).await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    let account = stored(db.pool(), "bob").await.expect("the account");
    assert!(!account.is_admin.get(), "not an admin");
    assert_eq!(account.name, "Bob the Builder", "the display name");
}

/// A nonce works once, and the refusal of its reuse is a 403 `M_FORBIDDEN`.
#[tokio::test]
async fn a_nonce_cannot_be_used_twice() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));
    let nonce = get_nonce(&state).await;

    let (first, first_body) = send(
        &state,
        Method::POST,
        Some(&signed_body(&nonce, "carol", false)),
    )
    .await;
    let (again, again_body) = send(
        &state,
        Method::POST,
        Some(&signed_body(&nonce, "dave", false)),
    )
    .await;

    assert_eq!(first, StatusCode::OK, "{first_body}");
    assert_eq!(again, StatusCode::FORBIDDEN, "{again_body}");
    assert_eq!(again_body["errcode"], "M_FORBIDDEN", "{again_body}");
    assert!(
        stored(db.pool(), "dave").await.is_none(),
        "no second account"
    );
}

/// A nonce older than its lifetime is refused, judged by the clock the nonce was issued on.
#[tokio::test]
async fn an_expired_nonce_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));
    let issued_at = Utc::now() - NONCE_LIFETIME - Duration::seconds(1);
    let lapsed = nonce::issue(db.pool(), issued_at)
        .await
        .expect("the nonce is issued");

    let (status, body) = send(
        &state,
        Method::POST,
        Some(&signed_body(&lapsed, "erin", false)),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
    assert!(stored(db.pool(), "erin").await.is_none(), "no account");
}

/// A nonce is accepted up to its lifetime and not after, by the injected clock.
#[tokio::test]
async fn a_nonce_lives_for_sixty_seconds() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let now = Utc::now();
    let early = nonce::issue(db.pool(), now).await.expect("issued");
    let late = nonce::issue(db.pool(), now).await.expect("issued");

    let inside = nonce::consume(db.pool(), &early, now + Duration::seconds(59))
        .await
        .expect("consumed");
    let outside = nonce::consume(db.pool(), &late, now + NONCE_LIFETIME)
        .await
        .expect("consumed");

    assert_eq!(NONCE_LIFETIME, Duration::seconds(60), "sixty seconds");
    assert!(inside, "good at 59 s");
    assert!(!outside, "expired at 60 s");
}

/// Issuing a nonce sweeps the expired ones.
#[tokio::test]
async fn issuing_sweeps_expired_nonces() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let now = Utc::now();
    let _old = nonce::issue(db.pool(), now - Duration::minutes(5))
        .await
        .expect("issued");
    assert_eq!(nonce_count(db.pool()).await, 1, "the old one is stored");

    let _fresh = nonce::issue(db.pool(), now).await.expect("issued");

    assert_eq!(
        nonce_count(db.pool()).await,
        1,
        "only the fresh one is left"
    );
}

/// A nonce the server never issued is refused.
#[tokio::test]
async fn an_unknown_nonce_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));

    let (status, body) = send(
        &state,
        Method::POST,
        Some(&signed_body("made-up", "frank", false)),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
}

/// A bad `mac` is a 403 `M_FORBIDDEN`, creates nothing and spends the nonce.
#[tokio::test]
async fn a_bad_mac_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));
    let nonce = get_nonce(&state).await;
    let mut forged = signed_body(&nonce, "grace", true);
    forged["mac"] = json!(mac_for(&nonce, "grace", PASSWORD, false));
    let other = get_nonce(&state).await;
    let mut short = signed_body(&other, "grace", false);
    short["mac"] = json!("abcd");

    let (status, body) = send(&state, Method::POST, Some(&forged)).await;
    let (retry, retry_body) = send(
        &state,
        Method::POST,
        Some(&signed_body(&nonce, "grace", true)),
    )
    .await;
    let (short_status, short_body) = send(&state, Method::POST, Some(&short)).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
    assert_eq!(
        retry,
        StatusCode::FORBIDDEN,
        "the nonce is spent: {retry_body}"
    );
    assert_eq!(short_status, StatusCode::FORBIDDEN, "{short_body}");
    assert!(stored(db.pool(), "grace").await.is_none(), "no account");
}

/// A mac made with another secret does not pass.
#[tokio::test]
async fn a_mac_under_another_secret_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some("a-different-secret"));

    let (status, body) = register_user(&state, "heidi", false).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
}

/// A taken username is a 400 `M_USER_IN_USE`.
#[tokio::test]
async fn a_taken_username_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));
    let (first, first_body) = register_user(&state, "ivan", false).await;

    let (status, body) = register_user(&state, "ivan", true).await;

    assert_eq!(first, StatusCode::OK, "{first_body}");
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_USER_IN_USE", "{body}");
    let account = stored(db.pool(), "ivan").await.expect("the account");
    assert!(!account.is_admin.get(), "the first account is untouched");
}

/// A localpart with characters no nickname may hold registers, with a derived nickname.
#[tokio::test]
async fn a_special_localpart_gets_a_derived_nickname() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));
    let server = state.config.matrix.server_name.clone();

    let (status, body) = register_user(&state, "adm.user=x/y", false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user_id"], format!("@adm.user=x/y:{server}"), "{body}");
    let account = stored(db.pool(), "adm_user_x_y")
        .await
        .expect("the derived nickname");
    let claimed = matrix_account::get_by_localpart(db.pool(), "adm.user=x/y")
        .await
        .expect("the lookup runs")
        .expect("the localpart is claimed");
    assert_eq!(claimed.user_id, account.id, "the Matrix identity");
}

/// A taken nickname gets a suffix, and a taken special localpart is `M_USER_IN_USE`.
#[tokio::test]
async fn special_localparts_collide_by_localpart_not_nickname() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));
    let (first, first_body) = register_user(&state, "kim.l", false).await;
    let (second, second_body) = register_user(&state, "kim=l", false).await;

    let (again, again_body) = register_user(&state, "kim.l", false).await;

    assert_eq!(first, StatusCode::OK, "{first_body}");
    assert_eq!(second, StatusCode::OK, "{second_body}");
    assert!(stored(db.pool(), "kim_l").await.is_some(), "kim_l");
    assert!(stored(db.pool(), "kim_l_2").await.is_some(), "kim_l_2");
    assert_eq!(again, StatusCode::BAD_REQUEST, "{again_body}");
    assert_eq!(again_body["errcode"], "M_USER_IN_USE", "{again_body}");
}

/// A name no rule accepts is a 400 `M_INVALID_USERNAME`.
#[tokio::test]
async fn an_invalid_username_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));

    let (status, body) = register_user(&state, "Not Valid!", false).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_INVALID_USERNAME", "{body}");
}

/// A body without a field is a 400 `M_MISSING_PARAM`.
#[tokio::test]
async fn a_missing_field_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), Some(SECRET));
    let nonce = get_nonce(&state).await;
    let full = signed_body(&nonce, "judy", false);

    for field in ["nonce", "username", "password", "mac"] {
        let mut partial = full.clone();
        let _removed: Option<Value> = partial
            .as_object_mut()
            .expect("the body is an object")
            .remove(field);
        let (status, body) = send(&state, Method::POST, Some(&partial)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {body}");
        assert_eq!(body["errcode"], "M_MISSING_PARAM", "{field}: {body}");
    }
    assert!(stored(db.pool(), "judy").await.is_none(), "no account");
}

/// Without a configured secret the endpoint does not exist: 404 `M_UNRECOGNIZED` for both methods.
#[tokio::test]
async fn the_endpoint_is_absent_without_a_secret() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_for(db.pool(), None);

    let (get_status, get_body) = send(&state, Method::GET, None).await;
    let (post_status, post_body) = send(
        &state,
        Method::POST,
        Some(&signed_body("anything", "mallory", true)),
    )
    .await;

    assert_eq!(get_status, StatusCode::NOT_FOUND, "{get_body}");
    assert_eq!(get_body["errcode"], "M_UNRECOGNIZED", "{get_body}");
    assert_eq!(post_status, StatusCode::NOT_FOUND, "{post_body}");
    assert_eq!(post_body["errcode"], "M_UNRECOGNIZED", "{post_body}");
    assert!(stored(db.pool(), "mallory").await.is_none(), "no account");
    assert_eq!(nonce_count(db.pool()).await, 0, "no nonce was issued");
}
