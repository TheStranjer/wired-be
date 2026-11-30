//! Client API sync endpoint: `GET /v3/sync`.
//!
//! The query is read by [`SyncParams`]; the computation, the long-poll and
//! the sections of the answer live in [`crate::matrix::sync`]. The filter
//! endpoints (`/user/{userId}/filter`) are in [`super::filter`].

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::get,
};
use serde_json::Value;

use crate::{
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::render::Requester,
        sync::{long_poll::run_sync, request::SyncParams},
    },
    state::AppState,
};

/// The sync area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v3/sync", get(sync))
}

/// `GET /v3/sync`: what is new for the caller since `since`, waiting up to `timeout` for news.
async fn sync(
    State(state): State<AppState>,
    caller: MatrixUser,
    Query(raw): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let params = SyncParams::parse(&state, caller.user.id, &raw).await?;
    let requester = Requester {
        user_id: caller.user_id.as_str(),
        device_id: caller.device_id.as_str(),
    };
    let response = run_sync(&state, caller.user.id, requester, &params).await?;
    Ok(Json(response.to_json()))
}
