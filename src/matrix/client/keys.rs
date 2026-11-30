//! Client API end-to-end encryption key endpoints.
//!
//! Holds `POST /v3/keys/upload`; `/keys/query`, `/keys/claim`,
//! `/keys/changes` and the cross-signing and signature upload endpoints join
//! it. Storage lives in [`crate::matrix::e2ee`].

use axum::{Json, Router, extract::State, routing::post};
use serde_json::{Value, json};

use crate::{
    matrix::{
        auth::MatrixUser,
        e2ee::upload::{UploadBody, Uploader, upload_keys},
        error::MatrixError,
        json::MatrixJson,
    },
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The keys area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v3/keys/upload", post(upload))
}

/// `POST /v3/keys/upload`: stores the device's keys, answers its one-time key counts.
async fn upload(
    State(state): State<AppState>,
    caller: MatrixUser,
    MatrixJson(body): MatrixJson<UploadBody>,
) -> Result<Json<Value>, MatrixError> {
    let uploader = Uploader {
        user: caller.user.id,
        user_id: &caller.user_id,
        device_id: &caller.device_id,
    };
    let counts = upload_keys(&state.db, &uploader, &body).await?;
    Ok(Json(json!({ "one_time_key_counts": counts })))
}
