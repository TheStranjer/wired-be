//! Client API end-to-end encryption key endpoints.
//!
//! Holds `POST /v3/keys/upload`, `/v3/keys/query` and `/v3/keys/claim`,
//! `GET /v3/keys/changes`, and the cross-signing endpoints
//! `POST /v3/keys/device_signing/upload` and `/v3/keys/signatures/upload`.
//! Storage lives in [`crate::matrix::e2ee`].

use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    routing::{get, post},
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{
        auth::MatrixUser,
        e2ee::{
            claim::{ClaimAnswer, claim_keys},
            cross_signing::{
                signatures::{SignedKeys, upload_signatures},
                upload::upload_signing_keys,
            },
            device_list::device_list_changes,
            query::{QueryAnswer, query_keys},
            remote::{ClaimRequest, DeviceFilter},
            remote_devices::FederatedKeys,
            upload::{UploadBody, Uploader, upload_keys},
        },
        error::MatrixError,
        json::MatrixJson,
        sync::token::StreamToken,
    },
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The body of `POST /v3/keys/query`.
///
/// The spec's `timeout` is not read: it only bounds waiting on other servers.
#[derive(Clone, Debug, Deserialize)]
struct QueryBody {
    /// The users to query and their devices; an empty list means every device.
    device_keys: DeviceFilter,
}

/// The body of `POST /v3/keys/claim`.
///
/// The spec's `timeout` is not read: it only bounds waiting on other servers.
#[derive(Clone, Debug, Deserialize)]
struct ClaimBody {
    /// Per user and device, the algorithm of the key wanted.
    one_time_keys: ClaimRequest,
}

/// The query string of `GET /v3/keys/changes`.
#[derive(Debug, Default, Deserialize)]
struct ChangesQuery {
    /// The sync token the client last saw.
    from: Option<String>,
    /// The sync token to read the changes up to.
    to: Option<String>,
}

/// The keys area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/keys/upload", post(upload))
        .route("/v3/keys/query", post(query))
        .route("/v3/keys/claim", post(claim))
        .route("/v3/keys/changes", get(changes))
        .route(
            "/v3/keys/device_signing/upload",
            post(device_signing_upload),
        )
        .route("/v3/keys/signatures/upload", post(signatures_upload))
}

/// The sync token in the query parameter `name`.
///
/// A missing one is 400 `M_MISSING_PARAM`, an unreadable one 400 `M_INVALID_PARAM`.
fn token_param(name: &str, value: Option<&str>) -> Result<StreamToken, MatrixError> {
    value
        .ok_or_else(|| MatrixError::missing_param(&format!("Missing query parameter '{name}'")))?
        .parse()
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
        device_id: caller.require_device()?,
    };
    let counts = upload_keys(&state, &uploader, &body).await?;
    Ok(Json(json!({ "one_time_key_counts": counts })))
}

/// `POST /v3/keys/query`: the device keys of the users asked about.
///
/// Master and self-signing keys come with them, and the caller's own
/// user-signing key; stored signatures are merged into every key.
async fn query(
    State(state): State<AppState>,
    caller: MatrixUser,
    MatrixJson(body): MatrixJson<QueryBody>,
) -> Result<Json<QueryAnswer>, MatrixError> {
    let server_name = &state.config.matrix.server_name;
    let viewer = caller.user_id.as_str();
    let answer = query_keys(
        &state.db,
        server_name,
        viewer,
        &FederatedKeys::new(&state),
        &body.device_keys,
    )
    .await?;
    Ok(Json(answer))
}

/// `POST /v3/keys/device_signing/upload`: stores the caller's cross-signing keys.
///
/// The first keys need no authentication; replacing them needs
/// user-interactive auth unless a reset is approved.
async fn device_signing_upload(
    State(state): State<AppState>,
    caller: MatrixUser,
    MatrixJson(body): MatrixJson<Value>,
) -> Result<Json<Value>, MatrixError> {
    upload_signing_keys(&state, &caller, &body, Utc::now()).await?;
    Ok(Json(json!({})))
}

/// `POST /v3/keys/signatures/upload`: stores signatures over keys, reporting the refused ones.
async fn signatures_upload(
    State(state): State<AppState>,
    caller: MatrixUser,
    MatrixJson(body): MatrixJson<SignedKeys>,
) -> Result<Json<Value>, MatrixError> {
    let failures = upload_signatures(&state, &caller, &body).await?;
    Ok(Json(json!({ "failures": failures })))
}

/// `POST /v3/keys/claim`: claims one one-time key per device asked about.
async fn claim(
    State(state): State<AppState>,
    _caller: MatrixUser,
    MatrixJson(body): MatrixJson<ClaimBody>,
) -> Result<Json<ClaimAnswer>, MatrixError> {
    let server_name = &state.config.matrix.server_name;
    let remote = FederatedKeys::new(&state);
    let answer = claim_keys(&state.db, server_name, &remote, &body.one_time_keys).await?;
    Ok(Json(answer))
}

/// `GET /v3/keys/changes`: the users whose device lists changed between two sync tokens.
///
/// `changed` lists the users the caller shares a room with whose keys or
/// devices changed, or who newly share one; `left` the users who no longer
/// share any room with the caller.
async fn changes(
    State(state): State<AppState>,
    caller: MatrixUser,
    query: Result<Query<ChangesQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let since = token_param("from", query.from.as_deref())?;
    let until = token_param("to", query.to.as_deref())?;
    let found = device_list_changes(&state.db, caller.user_id.as_str(), since, until).await?;
    Ok(Json(
        json!({ "changed": found.changed, "left": found.left }),
    ))
}
