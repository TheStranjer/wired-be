//! Tests of the conventions every `/_matrix` route carries: the fallbacks and CORS.

use axum::{
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode},
    routing::get,
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::*;

/// A handler that answers 200.
async fn ok() -> &'static str {
    "ok"
}

/// A client family with one `GET /_matrix/client/ok` route, under the conventions.
fn app() -> Router {
    with_conventions(Router::new().nest(CLIENT_PREFIX, family(Router::new().route("/ok", get(ok)))))
}

/// Sends `method` `path` to [`app`], reporting status, headers and body.
async fn send(method: Method, path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body.to_vec())
}

/// The prefixes are the spec's four `/_matrix` families.
#[test]
fn prefixes_are_the_spec_families() {
    assert_eq!(CLIENT_PREFIX, "/_matrix/client", "client prefix");
    assert_eq!(
        FEDERATION_PREFIX, "/_matrix/federation",
        "federation prefix"
    );
    assert_eq!(KEY_PREFIX, "/_matrix/key", "key prefix");
    assert_eq!(MEDIA_PREFIX, "/_matrix/media", "media prefix");
    assert_eq!(SYNAPSE_PREFIX, "/_synapse", "Synapse admin prefix");
}

/// Composing the router must not panic (overlapping or empty nests would).
#[tokio::test]
async fn the_router_builds() {
    let _router: Router<AppState> = router(&crate::test_support::lazy_state());
}

/// A route that exists answers 200 with the CORS origin header.
#[tokio::test]
async fn a_200_carries_cors() {
    let (status, headers, body) = send(Method::GET, "/_matrix/client/ok").await;
    assert_eq!(status, StatusCode::OK, "the route answers");
    assert_eq!(body, b"ok", "its own body");
    assert_eq!(headers["access-control-allow-origin"], "*", "any origin");
}

/// An unknown path is 404 `M_UNRECOGNIZED`, with CORS.
#[tokio::test]
async fn an_unknown_path_is_a_404_m_unrecognized_with_cors() {
    let (status, headers, body) = send(Method::GET, "/_matrix/client/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown path");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"errcode": "M_UNRECOGNIZED", "error": "Unrecognized request"}),
        "the spec's body"
    );
    assert_eq!(headers["access-control-allow-origin"], "*", "any origin");
}

/// A wrong method on a known path is 405 `M_UNRECOGNIZED`, with CORS.
#[tokio::test]
async fn a_wrong_method_is_a_405_m_unrecognized_with_cors() {
    let (status, headers, body) = send(Method::POST, "/_matrix/client/ok").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "wrong method");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"errcode": "M_UNRECOGNIZED", "error": "Unrecognized request"}),
        "the spec's body"
    );
    assert_eq!(headers["access-control-allow-origin"], "*", "any origin");
}

/// A preflight is 204 with the spec's headers, on a known path and an unknown one.
#[tokio::test]
async fn a_preflight_is_a_204_with_the_spec_headers() {
    for path in ["/_matrix/client/ok", "/_matrix/client/nope"] {
        let (status, headers, body) = send(Method::OPTIONS, path).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{path} preflight");
        assert!(body.is_empty(), "{path} has no body");
        assert_eq!(headers["access-control-allow-origin"], "*", "{path} origin");
        assert_eq!(
            headers["access-control-allow-methods"], "GET, POST, PUT, DELETE, OPTIONS",
            "{path} methods"
        );
        assert_eq!(
            headers["access-control-allow-headers"],
            "X-Requested-With, Content-Type, Authorization",
            "{path} headers"
        );
    }
}

/// The real router answers any unknown `/_matrix` path 404 `M_UNRECOGNIZED`, with CORS.
#[tokio::test]
async fn an_unknown_family_is_a_404_m_unrecognized_with_cors() {
    let state = crate::test_support::lazy_state();
    for path in ["/_matrix/unknown", "/_matrix/foo/bar", "/_matrix"] {
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        let response = router(&state)
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(
            response.headers()["access-control-allow-origin"],
            "*",
            "{path} has CORS"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"errcode": "M_UNRECOGNIZED", "error": "Unrecognized request"}),
            "{path} has the spec's body"
        );
    }
}
