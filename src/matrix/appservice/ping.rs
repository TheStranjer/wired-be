//! Pinging a service: `POST {url}/_matrix/app/v1/ping` on its own request.
//!
//! The failures are the ones the client-server API names for
//! `POST /_matrix/client/v1/appservice/{appserviceId}/ping`.
//!
//! Reference: Synapse `rest/client/appservice_ping.py`.

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use reqwest::Method;
use serde_json::{Map, Value};

use super::{
    AppService,
    request::{self, Call},
};
use crate::{http_client::HttpError, matrix::error::MatrixError, state::AppState};

/// The time a service is given to answer a ping.
pub const PING_TIMEOUT: Duration = Duration::from_secs(30);

/// Pings `service`, passing `transaction_id` on; how long it took to answer, in milliseconds.
///
/// `limit` is the time it is given, [`PING_TIMEOUT`] for a request.
///
/// # Errors
///
/// 400 `M_URL_NOT_SET` for a service without a `url`, 504
/// `M_CONNECTION_TIMEOUT` when it does not answer within `limit`, 502
/// `M_CONNECTION_FAILED` when it cannot be reached, and 502 `M_BAD_STATUS`,
/// with its `status` and `body`, when it answers anything but 2xx.
pub async fn ping(
    state: &AppState,
    service: &AppService,
    transaction_id: Option<&str>,
    limit: Duration,
) -> Result<u64, MatrixError> {
    let Some(base) = &service.url else {
        return Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            "M_URL_NOT_SET",
            "The application service does not have a URL set",
        ));
    };
    let mut fields = Map::new();
    if let Some(id) = transaction_id {
        fields.extend([("transaction_id".to_owned(), Value::from(id))]);
    }
    let body = Value::Object(fields);
    let target = request::endpoint(base, &["ping"]);
    let call = Call {
        method: &Method::POST,
        url: &target,
        body: Some(&body),
        timeout: limit,
    };
    let started = Instant::now();
    let response = request::send(state, service, call)
        .await
        .map_err(|error| unreached(&error))?;
    let taken = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if (200..300).contains(&response.status) {
        return Ok(taken);
    }
    let text = String::from_utf8_lossy(&response.body).into_owned();
    Err(MatrixError::new(
        StatusCode::BAD_GATEWAY,
        "M_BAD_STATUS",
        &format!("Ping returned status {}", response.status),
    )
    .with_extra("status", Value::from(response.status))
    .with_extra("body", Value::from(text)))
}

/// The error for a ping that got no answer.
fn unreached(error: &HttpError) -> MatrixError {
    if *error == HttpError::Timeout {
        MatrixError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "M_CONNECTION_TIMEOUT",
            "Connection to application service timed out",
        )
    } else {
        MatrixError::new(
            StatusCode::BAD_GATEWAY,
            "M_CONNECTION_FAILED",
            &error.to_string(),
        )
    }
}
