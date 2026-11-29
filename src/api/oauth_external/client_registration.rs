//! Where `POST /oauth/register` goes: the external login's account
//! registration, or a Matrix client's RFC 7591 registration.
//!
//! Both own the path (the Matrix OAuth 2.0 API fixes `/oauth/register`, as
//! does Pleroma's external login), so the route stays this router's and
//! [`route`] tells them apart. While Matrix is enabled, a request with a JSON
//! body and no top-level `state` is a client registration, because the account
//! registration always carries the `state` the provider callback handed the
//! frontend. The client registration is answered by
//! `crate::matrix::oauth_register`; every other request, and every request
//! while Matrix is off, is left untouched for the account registration.

use axum::{
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderMap, header::CONTENT_TYPE},
    response::{IntoResponse as _, Response},
};
use serde_json::Value;

use crate::{
    api::oauth::json_media::is_json_media_type, error::AppError, protocols::ProtocolId,
    state::AppState,
};

/// The most body bytes read to tell the two apart; a client registration is far smaller.
const SNIFF_LIMIT: usize = 64 * 1024;

/// Which registration a request is.
#[derive(Debug)]
pub(super) enum Routed {
    /// A Matrix client registration, already answered.
    Client(Response),
    /// The account registration of an external login, with its request intact.
    Account(Request),
}

/// Whether the request is a client registration: a JSON body with no `state`.
///
/// A body that is not valid JSON counts too, so the client gets RFC 7591's
/// `invalid_client_metadata` rather than the account flow's error.
fn is_client_registration(headers: &HeaderMap, body: &[u8]) -> bool {
    let json_body = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_json_media_type);
    let has_state =
        serde_json::from_slice::<Value>(body).is_ok_and(|document| document.get("state").is_some());
    json_body && !has_state
}

/// Sends the request to the Matrix registration endpoint and answers with its response.
#[cfg(feature = "matrix")]
fn answer(state: &AppState, request: Request) -> impl Future<Output = Response> {
    use tower::ServiceExt as _;

    let routes = crate::matrix::oauth_register::router(state).with_state(state.clone());
    async move {
        match routes.oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        }
    }
}

/// Without the `matrix` feature nothing is routed here, since `PROTOCOLS` cannot name Matrix.
#[cfg(not(feature = "matrix"))]
fn answer(_state: &AppState, _request: Request) -> std::future::Ready<Response> {
    std::future::ready(AppError::NotImplemented.into_response())
}

/// Decides where `request` goes, answering it when it is a client registration.
pub(super) async fn route(state: &AppState, request: Request) -> Routed {
    if !state.config.protocols.contains(ProtocolId::Matrix) {
        return Routed::Account(request);
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, SNIFF_LIMIT).await else {
        let refused = AppError::PayloadTooLarge("The request body is too large".to_owned());
        return Routed::Client(refused.into_response());
    };
    let client = is_client_registration(&parts.headers, &bytes);
    let rebuilt = Request::from_parts(parts, Body::from(bytes));
    if client {
        Routed::Client(answer(state, rebuilt).await)
    } else {
        Routed::Account(rebuilt)
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    /// Headers with `content_type`.
    fn headers(content_type: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let _previous: Option<HeaderValue> = headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_str(content_type).expect("a header value"),
        );
        headers
    }

    #[test]
    fn a_json_body_without_state_is_a_client_registration() {
        let json = headers("application/json; charset=utf-8");
        assert!(
            is_client_registration(&json, br#"{"client_name": "App"}"#),
            "RFC 7591 metadata"
        );
        assert!(
            is_client_registration(&json, b"{not json"),
            "malformed JSON still goes to the endpoint that explains it"
        );
        assert!(is_client_registration(&json, b"[]"), "not an object");
    }

    #[test]
    fn the_account_registration_stays_with_its_flow() {
        let json = headers("application/json");
        assert!(
            !is_client_registration(&json, br#"{"state": "abc", "nickname": "x"}"#),
            "a JSON body with a state"
        );
        let form = headers("application/x-www-form-urlencoded");
        assert!(
            !is_client_registration(&form, b"state=abc&nickname=x"),
            "a form"
        );
        assert!(
            !is_client_registration(&HeaderMap::new(), b"{}"),
            "no content type"
        );
    }

    #[tokio::test]
    async fn a_request_is_untouched_while_matrix_is_off() {
        let state = crate::test_support::lazy_state();
        let request = Request::post("/oauth/register")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"client_name": "App"}"#))
            .unwrap();
        let routed = route(&state, request).await;
        assert!(
            matches!(routed, Routed::Account(_)),
            "the default config does not run Matrix"
        );
    }
}
