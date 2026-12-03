//! Tests for the Matrix protocol's routes (`docs/MATRIX.md`).
//!
//! Only built with the `matrix` feature. Which `PROTOCOLS` values mount the
//! Matrix routers is what the scaffold test below pins down.

#![cfg(test)]

use axum::http::StatusCode;
use wired_be::config::{
    BASE_URL_VAR, Config, DATABASE_URL_VAR, PROTOCOLS_VAR, TEST_BASE_URL, TEST_DATABASE_URL,
};

use crate::common;

/// The `r0` client prefix and `M_UNRECOGNIZED` for unknown `/_matrix` paths.
mod aliases;
/// Password login against the shared Matrix helpers.
mod auth;
/// The federation endpoints that read a room's events and state.
mod federation_events;
/// A remote server walks a space hosted here.
mod federation_hierarchy;
/// A remote server invites a local user to a room it hosts.
mod federation_invites;
/// A remote server joins a user to a room hosted here.
mod federation_joins;
/// The federation endpoints that serve our users' devices and keys.
mod federation_keys;
/// The fake remote server and federating app of the federation test kit.
mod federation_kit;
/// A remote server knocks for a user on a room hosted here.
mod federation_knocks;
/// A remote server asks for a local user's profile.
mod federation_profile_query;
/// A remote server lists the public room directory we publish.
mod federation_public_rooms;
/// A remote inviter rescinds their invite of a local user over `/send`.
mod federation_rescissions;
/// Receiving transactions at `PUT /_matrix/federation/v1/send/{txnId}`.
mod federation_transactions;
/// Leaving rooms and rejecting invites, through the client and federation endpoints.
mod leaving;
/// Rooms of versions 3 to 9.
mod room_versions;
/// Server notices: the admin send endpoint, the notices room and the leave rule.
mod server_notices;
/// Who the user directory finds through rooms.
mod user_directory;

/// The test configuration with `PROTOCOLS` set to `protocols`.
///
/// # Panics
///
/// If `protocols` is not a valid `PROTOCOLS` value; the tests pass fixed ones.
fn config_with_protocols(protocols: &str) -> Config {
    Config::from_lookup(|key| match key {
        DATABASE_URL_VAR => Some(TEST_DATABASE_URL.to_owned()),
        BASE_URL_VAR => Some(TEST_BASE_URL.to_owned()),
        PROTOCOLS_VAR => Some(protocols.to_owned()),
        _ => None,
    })
    .expect("the fixed matrix test config is valid")
}

/// An unknown client path is the Matrix router's 404 with `matrix`, the app fallback without.
#[tokio::test]
async fn an_unknown_client_path_is_routed_to_matrix_only_when_enabled() {
    let db = common::test_db().await;
    let with_matrix = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );
    let without_matrix =
        common::test_app_with_config(db.pool().clone(), config_with_protocols("activitypub"));

    let routed = common::TestRequest::get("/_matrix/client/v3/nonexistent")
        .send(&with_matrix)
        .await;
    assert_eq!(routed.status, StatusCode::NOT_FOUND, "no such endpoint");
    assert_eq!(
        routed.header("x-wired-fallback"),
        None,
        "the Matrix router answers, not the app fallback"
    );
    assert!(
        routed.text().contains("M_UNRECOGNIZED"),
        "with the spec's errcode"
    );

    let fallback = common::TestRequest::get("/_matrix/client/v3/nonexistent")
        .send(&without_matrix)
        .await;
    assert_eq!(fallback.status, StatusCode::NOT_FOUND, "no such endpoint");
    assert_eq!(
        fallback.header("x-wired-fallback"),
        Some("1"),
        "without matrix the app fallback answers"
    );
}

/// Every Matrix prefix is routed to Matrix, not only the client one.
#[tokio::test]
async fn every_matrix_prefix_is_mounted() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    for path in [
        "/_matrix/federation/v1/nonexistent",
        "/_matrix/key/v2/nonexistent",
        "/_matrix/media/v3/nonexistent",
    ] {
        let response = common::TestRequest::get(path).send(&app).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path} is a 404");
        assert_eq!(
            response.header("x-wired-fallback"),
            None,
            "{path} reaches the Matrix router"
        );
    }
}

/// The Matrix 404 is a Matrix error body and carries the spec's CORS origin header.
#[tokio::test]
async fn a_matrix_404_is_a_matrix_error_with_cors() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    let response = common::TestRequest::get("/_matrix/client/v3/nonexistent")
        .header("origin", "https://client.example")
        .send(&app)
        .await;

    assert_eq!(response.status, StatusCode::NOT_FOUND, "no such endpoint");
    assert_eq!(
        response.json_value(),
        serde_json::json!({"errcode": "M_UNRECOGNIZED", "error": "Unrecognized request"}),
        "the spec's body, not the app's {{\"error\"}}"
    );
    assert_eq!(
        response.header("access-control-allow-origin"),
        Some("*"),
        "any origin"
    );
}

/// A preflight under every Matrix prefix is a 204 with the spec's CORS headers.
#[tokio::test]
async fn a_matrix_preflight_is_a_204_with_the_spec_headers() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    for path in [
        "/_matrix/client/v3/nonexistent",
        "/_matrix/federation/v1/nonexistent",
        "/_matrix/key/v2/nonexistent",
        "/_matrix/media/v3/nonexistent",
    ] {
        let response = common::TestRequest::options(path)
            .header("origin", "https://client.example")
            .header("access-control-request-method", "PUT")
            .send(&app)
            .await;

        assert_eq!(response.status, StatusCode::NO_CONTENT, "{path} preflight");
        assert!(response.text().is_empty(), "{path} has no body");
        assert_eq!(
            response.header("access-control-allow-origin"),
            Some("*"),
            "{path} origin"
        );
        assert_eq!(
            response.header("access-control-allow-methods"),
            Some("GET, POST, PUT, DELETE, OPTIONS"),
            "{path} methods"
        );
        assert_eq!(
            response.header("access-control-allow-headers"),
            Some("X-Requested-With, Content-Type, Authorization"),
            "{path} headers"
        );
    }
}

/// `/api/v1` keeps the application's CORS policy with Matrix enabled.
#[tokio::test]
async fn api_v1_responses_are_unchanged_by_matrix() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    let preflight = common::TestRequest::options("/api/v1/instance")
        .header("origin", "https://client.example")
        .header("access-control-request-method", "GET")
        .send(&app)
        .await;
    assert_eq!(
        preflight.status,
        StatusCode::OK,
        "the app's preflight status"
    );
    assert_eq!(
        preflight.header("access-control-allow-methods"),
        Some("GET,POST,PUT,PATCH,DELETE,OPTIONS"),
        "the app's methods, with PATCH"
    );

    let plain = common::TestRequest::get("/api/v1/instance")
        .header("origin", "https://client.example")
        .send(&app)
        .await;
    assert_eq!(plain.status, StatusCode::OK, "the instance document");
    assert_eq!(
        plain.header("access-control-expose-headers"),
        Some("link,x-ratelimit-limit,x-ratelimit-remaining,x-ratelimit-reset"),
        "the app's exposed headers"
    );
    assert_eq!(
        plain.header("access-control-allow-headers"),
        None,
        "no Matrix allow list on an app response"
    );
}

/// The config with `PROTOCOLS` set to `protocols` and `email` as the instance contact.
fn config_with_contact(protocols: &str, email: Option<&str>) -> Config {
    let mut config = config_with_protocols(protocols);
    config.contact_email = email.map(str::to_owned);
    config
}

/// `/.well-known/matrix/server` names the public host with port 443 by default.
#[tokio::test]
async fn well_known_server_names_the_public_host() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    let response = common::TestRequest::get("/.well-known/matrix/server")
        .send(&app)
        .await;

    assert_eq!(response.status, StatusCode::OK, "served");
    assert_eq!(
        response.json_value(),
        serde_json::json!({"m.server": "test.example:443"}),
        "host and the default port"
    );
}

/// `/.well-known/matrix/client` names the public URL and allows any origin.
#[tokio::test]
async fn well_known_client_names_the_base_url_with_cors() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    let response = common::TestRequest::get("/.well-known/matrix/client")
        .send(&app)
        .await;

    assert_eq!(response.status, StatusCode::OK, "served");
    assert_eq!(
        response.json_value(),
        serde_json::json!({"m.homeserver": {"base_url": TEST_BASE_URL}}),
        "the public URL"
    );
    assert_eq!(
        response.header("access-control-allow-origin"),
        Some("*"),
        "any origin may read it"
    );
}

/// `/.well-known/matrix/support` is the admin contact, or 404 without one.
#[tokio::test]
async fn well_known_support_needs_a_contact() {
    let db = common::test_db().await;
    let with_contact = common::test_app_with_config(
        db.pool().clone(),
        config_with_contact("activitypub,matrix", Some("admin@test.example")),
    );
    let without_contact = common::test_app_with_config(
        db.pool().clone(),
        config_with_contact("activitypub,matrix", None),
    );

    let found = common::TestRequest::get("/.well-known/matrix/support")
        .send(&with_contact)
        .await;
    let missing = common::TestRequest::get("/.well-known/matrix/support")
        .send(&without_contact)
        .await;

    assert_eq!(found.status, StatusCode::OK, "a contact is set");
    assert_eq!(
        found.json_value(),
        serde_json::json!({"contacts": [{
            "email_address": "admin@test.example",
            "role": "m.role.admin",
        }]}),
        "the admin contact"
    );
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "no contact");
    assert_eq!(
        missing.json_value()["errcode"],
        "M_NOT_FOUND",
        "a Matrix error"
    );
}

/// Without `matrix`, none of the three documents exists: the app fallback answers.
#[tokio::test]
async fn well_known_documents_are_absent_without_matrix() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_contact("activitypub", Some("admin@test.example")),
    );

    for path in [
        "/.well-known/matrix/server",
        "/.well-known/matrix/client",
        "/.well-known/matrix/support",
        "/_matrix/client/versions",
        "/_matrix/federation/v1/version",
    ] {
        let response = common::TestRequest::get(path).send(&app).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path} is a 404");
        assert_eq!(
            response.header("x-wired-fallback"),
            Some("1"),
            "{path} reaches the app fallback"
        );
    }
}

/// `GET /_matrix/client/versions` needs no auth and lists `v1.11` to `v1.15`.
#[tokio::test]
async fn client_versions_lists_the_supported_versions() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    let response = common::TestRequest::get("/_matrix/client/versions")
        .send(&app)
        .await;

    assert_eq!(response.status, StatusCode::OK, "no authentication needed");
    assert_eq!(
        response.json_value(),
        serde_json::json!({
            "versions": ["v1.11", "v1.12", "v1.13", "v1.14", "v1.15"],
            "unstable_features": {},
        }),
        "the supported versions"
    );
    assert_eq!(
        response.header("access-control-allow-origin"),
        Some("*"),
        "Matrix CORS"
    );
}

/// `GET /_matrix/federation/v1/version` names `WiredBE` and the crate version.
#[tokio::test]
async fn federation_version_names_the_software() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    let response = common::TestRequest::get("/_matrix/federation/v1/version")
        .send(&app)
        .await;

    assert_eq!(response.status, StatusCode::OK, "served");
    assert_eq!(
        response.json_value(),
        serde_json::json!({"server": {"name": "WiredBE", "version": env!("CARGO_PKG_VERSION")}}),
        "the software name and version"
    );
}

/// `WebFinger` lists the Matrix URI as an alias once the account has a Matrix identity.
#[tokio::test]
async fn webfinger_aliases_the_matrix_identifier() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let config = config_with_protocols("activitypub,matrix");
    let server_name = config.matrix.server_name.clone();
    let app = common::test_app_with_config(pool.clone(), config);
    let enrolled = common::create_local_user(&pool, "mxfinger").await;
    let _plain = common::create_local_user(&pool, "plainfinger").await;
    let claimed = wired_be::models::matrix_account::insert_new(&pool, enrolled.id, "mxfinger")
        .await
        .expect("the claim writes");
    assert!(claimed, "the localpart was free");

    let with_identity =
        common::TestRequest::get("/.well-known/webfinger?resource=acct%3Amxfinger%40test.example")
            .send(&app)
            .await;
    let without_identity = common::TestRequest::get(
        "/.well-known/webfinger?resource=acct%3Aplainfinger%40test.example",
    )
    .send(&app)
    .await;

    assert_eq!(with_identity.status, StatusCode::OK, "resolves");
    assert_eq!(
        with_identity.json_value()["aliases"],
        serde_json::json!([
            format!("{TEST_BASE_URL}/users/mxfinger"),
            format!("matrix:u/mxfinger:{server_name}"),
        ]),
        "the actor id, then the Matrix URI"
    );
    assert_eq!(
        without_identity.json_value()["aliases"],
        serde_json::json!([format!("{TEST_BASE_URL}/users/plainfinger")]),
        "no Matrix identity, no Matrix alias"
    );
}

/// `NodeInfo` lists `matrix` in `metadata.features` only while Matrix is enabled.
#[tokio::test]
async fn nodeinfo_lists_the_matrix_feature_when_enabled() {
    let db = common::test_db().await;
    let with_matrix = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );
    let without_matrix =
        common::test_app_with_config(db.pool().clone(), config_with_protocols("activitypub"));

    let enabled = common::TestRequest::get("/nodeinfo/2.1")
        .send(&with_matrix)
        .await;
    let disabled = common::TestRequest::get("/nodeinfo/2.1")
        .send(&without_matrix)
        .await;

    assert_eq!(enabled.status, StatusCode::OK, "served");
    let listed = enabled.json_value()["metadata"]["features"].clone();
    assert!(
        listed
            .as_array()
            .is_some_and(|list| list.contains(&serde_json::json!("matrix"))),
        "matrix is listed: {listed}"
    );
    assert_eq!(
        enabled.json_value()["protocols"],
        serde_json::json!(["activitypub"]),
        "NodeInfo has no protocol name for Matrix"
    );
    let unlisted = disabled.json_value()["metadata"]["features"].clone();
    assert!(
        unlisted
            .as_array()
            .is_some_and(|list| !list.contains(&serde_json::json!("matrix"))),
        "matrix is not listed: {unlisted}"
    );
}

/// The config with `PROTOCOLS` set to `protocols` and Matrix registration set to `registration`.
fn config_with_registration(
    protocols: &str,
    registration: wired_be::config::MatrixRegistration,
) -> Config {
    let mut config = config_with_protocols(protocols);
    config.matrix.registration = registration;
    config
}

/// `GET /_matrix/client/v1/auth_metadata` serves every field, needs no auth and carries CORS.
#[tokio::test]
async fn auth_metadata_serves_every_field() {
    let db = common::test_db().await;
    let mut config = config_with_registration(
        "activitypub,matrix",
        wired_be::config::MatrixRegistration::Closed,
    );
    "https://app.test.example".clone_into(&mut config.frontend_base_url);
    let app = common::test_app_with_config(db.pool().clone(), config);

    let response = common::TestRequest::get("/_matrix/client/v1/auth_metadata")
        .send(&app)
        .await;

    assert_eq!(response.status, StatusCode::OK, "no authentication needed");
    let base = TEST_BASE_URL.trim_end_matches('/');
    assert_eq!(
        response.json_value(),
        serde_json::json!({
            "issuer": format!("{base}/"),
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "revocation_endpoint": format!("{base}/oauth/revoke"),
            "registration_endpoint": format!("{base}/oauth/register"),
            "response_types_supported": ["code"],
            "response_modes_supported": ["query", "fragment"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "account_management_uri": "https://app.test.example/matrix/account",
            "account_management_actions_supported": [
                "org.matrix.profile",
                "org.matrix.sessions_list",
                "org.matrix.session_view",
                "org.matrix.session_end",
                "org.matrix.cross_signing_reset",
            ],
        }),
        "the metadata document, without a prompt while registration is closed"
    );
    assert_eq!(
        response.header("access-control-allow-origin"),
        Some("*"),
        "Matrix CORS"
    );
}

/// `prompt_values_supported` is `["create"]` only while Matrix registration is open.
#[tokio::test]
async fn auth_metadata_prompt_follows_registration() {
    use wired_be::config::MatrixRegistration;

    let db = common::test_db().await;
    for (registration, expected) in [
        (
            MatrixRegistration::Open,
            Some(serde_json::json!(["create"])),
        ),
        (MatrixRegistration::Token, None),
        (MatrixRegistration::Closed, None),
    ] {
        let app = common::test_app_with_config(
            db.pool().clone(),
            config_with_registration("activitypub,matrix", registration),
        );
        let response = common::TestRequest::get("/_matrix/client/v1/auth_metadata")
            .send(&app)
            .await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "served for {registration:?}"
        );
        assert_eq!(
            response.json_value().get("prompt_values_supported"),
            expected.as_ref(),
            "prompt for {registration:?}"
        );
    }
}

/// Without `matrix` the metadata route does not exist: the app fallback answers.
#[tokio::test]
async fn auth_metadata_is_absent_without_matrix() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(db.pool().clone(), config_with_protocols("activitypub"));

    let response = common::TestRequest::get("/_matrix/client/v1/auth_metadata")
        .send(&app)
        .await;

    assert_eq!(response.status, StatusCode::NOT_FOUND, "no such route");
    assert_eq!(
        response.header("x-wired-fallback"),
        Some("1"),
        "the app fallback answers"
    );
}
