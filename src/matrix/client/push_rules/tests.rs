//! Tests of the `GET /pushrules` endpoints, through the area's router.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::router;
use crate::{
    models::{
        matrix_account, matrix_device,
        matrix_push_rule::{self, Kind, RuleOverride, StoredRule},
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state,
};

/// A signed-in Matrix account: its row id and access token.
pub(super) struct Signed {
    /// The `users` row id.
    pub(super) id: Uuid,
    /// The access token string.
    pub(super) token: String,
}

/// A user named `nickname` with a Matrix account and a device bound to a fresh token.
pub(super) async fn signed(pool: &PgPool, nickname: &str) -> Signed {
    let user = local_user(pool, nickname).await;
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
            user_id: Some(user.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        id: user.id,
        token: token.token,
    }
}

/// The area's router over `state`.
pub(super) fn app(state: AppState) -> Router {
    router().with_state(state)
}

/// Sends a `GET` of `uri` with `token` as a bearer token, when given.
pub(super) async fn get(state: &AppState, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut builder = Request::get(uri);
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app(state.clone())
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The rule IDs of `kind` in a `global` ruleset.
pub(super) fn ids(global: &Value, kind: &str) -> Vec<String> {
    global[kind]
        .as_array()
        .expect("every kind is listed")
        .iter()
        .filter_map(|rule| rule["rule_id"].as_str().map(str::to_owned))
        .collect()
}

/// The collection forms, with and without the trailing slash, answer with the ruleset.
#[tokio::test]
async fn the_collection_forms_return_the_ruleset() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_get_all").await;

    for uri in ["/v3/pushrules/", "/v3/pushrules"] {
        let (status, body) = get(&state, uri, Some(&who.token)).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(
            ids(&body["global"], "override").first().map(String::as_str),
            Some(".m.rule.master"),
            "{uri} lists the defaults under global"
        );
    }
    for uri in ["/v3/pushrules/global/", "/v3/pushrules/global"] {
        let (status, body) = get(&state, uri, Some(&who.token)).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert!(
            body["underride"].is_array(),
            "{uri} is the bare ruleset: {body}"
        );
        assert_eq!(
            ids(&body, "content"),
            [".m.rule.contains_user_name"],
            "{uri}: the content defaults"
        );
        assert_eq!(
            body["content"][0]["pattern"], "push_get_all",
            "the localpart"
        );
    }
}

/// One rule is returned by kind and ID, a stored change included.
#[tokio::test]
async fn a_single_rule_is_returned() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_get_one").await;
    let change = RuleOverride {
        rule_id: ".m.rule.encrypted".to_owned(),
        enabled: Some(false),
        actions: None,
    };
    matrix_push_rule::upsert_override(db.pool(), who.id, &change)
        .await
        .unwrap();
    let rule = StoredRule {
        kind: "content".to_owned(),
        rule_id: "keyword".to_owned(),
        ordering: 0,
        conditions: json!([]),
        actions: json!(["notify"]),
        pattern: Some("wired".to_owned()),
        enabled: true,
    };
    matrix_push_rule::upsert_rule(db.pool(), who.id, Kind::Content, &rule)
        .await
        .unwrap();

    let (master_status, master) = get(
        &state,
        "/v3/pushrules/global/override/.m.rule.master",
        Some(&who.token),
    )
    .await;
    assert_eq!(master_status, StatusCode::OK, "{master}");
    assert_eq!(master["rule_id"], ".m.rule.master", "the rule");
    assert_eq!(master["default"], true, "a default");

    let (encrypted_status, encrypted) = get(
        &state,
        "/v3/pushrules/global/underride/.m.rule.encrypted",
        Some(&who.token),
    )
    .await;
    assert_eq!(encrypted_status, StatusCode::OK, "{encrypted}");
    assert_eq!(encrypted["enabled"], false, "the override shows");

    let (mine_status, mine) = get(
        &state,
        "/v3/pushrules/global/content/keyword",
        Some(&who.token),
    )
    .await;
    assert_eq!(mine_status, StatusCode::OK, "{mine}");
    assert_eq!(mine["pattern"], "wired", "the user's rule");
    assert_eq!(mine["default"], false, "not a default");
}

/// An absent rule, a wrong kind and an unknown kind are 404 `M_NOT_FOUND`.
#[tokio::test]
async fn an_absent_rule_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_get_absent").await;

    for uri in [
        "/v3/pushrules/global/override/no.such.rule",
        "/v3/pushrules/global/content/.m.rule.master",
        "/v3/pushrules/global/bogus/.m.rule.master",
    ] {
        let (status, body) = get(&state, uri, Some(&who.token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["errcode"], "M_NOT_FOUND", "{uri}: {body}");
    }
}

/// Every endpoint needs an access token.
#[tokio::test]
async fn the_endpoints_need_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    for uri in [
        "/v3/pushrules/",
        "/v3/pushrules/global/",
        "/v3/pushrules/global/override/.m.rule.master",
    ] {
        let (status, body) = get(&state, uri, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {body}");
        assert_eq!(body["errcode"], "M_MISSING_TOKEN", "{uri}: {body}");
    }
}
