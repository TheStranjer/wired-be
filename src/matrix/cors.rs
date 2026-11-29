//! CORS for the Matrix routes, as the client-server spec's "Web Browser Clients".
//!
//! Every `/_matrix` response, success or error, carries
//! `Access-Control-Allow-Origin: *`, and a preflight answers 204 with
//! `Access-Control-Allow-Methods: GET, POST, PUT, DELETE, OPTIONS` and
//! `Access-Control-Allow-Headers: X-Requested-With, Content-Type, Authorization`.
//! The layers here are applied once to the whole Matrix router
//! ([`crate::matrix::router`]), so a new route cannot miss them. The
//! application-wide CORS policy (`crate::middleware`) skips `/_matrix` paths.

use axum::{
    extract::Request,
    http::{
        HeaderName, HeaderValue, Method, StatusCode,
        header::{self, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS},
    },
    middleware::Next,
    response::Response,
};
use tower_http::cors::{Any, CorsLayer};

/// The `Access-Control-Allow-Methods` value, spelled as the spec spells it.
const ALLOW_METHODS: &str = "GET, POST, PUT, DELETE, OPTIONS";
/// The `Access-Control-Allow-Headers` value, spelled as the spec spells it.
const ALLOW_HEADERS: &str = "X-Requested-With, Content-Type, Authorization";

/// The spec's CORS policy for the Matrix routes.
pub fn layer() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            HeaderName::from_static("x-requested-with"),
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
        ])
}

/// Makes a preflight answer the spec's: 204, with the spec's spelling of the allow lists.
///
/// Wrap it around [`layer`]: the CORS layer answers an `OPTIONS` itself, with
/// a 200 and its own spelling of the lists, so only the layer outside it can
/// change them.
pub async fn preflight_answer(request: Request, next: Next) -> Response {
    let preflight = request.method() == Method::OPTIONS;
    let mut response = next.run(request).await;
    if preflight && response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::NO_CONTENT;
        // `insert` replaces the CORS layer's own spelling; `extend` would append to it.
        let headers = response.headers_mut();
        drop(headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static(ALLOW_METHODS),
        ));
        drop(headers.insert(
            ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(ALLOW_HEADERS),
        ));
    }
    response
}
