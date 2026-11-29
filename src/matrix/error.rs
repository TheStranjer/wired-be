//! The Matrix error body: `{"errcode": "M_...", "error": "..."}`.
//!
//! Every Matrix client-server and federation endpoint reports a failure in
//! this shape, with a status chosen by the `errcode`. [`MatrixError`] is the
//! error type Matrix handlers return; it renders as that body, so a malformed
//! request is a 4xx and never a 500.

use std::{error::Error, fmt};

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

/// `errcode` of a request parameter that is missing, malformed or out of range.
const INVALID_PARAM: &str = "M_INVALID_PARAM";

/// A failed Matrix request: an HTTP status, an `errcode` and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixError {
    /// The HTTP status of the response.
    status: StatusCode,
    /// The machine-readable `M_...` code.
    errcode: &'static str,
    /// The human-readable explanation, sent as `error`.
    message: String,
}

impl MatrixError {
    /// An `M_INVALID_PARAM` error (400): a parameter could not be understood.
    #[must_use]
    pub fn invalid_param(message: &str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            errcode: INVALID_PARAM,
            message: message.to_owned(),
        }
    }

    /// The HTTP status the error answers with.
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    /// The `M_...` error code.
    #[must_use]
    pub const fn errcode(&self) -> &'static str {
        self.errcode
    }
}

impl fmt::Display for MatrixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.errcode, self.message)
    }
}

impl Error for MatrixError {}

impl IntoResponse for MatrixError {
    fn into_response(self) -> Response {
        let body = json!({ "errcode": self.errcode, "error": self.message });
        (self.status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An invalid-param error is a 400 `M_INVALID_PARAM`.
    #[test]
    fn invalid_param_is_a_400() {
        let error = MatrixError::invalid_param("bad");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST, "status");
        assert_eq!(error.errcode(), "M_INVALID_PARAM", "errcode");
        assert_eq!(error.to_string(), "M_INVALID_PARAM: bad", "display");
    }

    /// The response body carries `errcode` and `error`.
    #[tokio::test]
    async fn renders_the_spec_body() {
        let response = MatrixError::invalid_param("bad").into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "status");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["errcode"], "M_INVALID_PARAM", "errcode");
        assert_eq!(body["error"], "bad", "error");
    }
}
