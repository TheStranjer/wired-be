//! The `v1` answer shape of `send_join` and `send_leave`.
//!
//! The `v1` endpoints, which Synapse still serves, answer what `v2` does
//! wrapped in a two-element array: `[200, {...}]`. An error is not wrapped.

use std::future::ready;

use axum::{
    body::Body,
    http::{StatusCode, header::CONTENT_LENGTH},
    response::Response,
};
use bytes::Bytes;
use futures::{StreamExt as _, stream};

/// `response` with a 200 body wrapped as `[200, <body>]`; any other answer as is.
///
/// The body is streamed through, never held in memory.
pub(in crate::matrix::federation) fn wrap_v1(response: Response) -> Response {
    if response.status() != StatusCode::OK {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let _length = parts.headers.remove(CONTENT_LENGTH);
    let chunks = stream::once(ready(Ok::<Bytes, axum::Error>(Bytes::from_static(
        b"[200,",
    ))))
    .chain(body.into_data_stream())
    .chain(stream::once(ready(Ok(Bytes::from_static(b"]")))));
    Response::from_parts(parts, Body::from_stream(chunks))
}

#[cfg(test)]
mod tests {
    use axum::{Json, response::IntoResponse as _};
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};

    use super::*;

    /// The collected body of `response`.
    async fn body_of(response: Response) -> Vec<u8> {
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec()
    }

    /// A 200 JSON body becomes the two-element array.
    #[tokio::test]
    async fn a_200_is_wrapped_in_an_array() {
        let response = wrap_v1(Json(json!({"a": 1})).into_response());
        assert_eq!(response.status(), StatusCode::OK, "still a 200");
        assert!(
            response.headers().get(CONTENT_LENGTH).is_none(),
            "the old length is gone"
        );
        let value: Value = serde_json::from_slice(&body_of(response).await).unwrap();
        assert_eq!(value, json!([200, {"a": 1}]), "wrapped");
    }

    /// An error passes through untouched.
    #[tokio::test]
    async fn an_error_is_not_wrapped() {
        let response = (StatusCode::BAD_REQUEST, Json(json!({"errcode": "M_X"}))).into_response();
        let response = wrap_v1(response);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "same status");
        let value: Value = serde_json::from_slice(&body_of(response).await).unwrap();
        assert_eq!(value, json!({"errcode": "M_X"}), "same body");
    }
}
