//! The Matrix error type: `{"errcode": "M_...", "error": "..."}`.
//!
//! Every `/_matrix` handler returns `Result<T, MatrixError>`. The body follows
//! the client-server spec's "Standard error response" (`errcode`, a
//! human-readable `error`, and any endpoint-specific extra fields such as
//! `retry_after_ms` or `soft_logout`); the statuses follow Synapse's
//! `synapse/api/errors.py`. An [`AppError`] raised below a handler converts
//! with `?`; server-side failures become a 500 `M_UNKNOWN` that never carries
//! the cause, which is only logged.

use std::{error::Error, fmt};

use axum::{
    Json,
    http::{HeaderMap, HeaderValue, StatusCode, header::RETRY_AFTER},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value};
use tracing::error;

use crate::error::AppError;

#[cfg(test)]
mod tests;

/// What a client is told for a server-side failure; the cause stays in the log.
pub(super) const INTERNAL_MESSAGE: &str = "Internal server error";
/// The `retry_after_ms` sent for a rate limit that does not say how long to wait.
const DEFAULT_RETRY_AFTER_MS: u64 = 1000;

/// A Matrix error response: a status, an `errcode`, a message and extra fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixError {
    /// The HTTP status the error is answered with.
    pub status: StatusCode,
    /// The spec's machine-readable code, e.g. `M_FORBIDDEN`.
    pub errcode: &'static str,
    /// The human-readable description sent as `error`.
    pub error: String,
    /// Further body fields the endpoint owes, e.g. `retry_after_ms`.
    pub extra: Map<String, Value>,
}

impl MatrixError {
    /// An error with no extra fields.
    #[must_use]
    pub fn new(status: StatusCode, errcode: &'static str, error: &str) -> Self {
        Self {
            status,
            errcode,
            error: error.to_owned(),
            extra: Map::new(),
        }
    }

    /// This error with one more body field.
    #[must_use]
    pub fn with_extra(mut self, key: &str, value: Value) -> Self {
        self.extra.extend([(key.to_owned(), value)]);
        self
    }

    /// 403 `M_FORBIDDEN`: the caller may not do this.
    #[must_use]
    pub fn forbidden(error: &str) -> Self {
        Self::new(StatusCode::FORBIDDEN, "M_FORBIDDEN", error)
    }

    /// 401 `M_UNAUTHORIZED`: the request's authentication is missing or does not verify.
    #[must_use]
    pub fn unauthorized(error: &str) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED", error)
    }

    /// 401 `M_UNKNOWN_TOKEN`: the access token is unknown or expired.
    ///
    /// `soft_logout` tells the client whether it may keep its local data and
    /// log in again.
    #[must_use]
    pub fn unknown_token(error: &str, soft_logout: bool) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "M_UNKNOWN_TOKEN", error)
            .with_extra("soft_logout", Value::Bool(soft_logout))
    }

    /// 401 `M_MISSING_TOKEN`: the request carries no access token.
    #[must_use]
    pub fn missing_token(error: &str) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN", error)
    }

    /// 400 `M_BAD_JSON`: the body is JSON of the wrong shape.
    #[must_use]
    pub fn bad_json(error: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "M_BAD_JSON", error)
    }

    /// 400 `M_NOT_JSON`: the body is not JSON at all.
    #[must_use]
    pub fn not_json(error: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "M_NOT_JSON", error)
    }

    /// 404 `M_NOT_FOUND`: the thing asked for does not exist.
    #[must_use]
    pub fn not_found(error: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "M_NOT_FOUND", error)
    }

    /// 429 `M_LIMIT_EXCEEDED`: too many requests.
    ///
    /// The body carries `retry_after_ms` and the response a `Retry-After`
    /// header in whole seconds, rounded up.
    #[must_use]
    pub fn limit_exceeded(error: &str, retry_after_ms: u64) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, "M_LIMIT_EXCEEDED", error)
            .with_extra("retry_after_ms", Value::from(retry_after_ms))
    }

    /// 404 `M_UNRECOGNIZED`: no endpoint serves this path.
    #[must_use]
    pub fn unrecognized(error: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "M_UNRECOGNIZED", error)
    }

    /// 405 `M_UNRECOGNIZED`: the endpoint exists but not for this method.
    #[must_use]
    pub fn unrecognized_method(error: &str) -> Self {
        Self::new(StatusCode::METHOD_NOT_ALLOWED, "M_UNRECOGNIZED", error)
    }

    /// 500 `M_UNKNOWN`: an unexpected failure.
    #[must_use]
    pub fn unknown(error: &str) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", error)
    }

    /// 400 `M_INVALID_PARAM`: a parameter has an invalid value.
    #[must_use]
    pub fn invalid_param(error: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "M_INVALID_PARAM", error)
    }

    /// 400 `M_MISSING_PARAM`: a required parameter is absent.
    #[must_use]
    pub fn missing_param(error: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "M_MISSING_PARAM", error)
    }

    /// 413 `M_TOO_LARGE`: the request or the event is too large.
    #[must_use]
    pub fn too_large(error: &str) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "M_TOO_LARGE", error)
    }

    /// 400 `M_UNSUPPORTED_ROOM_VERSION`: this server does not know the room version.
    #[must_use]
    pub fn unsupported_room_version(error: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "M_UNSUPPORTED_ROOM_VERSION", error)
    }

    /// 400 `M_INCOMPATIBLE_ROOM_VERSION`: the room's version cannot be used here.
    ///
    /// `room_version` is the room's version, sent back as `room_version`.
    #[must_use]
    pub fn incompatible_room_version(error: &str, room_version: &str) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "M_INCOMPATIBLE_ROOM_VERSION",
            error,
        )
        .with_extra("room_version", Value::from(room_version))
    }

    /// 400 `M_USER_IN_USE`: the username is taken.
    #[must_use]
    pub fn user_in_use(error: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "M_USER_IN_USE", error)
    }

    /// 400 `M_INVALID_USERNAME`: the username is not acceptable.
    #[must_use]
    pub fn invalid_username(error: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "M_INVALID_USERNAME", error)
    }

    /// 400 `M_EXCLUSIVE`: the username is in an application service's exclusive namespace.
    #[must_use]
    pub fn exclusive(error: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "M_EXCLUSIVE", error)
    }

    /// 403 `M_USER_SUSPENDED`: the account is suspended.
    #[must_use]
    pub fn user_suspended(error: &str) -> Self {
        Self::new(StatusCode::FORBIDDEN, "M_USER_SUSPENDED", error)
    }

    /// 401 `M_USER_LOCKED`: the account is locked; the client may log in again later.
    ///
    /// The body carries `soft_logout: true`, as the spec requires.
    #[must_use]
    pub fn user_locked(error: &str) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "M_USER_LOCKED", error)
            .with_extra("soft_logout", Value::Bool(true))
    }

    /// 403 `M_USER_DEACTIVATED`: the account is deactivated.
    #[must_use]
    pub fn user_deactivated(error: &str) -> Self {
        Self::new(StatusCode::FORBIDDEN, "M_USER_DEACTIVATED", error)
    }

    /// 403 `M_GUEST_ACCESS_FORBIDDEN`: the endpoint is closed to guests.
    #[must_use]
    pub fn guest_access_forbidden(error: &str) -> Self {
        Self::new(StatusCode::FORBIDDEN, "M_GUEST_ACCESS_FORBIDDEN", error)
    }

    /// 400 `M_WEAK_PASSWORD`: the password does not meet the server's policy.
    #[must_use]
    pub fn weak_password(error: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "M_WEAK_PASSWORD", error)
    }

    /// 401 with no `errcode`: a user-interactive auth challenge.
    ///
    /// `fields` is the whole body (`flows`, `params`, `session`, `completed`).
    /// The answer carries neither `errcode` nor `error`, as the spec's challenge
    /// does; a failed stage is a plain 401 [`Self::new`] with these fields added.
    #[must_use]
    pub const fn uia_challenge(fields: Map<String, Value>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            errcode: "",
            error: String::new(),
            extra: fields,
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

    /// The `Retry-After` value in whole seconds, when the body has `retry_after_ms`.
    fn retry_after_seconds(&self) -> Option<u64> {
        self.extra
            .get("retry_after_ms")
            .and_then(Value::as_u64)
            .map(|ms| ms.div_ceil(1000))
    }
}

impl fmt::Display for MatrixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.errcode, self.error)
    }
}

impl Error for MatrixError {}

impl IntoResponse for MatrixError {
    fn into_response(self) -> Response {
        let retry_after = self.retry_after_seconds();
        let mut body = self.extra;
        if !self.errcode.is_empty() {
            body.extend([
                ("errcode".to_owned(), Value::from(self.errcode)),
                ("error".to_owned(), Value::from(self.error)),
            ]);
        }
        let mut headers = HeaderMap::new();
        if let Some(seconds) = retry_after {
            headers.extend([(RETRY_AFTER, HeaderValue::from(seconds))]);
        }
        (self.status, headers, Json(Value::Object(body))).into_response()
    }
}

/// An [`AppError`] raised below a handler, in Matrix's shape.
///
/// Database and internal failures become a 500 `M_UNKNOWN` with a fixed
/// message; their cause is logged, never sent.
impl From<AppError> for MatrixError {
    fn from(err: AppError) -> Self {
        let message = err.to_string();
        match err {
            AppError::BadRequest(_) => Self::new(StatusCode::BAD_REQUEST, "M_UNKNOWN", &message),
            AppError::Unauthorized(_) => Self::unknown_token(&message, false),
            AppError::Forbidden(_) | AppError::ForbiddenWithIdentifier(_, _) => {
                Self::forbidden(&message)
            }
            AppError::NotFound | AppError::NotFoundMessage(_) | AppError::Gone => {
                Self::not_found(&message)
            }
            AppError::NotImplemented | AppError::RouteNotFound => Self::unrecognized(&message),
            AppError::Conflict(_) => Self::new(StatusCode::CONFLICT, "M_UNKNOWN", &message),
            AppError::PayloadTooLarge(_) => Self::too_large(&message),
            AppError::UnsupportedMediaType(_) => {
                Self::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "M_NOT_JSON", &message)
            }
            AppError::FailedDependency(_) => {
                Self::new(StatusCode::FAILED_DEPENDENCY, "M_UNKNOWN", &message)
            }
            AppError::UpstreamFailure(_) => {
                Self::new(StatusCode::BAD_GATEWAY, "M_UNKNOWN", &message)
            }
            AppError::ServiceUnavailable(_) => {
                Self::new(StatusCode::SERVICE_UNAVAILABLE, "M_UNKNOWN", &message)
            }
            AppError::Unprocessable(_) => Self::invalid_param(&message),
            AppError::RateLimited => Self::limit_exceeded(&message, DEFAULT_RETRY_AFTER_MS),
            AppError::InternalMessage(_) => Self::unknown(&message),
            AppError::BadGateway(_) | AppError::Internal(_) | AppError::Database(_) => {
                error!(cause = %message, "matrix request failed internally");
                Self::unknown(INTERNAL_MESSAGE)
            }
        }
    }
}
