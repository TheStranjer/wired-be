//! The `/room_keys/keys` endpoints: store, fetch and delete backed-up keys.
//!
//! Each of the three levels (every key, one room's keys, one session's key)
//! answers `PUT`, `GET` and `DELETE`. The server stores `session_data`
//! unread. An upload targets the current (latest, undeleted) version only; a
//! read or delete may name any undeleted version.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::put,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::types::Json as SqlJson;
use uuid::Uuid;

use super::{parse_version, unknown_version};
use crate::{
    matrix::{auth::MatrixUser, error::MatrixError, json::MatrixJson},
    models::{
        matrix_backup_key::{self, BackupKey, Summary},
        matrix_backup_version,
    },
    state::AppState,
};

/// The errcode of an upload to a version that is not the current one.
const WRONG_VERSION_ERRCODE: &str = "M_WRONG_ROOM_KEYS_VERSION";

/// The keys area's routes.
pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v3/room_keys/keys",
            put(put_all).get(get_all).delete(delete_all),
        )
        .route(
            "/v3/room_keys/keys/{room_id}",
            put(put_room).get(get_room).delete(delete_room),
        )
        .route(
            "/v3/room_keys/keys/{room_id}/{session_id}",
            put(put_session).get(get_session).delete(delete_session),
        )
}

/// The data of one backed-up session key, as a client sends it.
#[derive(Debug, Deserialize)]
struct KeyData {
    /// The first message index the key can decrypt.
    first_message_index: i64,
    /// How many times the key was forwarded.
    forwarded_count: i64,
    /// Whether the key came from a verified device.
    is_verified: bool,
    /// The encrypted key, opaque to the server.
    session_data: Value,
}

/// The keys of one room, as a client sends them.
#[derive(Debug, Deserialize)]
struct RoomData {
    /// The room's session keys by session ID.
    sessions: BTreeMap<String, KeyData>,
}

/// The body of `PUT /room_keys/keys`.
#[derive(Debug, Deserialize)]
struct AllData {
    /// The rooms' keys by room ID.
    rooms: BTreeMap<String, RoomData>,
}

/// The 403 for an upload to a version that is not `current`.
fn wrong_version(current: i64) -> MatrixError {
    MatrixError::new(
        StatusCode::FORBIDDEN,
        WRONG_VERSION_ERRCODE,
        "Wrong backup version.",
    )
    .with_extra("current_version", Value::from(current.to_string()))
}

/// The version query parameter, or a 400 `M_MISSING_PARAM`.
fn version_param(params: &BTreeMap<String, String>) -> Result<&str, MatrixError> {
    params
        .get("version")
        .map(String::as_str)
        .ok_or_else(|| MatrixError::missing_param("Missing version query parameter"))
}

/// The number of the account's current version, if `raw` names it.
///
/// No version at all is a 404; another version is the 403 that carries the
/// current one.
async fn current_version(state: &AppState, user_id: Uuid, raw: &str) -> Result<i64, MatrixError> {
    let current = matrix_backup_version::latest(&state.db, user_id)
        .await?
        .ok_or_else(unknown_version)?;
    if current.version.to_string() == raw {
        Ok(current.version)
    } else {
        Err(wrong_version(current.version))
    }
}

/// The number of the account's undeleted version `raw`, else a 404.
async fn existing_version(state: &AppState, user_id: Uuid, raw: &str) -> Result<i64, MatrixError> {
    let version = parse_version(raw)?;
    matrix_backup_version::get(&state.db, user_id, version)
        .await?
        .ok_or_else(unknown_version)
        .map(drop)?;
    Ok(version)
}

/// The `{etag, count}` a store or delete answers.
fn summary_document(summary: Summary) -> Value {
    json!({ "etag": summary.etag.to_string(), "count": summary.count })
}

/// The stored keys of `room_id` built from a client's `sessions`.
fn into_keys(room_id: &str, sessions: BTreeMap<String, KeyData>) -> Vec<BackupKey> {
    sessions
        .into_iter()
        .map(|(session_id, data)| session_key(room_id, &session_id, data))
        .collect()
}

/// The stored key of one session built from a client's `data`.
fn session_key(room_id: &str, session_id: &str, data: KeyData) -> BackupKey {
    BackupKey {
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
        first_message_index: data.first_message_index,
        forwarded_count: data.forwarded_count,
        is_verified: data.is_verified,
        session_data: SqlJson(data.session_data),
    }
}

/// Uploads `keys` to the current version `raw` and answers `{etag, count}`.
async fn upload(
    state: &AppState,
    user_id: Uuid,
    raw: &str,
    keys: &[BackupKey],
) -> Result<Json<Value>, MatrixError> {
    let version = current_version(state, user_id, raw).await?;
    let summary = matrix_backup_key::store(&state.db, user_id, version, keys)
        .await?
        .ok_or_else(unknown_version)?;
    Ok(Json(summary_document(summary)))
}

/// Deletes the narrowed keys of version `raw` and answers `{etag, count}`.
async fn remove(
    state: &AppState,
    user_id: Uuid,
    raw: &str,
    scope: (Option<&str>, Option<&str>),
) -> Result<Json<Value>, MatrixError> {
    let version = existing_version(state, user_id, raw).await?;
    let summary = matrix_backup_key::delete(&state.db, user_id, version, scope.0, scope.1)
        .await?
        .ok_or_else(unknown_version)?;
    Ok(Json(summary_document(summary)))
}

/// Reads the narrowed keys of version `raw`.
async fn read(
    state: &AppState,
    user_id: Uuid,
    raw: &str,
    scope: (Option<&str>, Option<&str>),
) -> Result<Vec<BackupKey>, MatrixError> {
    let version = existing_version(state, user_id, raw).await?;
    let keys = matrix_backup_key::fetch(&state.db, user_id, version, scope.0, scope.1).await?;
    Ok(keys)
}

/// The JSON a client reads one key as.
fn key_document(key: &BackupKey) -> Value {
    json!({
        "first_message_index": key.first_message_index,
        "forwarded_count": key.forwarded_count,
        "is_verified": key.is_verified,
        "session_data": key.session_data.0,
    })
}

/// The `{session_id: key}` map of `keys`.
fn sessions_map(keys: &[BackupKey]) -> Map<String, Value> {
    keys.iter()
        .map(|key| (key.session_id.clone(), key_document(key)))
        .collect()
}

/// `PUT /room_keys/keys`: stores keys of any rooms.
async fn put_all(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Query(params): Query<BTreeMap<String, String>>,
    MatrixJson(body): MatrixJson<AllData>,
) -> Result<Json<Value>, MatrixError> {
    let keys: Vec<BackupKey> = body
        .rooms
        .into_iter()
        .flat_map(|(room_id, room)| into_keys(&room_id, room.sessions))
        .collect();
    upload(&state, user.id, version_param(&params)?, &keys).await
}

/// `PUT /room_keys/keys/{roomId}`: stores keys of one room.
async fn put_room(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Path(room_id): Path<String>,
    Query(params): Query<BTreeMap<String, String>>,
    MatrixJson(body): MatrixJson<RoomData>,
) -> Result<Json<Value>, MatrixError> {
    let keys = into_keys(&room_id, body.sessions);
    upload(&state, user.id, version_param(&params)?, &keys).await
}

/// `PUT /room_keys/keys/{roomId}/{sessionId}`: stores one session's key.
async fn put_session(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Path((room_id, session_id)): Path<(String, String)>,
    Query(params): Query<BTreeMap<String, String>>,
    MatrixJson(body): MatrixJson<KeyData>,
) -> Result<Json<Value>, MatrixError> {
    let keys = vec![session_key(&room_id, &session_id, body)];
    upload(&state, user.id, version_param(&params)?, &keys).await
}

/// `GET /room_keys/keys`: every key, as `{rooms: {room: {sessions}}}`.
async fn get_all(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let keys = read(&state, user.id, version_param(&params)?, (None, None)).await?;
    let mut by_room: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
    for key in &keys {
        let _previous = by_room
            .entry(&key.room_id)
            .or_default()
            .insert(key.session_id.clone(), key_document(key));
    }
    let rooms: Map<String, Value> = by_room
        .into_iter()
        .map(|(room_id, sessions)| (room_id.to_owned(), json!({ "sessions": sessions })))
        .collect();
    Ok(Json(json!({ "rooms": rooms })))
}

/// `GET /room_keys/keys/{roomId}`: one room's keys; `{sessions: {}}` when it has none.
async fn get_room(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Path(room_id): Path<String>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let scope = (Some(room_id.as_str()), None);
    let keys = read(&state, user.id, version_param(&params)?, scope).await?;
    Ok(Json(json!({ "sessions": sessions_map(&keys) })))
}

/// `GET /room_keys/keys/{roomId}/{sessionId}`: one key, else 404.
async fn get_session(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Path((room_id, session_id)): Path<(String, String)>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let scope = (Some(room_id.as_str()), Some(session_id.as_str()));
    let keys = read(&state, user.id, version_param(&params)?, scope).await?;
    let key = keys
        .first()
        .ok_or_else(|| MatrixError::not_found("Unknown key"))?;
    Ok(Json(key_document(key)))
}

/// `DELETE /room_keys/keys`: deletes every key of the version.
async fn delete_all(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    remove(&state, user.id, version_param(&params)?, (None, None)).await
}

/// `DELETE /room_keys/keys/{roomId}`: deletes one room's keys.
async fn delete_room(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Path(room_id): Path<String>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let scope = (Some(room_id.as_str()), None);
    remove(&state, user.id, version_param(&params)?, scope).await
}

/// `DELETE /room_keys/keys/{roomId}/{sessionId}`: deletes one session's key.
async fn delete_session(
    State(state): State<AppState>,
    MatrixUser { user, .. }: MatrixUser,
    Path((room_id, session_id)): Path<(String, String)>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let scope = (Some(room_id.as_str()), Some(session_id.as_str()));
    remove(&state, user.id, version_param(&params)?, scope).await
}

#[cfg(test)]
mod tests;
