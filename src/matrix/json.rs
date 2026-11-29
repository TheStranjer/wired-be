//! The request-body extractor of every Matrix handler.
//!
//! [`MatrixJson`] reads the body and deserializes it as JSON. A body that is
//! not JSON is `M_NOT_JSON`, JSON of the wrong shape `M_BAD_JSON`, and a body
//! over the size limit `M_TOO_LARGE`, all in the Matrix error shape: handlers
//! under `/_matrix` take this and never `axum::Json`, whose rejections are
//! plain text.

use axum::{
    body::Bytes,
    extract::{FromRequest, Request},
    http::StatusCode,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::error::MatrixError;

/// The JSON body of a request, deserialized into `T`.
///
/// Like every body extractor it consumes the body, so it must be the last
/// argument of a handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatrixJson<T>(pub T);

impl<T, S> FromRequest<S> for MatrixJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = MatrixError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state).await.map_err(|rejection| {
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                MatrixError::too_large("Request body too large")
            } else {
                MatrixError::not_json("Could not read the request body")
            }
        })?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|err| MatrixError::not_json(&format!("Content not JSON: {err}")))?;
        serde_json::from_value(value)
            .map(Self)
            .map_err(|err| MatrixError::bad_json(&format!("Invalid JSON body: {err}")))
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        extract::DefaultBodyLimit,
        http::{Request, header::CONTENT_TYPE},
        routing::post,
    };
    use http_body_util::BodyExt as _;
    use serde::Deserialize;
    use serde_json::json;
    use tower::ServiceExt as _;

    use super::*;

    /// A body shape with one required field.
    #[derive(Debug, Deserialize)]
    struct Named {
        /// The required name, echoed back.
        name: String,
    }

    /// Echoes the name of the body it extracted.
    async fn echo(MatrixJson(body): MatrixJson<Named>) -> String {
        body.name
    }

    /// The echo route, with a body limit small enough to trip.
    fn app() -> Router {
        Router::new()
            .route("/echo", post(echo))
            .layer(DefaultBodyLimit::max(64))
    }

    /// Posts `body` to [`app`], reporting status and JSON-or-text body.
    async fn post_body(body: &str) -> (StatusCode, Value) {
        let request = Request::post("/echo")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = app().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::from(String::from_utf8_lossy(&bytes).into_owned()));
        (status, value)
    }

    /// A well-formed body reaches the handler.
    #[tokio::test]
    async fn a_valid_body_is_extracted() {
        let (status, body) = post_body(r#"{"name": "alice"}"#).await;
        assert_eq!(status, StatusCode::OK, "extracted");
        assert_eq!(body, json!("alice"), "the handler saw the name");
    }

    /// A body that is not JSON is `M_NOT_JSON`, in the Matrix shape.
    #[tokio::test]
    async fn a_body_that_is_not_json_is_m_not_json() {
        for text in ["not json", "", "{\"name\": "] {
            let (status, body) = post_body(text).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{text:?} status");
            assert_eq!(body["errcode"], "M_NOT_JSON", "{text:?} errcode");
            assert!(body["error"].is_string(), "{text:?} has a message");
        }
    }

    /// JSON of the wrong shape is `M_BAD_JSON`, in the Matrix shape.
    #[tokio::test]
    async fn json_of_the_wrong_shape_is_m_bad_json() {
        for text in ["{}", r#"{"name": 5}"#, "[1, 2]", "null"] {
            let (status, body) = post_body(text).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{text} status");
            assert_eq!(body["errcode"], "M_BAD_JSON", "{text} errcode");
            assert!(body["error"].is_string(), "{text} has a message");
        }
    }

    /// A body over the limit is `M_TOO_LARGE`.
    #[tokio::test]
    async fn an_oversized_body_is_m_too_large() {
        let text = format!(r#"{{"name": "{}"}}"#, "x".repeat(100));
        let (status, body) = post_body(&text).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "413");
        assert_eq!(body["errcode"], "M_TOO_LARGE", "errcode");
    }
}
