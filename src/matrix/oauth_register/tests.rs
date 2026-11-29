//! Tests of the registration endpoint that never reach the database: the
//! RFC 7591 error format of its refusals. The stored rows, the 201 answer and
//! the rate limit are covered by `tests/api/matrix_oauth_register.rs`.

use axum::{
    body::Body,
    http::{Request, header::CONTENT_TYPE},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::*;
use crate::test_support::lazy_state;

/// Posts `body` to the endpoint, answering the status and the JSON body.
async fn send(body: &str) -> (StatusCode, Value) {
    let state = lazy_state();
    let request = Request::post("/oauth/register")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = router(&state)
        .with_state(state)
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn a_body_that_is_not_json_is_invalid_client_metadata() {
    let (status, body) = send("{not json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a 400");
    assert_eq!(body["error"], "invalid_client_metadata", "RFC 7591's code");
    assert!(body["error_description"].is_string(), "with a description");
}

#[tokio::test]
async fn a_body_that_is_not_an_object_is_invalid_client_metadata() {
    for text in ["[]", "\"text\"", "null", "{\"client_name\": 5}"] {
        let (status, body) = send(text).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text} is a 400");
        assert_eq!(body["error"], "invalid_client_metadata", "{text}");
    }
}

#[tokio::test]
async fn a_refusal_is_in_rfc_7591_format_not_matrixs() {
    let request = json!({
        "client_name": "App",
        "client_uri": "https://example.com/",
        "redirect_uris": ["http://example.com/cb"],
    });
    let (status, body) = send(&request.to_string()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a 400");
    assert_eq!(body["error"], "invalid_redirect_uri", "RFC 7591's code");
    assert!(body.get("errcode").is_none(), "no Matrix errcode");
}

#[test]
fn the_registered_answer_echoes_the_accepted_metadata() {
    let raw = json!({
        "client_name": "App",
        "client_uri": "https://example.com/",
        "redirect_uris": ["com.example.app:/cb"],
        "application_type": "native",
    });
    let accepted = validate(&serde_json::from_value(raw).unwrap()).unwrap();
    let answer = serde_json::to_value(registered("id".to_owned(), 7, accepted)).unwrap();
    assert_eq!(
        answer,
        json!({
            "client_id": "id",
            "client_id_issued_at": 7,
            "client_name": "App",
            "client_uri": "https://example.com/",
            "redirect_uris": ["com.example.app:/cb"],
            "token_endpoint_auth_method": "none",
            "response_types": ["code"],
            "grant_types": ["authorization_code"],
            "application_type": "native",
        }),
        "absent links are left out"
    );
}
