//! Client API server-side key backup endpoints.
//!
//! Holds the `/room_keys/version` endpoints: creating a backup version,
//! reading the latest or one by number, updating its `auth_data` and deleting
//! it. The `/room_keys/keys` endpoints, the encrypted session backup the
//! server stores and never reads, are in the `keys` submodule.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{auth::MatrixUser, error::MatrixError, json::MatrixJson},
    models::matrix_backup_version::{self, BackupVersion},
    state::AppState,
};

mod keys;
#[cfg(test)]
mod tests;

/// The message of the `M_NOT_FOUND` for a version that does not exist.
const UNKNOWN_VERSION_MESSAGE: &str = "Unknown backup version";

/// The room-keys area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v3/room_keys/version",
            post(create_version).get(latest_version),
        )
        .route(
            "/v3/room_keys/version/{version}",
            get(get_version).put(update_version).delete(delete_version),
        )
        .merge(keys::router())
}

/// The body of `POST /room_keys/version`.
#[derive(Debug, Deserialize)]
struct NewVersion {
    /// The backup algorithm; fixed for the life of the version.
    algorithm: String,
    /// The algorithm's public parameters, opaque to the server.
    auth_data: Value,
}

/// The body of `PUT /room_keys/version/{version}`.
#[derive(Debug, Deserialize)]
struct VersionUpdate {
    /// The algorithm of the version; it must not change.
    algorithm: String,
    /// The new public parameters.
    auth_data: Value,
    /// The version being updated; when present it must equal the path's.
    version: Option<String>,
}

/// The 404 `M_NOT_FOUND` of a version that is missing or deleted.
fn unknown_version() -> MatrixError {
    MatrixError::not_found(UNKNOWN_VERSION_MESSAGE)
}

/// The number in a version path segment; anything else names no version.
fn parse_version(raw: &str) -> Result<i64, MatrixError> {
    raw.parse::<i64>()
        .map_err(|_not_a_number| unknown_version())
}

/// The JSON a client reads a version as.
fn version_document(found: &BackupVersion) -> Value {
    json!({
        "algorithm": found.algorithm,
        "auth_data": found.auth_data.0,
        "count": found.count,
        "etag": found.etag.to_string(),
        "version": found.version.to_string(),
    })
}

/// `POST /room_keys/version`: creates a version and answers its number.
///
/// Any non-empty `algorithm` and any `auth_data` are stored as given, as
/// Synapse does: clients interpret them, the server does not. An empty
/// `algorithm` is 400 `M_INVALID_PARAM`.
async fn create_version(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    MatrixJson(body): MatrixJson<NewVersion>,
) -> Result<Json<Value>, MatrixError> {
    if body.algorithm.is_empty() {
        return Err(MatrixError::invalid_param("Missing backup algorithm"));
    }
    let version =
        matrix_backup_version::create(&state.db, user.id, &body.algorithm, &body.auth_data).await?;
    Ok(Json(json!({ "version": version.to_string() })))
}

/// `GET /room_keys/version`: the newest undeleted version, else 404.
async fn latest_version(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
) -> Result<Json<Value>, MatrixError> {
    let found = matrix_backup_version::latest(&state.db, user.id)
        .await?
        .ok_or_else(|| MatrixError::not_found("No current backup version"))?;
    Ok(Json(version_document(&found)))
}

/// `GET /room_keys/version/{version}`: one version, else 404.
async fn get_version(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Path(raw): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let version = parse_version(&raw)?;
    let found = matrix_backup_version::get(&state.db, user.id, version)
        .await?
        .ok_or_else(unknown_version)?;
    Ok(Json(version_document(&found)))
}

/// `PUT /room_keys/version/{version}`: replaces the version's `auth_data`.
///
/// A `version` in the body must equal the path's, and the `algorithm` must be
/// the version's own: both are 400 `M_INVALID_PARAM` otherwise.
async fn update_version(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Path(raw): Path<String>,
    MatrixJson(body): MatrixJson<VersionUpdate>,
) -> Result<Json<Value>, MatrixError> {
    let version = parse_version(&raw)?;
    if body.version.as_deref().is_some_and(|given| given != raw) {
        return Err(MatrixError::invalid_param(
            "Version in body does not match version in path",
        ));
    }
    let found = matrix_backup_version::get(&state.db, user.id, version)
        .await?
        .ok_or_else(unknown_version)?;
    if found.algorithm != body.algorithm {
        return Err(MatrixError::invalid_param("Algorithm does not match"));
    }
    let changed =
        matrix_backup_version::update_auth_data(&state.db, user.id, version, &body.auth_data)
            .await?;
    if !changed {
        return Err(unknown_version());
    }
    Ok(Json(json!({})))
}

/// `DELETE /room_keys/version/{version}`: deletes the version and its keys.
async fn delete_version(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Path(raw): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let version = parse_version(&raw)?;
    let deleted = matrix_backup_version::delete(&state.db, user.id, version).await?;
    if !deleted {
        return Err(unknown_version());
    }
    Ok(Json(json!({})))
}
