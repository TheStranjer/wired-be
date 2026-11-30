//! Tests of [`MatrixError`]'s bodies, statuses and its conversion from [`AppError`].

use axum::http::header::RETRY_AFTER;
use http_body_util::BodyExt as _;
use serde_json::json;
use sqlx::Error as SqlxError;

use super::*;

/// Renders `error` into its status, `Retry-After` header and JSON body.
async fn render(error: MatrixError) -> (StatusCode, Option<String>, Value) {
    let response = error.into_response();
    let status = response.status();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .map(|value| value.to_str().unwrap().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, retry_after, serde_json::from_slice(&bytes).unwrap())
}

/// Every plain constructor, with its status, errcode and the message it was given.
fn plain_cases() -> Vec<(MatrixError, StatusCode, &'static str)> {
    vec![
        (
            MatrixError::forbidden("m"),
            StatusCode::FORBIDDEN,
            "M_FORBIDDEN",
        ),
        (
            MatrixError::missing_token("m"),
            StatusCode::UNAUTHORIZED,
            "M_MISSING_TOKEN",
        ),
        (
            MatrixError::bad_json("m"),
            StatusCode::BAD_REQUEST,
            "M_BAD_JSON",
        ),
        (
            MatrixError::not_json("m"),
            StatusCode::BAD_REQUEST,
            "M_NOT_JSON",
        ),
        (
            MatrixError::not_found("m"),
            StatusCode::NOT_FOUND,
            "M_NOT_FOUND",
        ),
        (
            MatrixError::unrecognized("m"),
            StatusCode::NOT_FOUND,
            "M_UNRECOGNIZED",
        ),
        (
            MatrixError::unrecognized_method("m"),
            StatusCode::METHOD_NOT_ALLOWED,
            "M_UNRECOGNIZED",
        ),
        (
            MatrixError::unknown("m"),
            StatusCode::INTERNAL_SERVER_ERROR,
            "M_UNKNOWN",
        ),
    ]
}

/// The rest of the plain constructors, in the shape of [`plain_cases`].
fn more_plain_cases() -> Vec<(MatrixError, StatusCode, &'static str)> {
    vec![
        (
            MatrixError::invalid_param("m"),
            StatusCode::BAD_REQUEST,
            "M_INVALID_PARAM",
        ),
        (
            MatrixError::missing_param("m"),
            StatusCode::BAD_REQUEST,
            "M_MISSING_PARAM",
        ),
        (
            MatrixError::too_large("m"),
            StatusCode::PAYLOAD_TOO_LARGE,
            "M_TOO_LARGE",
        ),
        (
            MatrixError::unsupported_room_version("m"),
            StatusCode::BAD_REQUEST,
            "M_UNSUPPORTED_ROOM_VERSION",
        ),
        (
            MatrixError::user_in_use("m"),
            StatusCode::BAD_REQUEST,
            "M_USER_IN_USE",
        ),
        (
            MatrixError::invalid_username("m"),
            StatusCode::BAD_REQUEST,
            "M_INVALID_USERNAME",
        ),
        (
            MatrixError::exclusive("m"),
            StatusCode::BAD_REQUEST,
            "M_EXCLUSIVE",
        ),
        (
            MatrixError::user_suspended("m"),
            StatusCode::FORBIDDEN,
            "M_USER_SUSPENDED",
        ),
        (
            MatrixError::user_deactivated("m"),
            StatusCode::FORBIDDEN,
            "M_USER_DEACTIVATED",
        ),
        (
            MatrixError::guest_access_forbidden("m"),
            StatusCode::FORBIDDEN,
            "M_GUEST_ACCESS_FORBIDDEN",
        ),
        (
            MatrixError::weak_password("m"),
            StatusCode::BAD_REQUEST,
            "M_WEAK_PASSWORD",
        ),
    ]
}

/// A UIA challenge is a 401 whose body is its fields alone, with no `errcode` or `error`.
#[tokio::test]
async fn a_uia_challenge_has_no_errcode() {
    let mut fields = Map::new();
    fields.extend([("session".to_owned(), json!("abc"))]);

    let (status, retry_after, body) = render(MatrixError::uia_challenge(fields)).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "status");
    assert_eq!(retry_after, None, "no Retry-After");
    assert_eq!(body, json!({"session": "abc"}), "only the fields");
}

/// Each constructor with no extra fields answers exactly `{"errcode", "error"}`.
#[tokio::test]
async fn plain_constructors_answer_errcode_and_error() {
    for (error, status, errcode) in plain_cases().into_iter().chain(more_plain_cases()) {
        let (got_status, retry_after, body) = render(error).await;
        assert_eq!(got_status, status, "{errcode} status");
        assert_eq!(retry_after, None, "{errcode} has no Retry-After");
        assert_eq!(
            body,
            json!({"errcode": errcode, "error": "m"}),
            "{errcode} body"
        );
    }
}

/// The accessors and `Display` report the status, the errcode and the message.
#[test]
fn accessors_and_display_describe_the_error() {
    let error = MatrixError::invalid_param("bad");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST, "status");
    assert_eq!(error.errcode(), "M_INVALID_PARAM", "errcode");
    assert_eq!(error.to_string(), "M_INVALID_PARAM: bad", "display");
}

/// `M_UNKNOWN_TOKEN` carries `soft_logout`, either way.
#[tokio::test]
async fn unknown_token_carries_soft_logout() {
    for soft_logout in [false, true] {
        let (status, _, body) = render(MatrixError::unknown_token("expired", soft_logout)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "401");
        assert_eq!(
            body,
            json!({"errcode": "M_UNKNOWN_TOKEN", "error": "expired", "soft_logout": soft_logout}),
            "soft_logout {soft_logout}"
        );
    }
}

/// `M_USER_LOCKED` is a 401 whose body says `soft_logout: true`.
#[tokio::test]
async fn user_locked_is_a_soft_logout() {
    let (status, _, body) = render(MatrixError::user_locked("locked")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "401");
    assert_eq!(
        body,
        json!({"errcode": "M_USER_LOCKED", "error": "locked", "soft_logout": true}),
        "body"
    );
}

/// `M_LIMIT_EXCEEDED` carries `retry_after_ms` and a `Retry-After` in seconds, rounded up.
#[tokio::test]
async fn limit_exceeded_carries_retry_after() {
    let (status, retry_after, body) = render(MatrixError::limit_exceeded("slow", 2500)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "429");
    assert_eq!(
        retry_after.as_deref(),
        Some("3"),
        "2500 ms rounds up to 3 s"
    );
    assert_eq!(
        body,
        json!({"errcode": "M_LIMIT_EXCEEDED", "error": "slow", "retry_after_ms": 2500}),
        "body"
    );
    let (_, whole, _) = render(MatrixError::limit_exceeded("slow", 2000)).await;
    assert_eq!(whole.as_deref(), Some("2"), "2000 ms is exactly 2 s");
}

/// `M_INCOMPATIBLE_ROOM_VERSION` names the room's version.
#[tokio::test]
async fn incompatible_room_version_names_the_version() {
    let (status, _, body) = render(MatrixError::incompatible_room_version("no", "3")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "400");
    assert_eq!(
        body,
        json!({"errcode": "M_INCOMPATIBLE_ROOM_VERSION", "error": "no", "room_version": "3"}),
        "body"
    );
}

/// Extra fields can never replace `errcode` or `error`.
#[tokio::test]
async fn extra_fields_cannot_override_errcode_or_error() {
    let error = MatrixError::forbidden("real")
        .with_extra("errcode", json!("M_FAKE"))
        .with_extra("error", json!("fake"))
        .with_extra("other", json!(1));
    let (_, _, body) = render(error).await;
    assert_eq!(
        body,
        json!({"errcode": "M_FORBIDDEN", "error": "real", "other": 1}),
        "body"
    );
}

/// Client-facing [`AppError`]s keep their message and map to the spec's errcode.
#[tokio::test]
async fn client_errors_convert_with_their_message() {
    let cases = [
        (
            AppError::Forbidden("no".to_owned()),
            StatusCode::FORBIDDEN,
            "M_FORBIDDEN",
        ),
        (AppError::NotFound, StatusCode::NOT_FOUND, "M_NOT_FOUND"),
        (
            AppError::RouteNotFound,
            StatusCode::NOT_FOUND,
            "M_UNRECOGNIZED",
        ),
        (
            AppError::Unauthorized("no".to_owned()),
            StatusCode::UNAUTHORIZED,
            "M_UNKNOWN_TOKEN",
        ),
        (
            AppError::PayloadTooLarge("no".to_owned()),
            StatusCode::PAYLOAD_TOO_LARGE,
            "M_TOO_LARGE",
        ),
        (
            AppError::Unprocessable("no".to_owned()),
            StatusCode::BAD_REQUEST,
            "M_INVALID_PARAM",
        ),
        (
            AppError::RateLimited,
            StatusCode::TOO_MANY_REQUESTS,
            "M_LIMIT_EXCEEDED",
        ),
        (
            AppError::BadRequest("no".to_owned()),
            StatusCode::BAD_REQUEST,
            "M_UNKNOWN",
        ),
    ];
    for (app_error, status, errcode) in cases {
        let message = app_error.to_string();
        let converted = MatrixError::from(app_error);
        assert_eq!(converted.status, status, "{errcode} status");
        assert_eq!(converted.errcode, errcode, "{errcode} errcode");
        assert_eq!(converted.error, message, "{errcode} message");
    }
}

/// Database and internal failures are a 500 `M_UNKNOWN` that never leaks the cause.
#[tokio::test]
async fn server_failures_do_not_leak_details() {
    let secret = "password=hunter2";
    for app_error in [
        AppError::Internal(secret.to_owned()),
        AppError::BadGateway(secret.to_owned()),
        AppError::Database(SqlxError::Protocol(secret.to_owned())),
    ] {
        let (status, _, body) = render(MatrixError::from(app_error)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "500");
        assert_eq!(
            body,
            json!({"errcode": "M_UNKNOWN", "error": INTERNAL_MESSAGE}),
            "fixed body"
        );
    }
}
