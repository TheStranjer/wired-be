//! `POST /oauth/register` (RFC 7591 dynamic client registration), mounted
//! only with the `matrix` feature and `PROTOCOLS=...,matrix`.

#![cfg(test)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use wired_be::config::{
    BASE_URL_VAR, Config, DATABASE_URL_VAR, PROTOCOLS_VAR, RATE_LIMITS_ENABLED_VAR,
    RATE_LIMITS_VAR, TEST_BASE_URL, TEST_DATABASE_URL,
};

use crate::common;

/// The redirect URI the default registration uses.
const WEB_REDIRECT: &str = "https://app.example.com/callback";

/// The columns of a stored registration the tests check.
#[derive(Debug, sqlx::FromRow)]
struct StoredApp {
    /// `client_name`.
    client_name: String,
    /// `redirect_uris`.
    redirect_uris: String,
    /// `trusted`.
    trusted: bool,
    /// `client_uri`.
    client_uri: Option<String>,
    /// `logo_uri`.
    logo_uri: Option<String>,
    /// `tos_uri`.
    tos_uri: Option<String>,
    /// `policy_uri`.
    policy_uri: Option<String>,
}

/// The test configuration running `protocols`, with the rate limiter on or off.
///
/// # Panics
///
/// If the fixed values are not a valid configuration.
fn config_for(protocols: &str, limited: bool) -> Config {
    Config::from_lookup(|key| match key {
        DATABASE_URL_VAR => Some(TEST_DATABASE_URL.to_owned()),
        BASE_URL_VAR => Some(TEST_BASE_URL.to_owned()),
        PROTOCOLS_VAR => Some(protocols.to_owned()),
        RATE_LIMITS_ENABLED_VAR => Some(limited.to_string()),
        RATE_LIMITS_VAR => Some(String::new()),
        _ => None,
    })
    .expect("the fixed matrix test config is valid")
}

/// The app with Matrix enabled.
fn matrix_app(pool: PgPool) -> Router {
    common::test_app_with_config(pool, config_for("activitypub,matrix", false))
}

/// A web registration of `https://example.com/`, with `overrides` applied.
fn web_body(overrides: &Value) -> Value {
    let mut body = json!({
        "client_name": "My App",
        "client_uri": "https://example.com/",
        "logo_uri": "https://example.com/logo.png",
        "tos_uri": "https://example.com/tos.html",
        "policy_uri": "https://example.com/policy.html",
        "redirect_uris": [WEB_REDIRECT],
        "token_endpoint_auth_method": "none",
        "response_types": ["code"],
        "grant_types": ["authorization_code", "refresh_token"],
        "application_type": "web",
    });
    if let (Some(fields), Some(extra)) = (body.as_object_mut(), overrides.as_object()) {
        for (key, value) in extra {
            drop(fields.insert(key.clone(), value.clone()));
        }
    }
    body
}

/// Sends `body` to `POST /oauth/register`.
async fn register(app: &Router, body: &Value) -> common::TestResponse {
    common::TestRequest::post("/oauth/register")
        .json(body)
        .send(app)
        .await
}

/// Asserts `response` is a 400 in RFC 7591's format with `error`.
fn assert_refused(response: &common::TestResponse, error: &str, who: &str) {
    common::assert_answer(response, StatusCode::BAD_REQUEST, who);
    let body = response.json_value();
    assert_eq!(body["error"], error, "{who}: the RFC 7591 error code");
    assert!(
        body["error_description"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "{who}: says what was wrong"
    );
}

/// A valid web registration is answered 201 with the id and the metadata, and stored.
#[tokio::test]
async fn a_web_client_registers() {
    let db = common::test_db().await;
    let app = matrix_app(db.pool().clone());

    let response = register(&app, &web_body(&json!({}))).await;

    common::assert_answer(&response, StatusCode::CREATED, "a valid registration");
    let body = response.json_value();
    let client_id = body["client_id"].as_str().expect("a client_id");
    assert!(!client_id.is_empty(), "the id is not empty");
    assert!(
        body["client_id_issued_at"]
            .as_i64()
            .is_some_and(|at| at > 0),
        "the issue time"
    );
    assert!(
        body.get("client_secret").is_none(),
        "public clients get no secret"
    );
    let mut expected = web_body(&json!({}));
    expected["client_id"] = body["client_id"].clone();
    expected["client_id_issued_at"] = body["client_id_issued_at"].clone();
    assert_eq!(body, expected, "every accepted field is returned");

    let row: StoredApp = sqlx::query_as(
        "SELECT client_name, redirect_uris, trusted, client_uri, logo_uri, tos_uri, policy_uri
         FROM oauth_apps WHERE client_id = $1",
    )
    .bind(client_id)
    .fetch_one(db.pool())
    .await
    .expect("the app is stored");
    assert_eq!(row.client_name, "My App", "name");
    assert_eq!(row.redirect_uris, WEB_REDIRECT, "redirect URIs");
    assert!(!row.trusted, "an open registration is never trusted");
    assert_eq!(
        row.client_uri.as_deref(),
        Some("https://example.com/"),
        "client_uri"
    );
    assert_eq!(
        row.logo_uri.as_deref(),
        Some("https://example.com/logo.png"),
        "logo_uri"
    );
    assert_eq!(
        row.tos_uri.as_deref(),
        Some("https://example.com/tos.html"),
        "tos_uri"
    );
    assert_eq!(
        row.policy_uri.as_deref(),
        Some("https://example.com/policy.html"),
        "policy_uri"
    );
}

/// A native client registers with a private-use scheme and with loopback URIs.
#[tokio::test]
async fn a_native_client_registers() {
    let db = common::test_db().await;
    let app = matrix_app(db.pool().clone());
    let body = web_body(&json!({
        "application_type": "native",
        "redirect_uris": [
            "com.example.app:/callback",
            "http://127.0.0.1:8123/callback",
            "http://[::1]/callback",
        ],
    }));

    let response = register(&app, &body).await;

    common::assert_answer(&response, StatusCode::CREATED, "a native registration");
    let answer = response.json_value();
    assert_eq!(answer["application_type"], "native", "the type");
    assert_eq!(answer["redirect_uris"], body["redirect_uris"], "the URIs");
}

/// Only the metadata the client sent is returned; the defaults are a web authorization-code client.
#[tokio::test]
async fn a_minimal_registration_gets_the_defaults() {
    let db = common::test_db().await;
    let app = matrix_app(db.pool().clone());
    let body = json!({
        "client_name": "Tiny",
        "client_uri": "https://example.com",
        "redirect_uris": ["https://example.com/cb"],
    });

    let response = register(&app, &body).await;

    common::assert_answer(&response, StatusCode::CREATED, "a minimal registration");
    let answer = response.json_value();
    assert_eq!(answer["application_type"], "web", "web by default");
    assert_eq!(
        answer["grant_types"],
        json!(["authorization_code"]),
        "grants"
    );
    assert_eq!(answer["response_types"], json!(["code"]), "response types");
    assert_eq!(answer["token_endpoint_auth_method"], "none", "public");
    assert!(
        answer.get("logo_uri").is_none(),
        "an absent logo stays absent"
    );
}

/// Each redirect URI rule refuses with `invalid_redirect_uri`.
#[tokio::test]
async fn bad_redirect_uris_are_refused() {
    let db = common::test_db().await;
    let app = matrix_app(db.pool().clone());
    let cases: [(&str, &str, &str); 12] = [
        ("web", "http://example.com/callback", "web needs https"),
        (
            "web",
            "https://other.example/callback",
            "web stays on the client domain",
        ),
        (
            "web",
            "https://example.com.evil.example/cb",
            "a lookalike domain",
        ),
        ("web", "https://example.com/cb#frag", "no fragment"),
        ("web", "https://user:pw@example.com/cb", "no credentials"),
        (
            "web",
            "com.example.app:/callback",
            "web has no private-use scheme",
        ),
        ("web", "http://localhost/", "web has no loopback"),
        (
            "native",
            "example:/callback",
            "the scheme must be the reversed domain",
        ),
        ("native", "com.example.app://callback", "no authority"),
        (
            "native",
            "http://example.com/callback",
            "http only on loopback",
        ),
        (
            "native",
            "https://localhost/callback",
            "https must be on the client domain",
        ),
        ("native", "com.example.app:/cb#frag", "no fragment"),
    ];
    for (kind, uri, why) in cases {
        let body = web_body(&json!({ "application_type": kind, "redirect_uris": [uri] }));
        let response = register(&app, &body).await;
        assert_refused(
            &response,
            "invalid_redirect_uri",
            &format!("{kind} {uri} ({why})"),
        );
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM oauth_apps")
        .fetch_one(db.pool())
        .await
        .expect("the count");
    assert_eq!(count, 0, "a refused registration stores nothing");
}

/// Bad metadata is `invalid_client_metadata`, in RFC 7591's format.
#[tokio::test]
async fn bad_metadata_is_refused() {
    let db = common::test_db().await;
    let app = matrix_app(db.pool().clone());
    let mut missing_uri = web_body(&json!({}));
    drop(
        missing_uri
            .as_object_mut()
            .expect("an object")
            .remove("client_uri"),
    );
    let refused = [
        (missing_uri, "no client_uri"),
        (
            web_body(&json!({ "client_uri": "http://example.com/" })),
            "client_uri over http",
        ),
        (web_body(&json!({ "client_name": "" })), "an empty name"),
        (
            web_body(&json!({ "redirect_uris": [] })),
            "no redirect URIs",
        ),
        (
            web_body(&json!({ "logo_uri": "http://example.com/l.png" })),
            "logo over http",
        ),
        (
            web_body(&json!({ "application_type": "desktop" })),
            "unknown type",
        ),
        (
            web_body(&json!({ "response_types": ["token"] })),
            "implicit flow",
        ),
        (
            web_body(&json!({ "grant_types": ["refresh_token"] })),
            "no code grant",
        ),
        (
            web_body(&json!({ "token_endpoint_auth_method": "client_secret_basic" })),
            "a confidential method",
        ),
        (
            web_body(&json!({ "token_endpoint_auth_method": "client_secret_post" })),
            "another confidential method",
        ),
    ];
    for (body, why) in refused {
        let response = register(&app, &body).await;
        assert_refused(&response, "invalid_client_metadata", why);
    }
}

/// The registered `client_name`, `client_uri` and `logo_uri` reach the authorize flow's JSON.
#[tokio::test]
async fn the_app_info_reaches_the_authorize_flow() {
    let db = common::test_db().await;
    let app = matrix_app(db.pool().clone());
    let registered = register(&app, &web_body(&json!({}))).await;
    common::assert_answer(&registered, StatusCode::CREATED, "registration");
    let client_id = registered.json_value()["client_id"]
        .as_str()
        .expect("a client_id")
        .to_owned();
    let path = format!(
        "/oauth/authorize?response_type=code&client_id={client_id}&redirect_uri={WEB_REDIRECT}&state=s"
    );

    let response = common::TestRequest::get(&path)
        .header("accept", "application/json")
        .send(&app)
        .await;

    common::assert_answer(&response, StatusCode::OK, "the consent description");
    let body = response.json_value();
    assert_eq!(body["app"]["name"], "My App", "the name");
    assert_eq!(
        body["app"]["client_uri"], "https://example.com/",
        "the homepage"
    );
    assert_eq!(
        body["app"]["logo_uri"], "https://example.com/logo.png",
        "the logo"
    );
}

/// An app that registered without the metadata describes it as `null`.
#[tokio::test]
async fn an_app_without_client_info_describes_nulls() {
    let db = common::test_db().await;
    let plain = common::create_app(db.pool(), "read").await;
    let app = matrix_app(db.pool().clone());
    let path = format!(
        "/oauth/authorize?response_type=code&client_id={}&redirect_uri=https://client.example/callback",
        plain.client_id
    );

    let response = common::TestRequest::get(&path)
        .header("accept", "application/json")
        .send(&app)
        .await;

    common::assert_answer(&response, StatusCode::OK, "the consent description");
    let body = response.json_value();
    assert_eq!(body["app"]["client_uri"], Value::Null, "no homepage");
    assert_eq!(body["app"]["logo_uri"], Value::Null, "no logo");
}

/// Without Matrix in `PROTOCOLS` the path keeps its external-login meaning and registers no client.
#[tokio::test]
async fn no_client_registers_without_matrix() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(db.pool().clone(), config_for("activitypub", false));

    let response = register(&app, &web_body(&json!({}))).await;

    assert!(
        response.status.is_client_error(),
        "the account registration refuses a body without a state: {}",
        response.text()
    );
    assert!(
        response.json_value().get("client_id").is_none(),
        "no client id is issued"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM oauth_apps")
        .fetch_one(db.pool())
        .await
        .expect("the count");
    assert_eq!(count, 0, "no app is stored");
}

/// With Matrix on, the external login's account registration still answers its own requests.
#[tokio::test]
async fn the_account_registration_keeps_its_path() {
    let db = common::test_db().await;
    let app = matrix_app(db.pool().clone());

    let response = register(&app, &json!({ "state": "unknown", "nickname": "someone" })).await;

    assert!(
        response.status.is_client_error(),
        "an unknown state is refused by the account flow: {}",
        response.text()
    );
    assert!(
        response.json_value().get("client_id").is_none(),
        "it is not a client registration"
    );
    assert!(
        response.json_value().get("error_description").is_none(),
        "and not in RFC 7591's format"
    );
}

/// Registration shares app registration's `oauth_app_creation` bucket: 5 per 900 s.
#[tokio::test]
async fn registration_is_rate_limited_like_app_registration() {
    let db = common::test_db().await;
    let app = common::test_app_with_frozen_limiter(
        db.pool().clone(),
        config_for("activitypub,matrix", true),
    );
    let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)), 40_009);
    for _ in 0..5 {
        let response = common::TestRequest::post("/oauth/register")
            .json(&web_body(&json!({})))
            .peer(peer)
            .send(&app)
            .await;
        common::assert_answer(&response, StatusCode::CREATED, "within the budget");
        assert_eq!(
            response.header("x-ratelimit-limit"),
            Some("5"),
            "five per window"
        );
    }

    let refused = common::TestRequest::post("/oauth/register")
        .json(&web_body(&json!({})))
        .peer(peer)
        .send(&app)
        .await;

    common::assert_answer(
        &refused,
        StatusCode::TOO_MANY_REQUESTS,
        "the sixth registration",
    );
}
