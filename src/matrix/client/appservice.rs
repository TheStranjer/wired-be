//! `POST /v1/appservice/{appserviceId}/ping`: a service has its connection checked.
//!
//! The caller authenticates with the `as_token` of the service the path names;
//! anyone else is 403 `M_FORBIDDEN`. The answer is `{duration_ms}`; the
//! failures are those of [`ping`].

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{
        appservice::ping::{PING_TIMEOUT, ping},
        auth::MatrixUser,
        error::MatrixError,
        json::MatrixJsonOrEmpty,
    },
    state::AppState,
};

/// The body of the ping.
#[derive(Debug, Default, Deserialize)]
struct PingBody {
    /// Passed on to the service.
    transaction_id: Option<String>,
}

/// The application service area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v1/appservice/{appservice_id}/ping", post(ping_service))
}

/// `POST /v1/appservice/{appserviceId}/ping`.
async fn ping_service(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(appservice_id): Path<String>,
    MatrixJsonOrEmpty(body): MatrixJsonOrEmpty<PingBody>,
) -> Result<Json<Value>, MatrixError> {
    let Some(own) = caller.app_service.as_deref() else {
        return Err(MatrixError::forbidden(
            "Only application services can use the /appservice/ping endpoint",
        ));
    };
    let service = state
        .matrix
        .as_deref()
        .and_then(|matrix| matrix.app_services.by_id(own))
        .filter(|_| own == appservice_id)
        .ok_or_else(|| MatrixError::forbidden("Mismatching application service ID in path"))?;
    let taken = ping(
        &state,
        service,
        body.transaction_id.as_deref(),
        PING_TIMEOUT,
    )
    .await?;
    Ok(Json(json!({ "duration_ms": taken })))
}
