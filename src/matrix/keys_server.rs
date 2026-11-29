//! This server's own signing keys and the notary service, under `/_matrix/key`.
//!
//! * `GET /v2/server` is this server's key document: its `verify_keys`, the
//!   retired keys under `old_verify_keys`, a `valid_until_ts` a week out, and
//!   its own signature.
//! * `POST /v2/query` and `GET /v2/query/{serverName}` answer for other
//!   servers from `matrix_server_keys`, honouring `minimum_valid_until_ts`
//!   and adding this server's signature to each document. A query for this
//!   server itself is answered from the live key. Keys missing from the cache
//!   are not fetched from their origin: the answer simply omits them.
//!
//! Spec: Server-Server API, "Retrieving server keys" and "Querying Keys
//! Through Another Server". Reference: Synapse `synapse/rest/key/v2/`.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    error::MatrixError, json::MatrixJson, signing::to_canonical_object,
    signing_key::ServerSigningKey, state_handle::MatrixState,
};
use crate::{
    error::{AppError, AppResult},
    models::matrix_server_key::{self, OldSigningKey},
    state::AppState,
};

/// How long a key document this server serves claims to be valid: seven days, in milliseconds.
pub const KEY_VALIDITY_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// The query parameter of `GET /v2/query/{serverName}` that sets the minimum validity.
const MINIMUM_PARAM: &str = "minimum_valid_until_ts";

/// What the notary was asked for: one server's keys, optionally one key.
#[derive(Clone, Debug, PartialEq, Eq)]
struct KeyRequest {
    /// The server whose keys are wanted.
    server_name: String,
    /// The one key wanted, `ed25519:<id>`; any key of the server when `None`.
    key_id: Option<String>,
    /// The document must be valid until at least this many milliseconds since the epoch.
    minimum_valid_until_ts: i64,
}

/// The criteria of one key in a `POST /v2/query` body.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
struct KeyCriteria {
    /// The least `valid_until_ts` the caller accepts; `None` accepts any.
    minimum_valid_until_ts: Option<i64>,
}

/// The body of `POST /v2/query`: server name, then key id, then criteria.
#[derive(Clone, Debug, Deserialize)]
struct QueryBody {
    /// The keys wanted; a server with no key ids asks for all its keys.
    server_keys: BTreeMap<String, BTreeMap<String, KeyCriteria>>,
}

impl QueryBody {
    /// One [`KeyRequest`] per key asked for, one per server that names none.
    fn into_requests(self) -> Vec<KeyRequest> {
        self.server_keys
            .into_iter()
            .flat_map(|(server_name, keys)| {
                if keys.is_empty() {
                    return vec![KeyRequest {
                        server_name,
                        key_id: None,
                        minimum_valid_until_ts: 0,
                    }];
                }
                keys.into_iter()
                    .map(|(key_id, criteria)| KeyRequest {
                        server_name: server_name.clone(),
                        key_id: Some(key_id),
                        minimum_valid_until_ts: criteria.minimum_valid_until_ts.unwrap_or(0),
                    })
                    .collect()
            })
            .collect()
    }
}

/// The key endpoints' routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v2/server", get(server_keys))
        .route("/v2/query", post(query_keys))
        .route("/v2/query/{server_name}", get(query_server_keys))
}

/// The current time in milliseconds since the Unix epoch.
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The Matrix state, which a mounted key router always has.
fn matrix_of(state: &AppState) -> Result<&MatrixState, MatrixError> {
    state
        .matrix
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Matrix is not enabled on this server"))
}

/// `document` as canonical JSON with `key`'s signature added.
fn sign_document(key: &ServerSigningKey, document: &Value) -> AppResult<Value> {
    let mut object = to_canonical_object(document).map_err(|err| {
        AppError::Internal(format!("a key document is not canonical JSON: {err}"))
    })?;
    key.sign_json(&mut object)?;
    serde_json::to_value(object)
        .map_err(|err| AppError::Internal(format!("a signed key document is unreadable: {err}")))
}

/// This server's own key document, signed with `key`.
///
/// `old` are the retired keys; one that shares the current key's id is left out.
fn own_document(
    key: &ServerSigningKey,
    old: &[OldSigningKey],
    valid_until_ts: i64,
) -> AppResult<Value> {
    let verify_keys: Map<String, Value> =
        std::iter::once((key.key_id.clone(), json!({"key": key.public_key_base64()}))).collect();
    let old_verify_keys: Map<String, Value> = old
        .iter()
        .filter(|retired| retired.key_id != key.key_id)
        .map(|retired| {
            (
                retired.key_id.clone(),
                json!({"key": retired.public_key, "expired_ts": retired.expired_ts}),
            )
        })
        .collect();
    let document = json!({
        "server_name": key.server_name,
        "verify_keys": verify_keys,
        "old_verify_keys": old_verify_keys,
        "valid_until_ts": valid_until_ts,
    });
    sign_document(key, &document)
}

/// Whether `document` lists `key_id` among its keys; any document does when `key_id` is `None`.
fn names_key(document: &Value, key_id: Option<&str>) -> bool {
    let Some(id) = key_id else {
        return true;
    };
    ["verify_keys", "old_verify_keys"]
        .iter()
        .any(|field| document.get(field).and_then(|keys| keys.get(id)).is_some())
}

/// The answer to `request` for this server itself, from the live key.
async fn own_answer(
    state: &AppState,
    matrix: &MatrixState,
    request: &KeyRequest,
    now: i64,
) -> AppResult<Option<Value>> {
    let valid_until_ts = now.saturating_add(KEY_VALIDITY_MS);
    if request.minimum_valid_until_ts > valid_until_ts {
        return Ok(None);
    }
    let old = matrix_server_key::old_signing_keys(&state.db).await?;
    let document = own_document(&matrix.signing_key, &old, valid_until_ts)?;
    Ok(names_key(&document, request.key_id.as_deref()).then_some(document))
}

/// The answer to `request` for another server, from the cache, with our signature added.
async fn notary_answer(
    state: &AppState,
    matrix: &MatrixState,
    request: &KeyRequest,
) -> AppResult<Option<Value>> {
    let stored = matrix_server_key::latest_document(
        &state.db,
        &request.server_name,
        request.key_id.as_deref(),
        request.minimum_valid_until_ts,
    )
    .await?;
    stored
        .map(|document| sign_document(&matrix.signing_key, &document))
        .transpose()
}

/// The `{"server_keys": [...]}` answer to `requests`; what is not known is left out.
async fn answer(state: &AppState, requests: &[KeyRequest]) -> Result<Json<Value>, MatrixError> {
    let matrix = matrix_of(state)?;
    let now = now_ms();
    let mut documents: Vec<Value> = Vec::new();
    for request in requests {
        let found = if request.server_name == matrix.signing_key.server_name {
            own_answer(state, matrix, request, now).await?
        } else {
            notary_answer(state, matrix, request).await?
        };
        let Some(document) = found else {
            continue;
        };
        if !documents.contains(&document) {
            documents.push(document);
        }
    }
    Ok(Json(json!({"server_keys": documents})))
}

/// `GET /v2/server`: this server's signed key document.
async fn server_keys(State(state): State<AppState>) -> Result<Json<Value>, MatrixError> {
    let matrix = matrix_of(&state)?;
    let old = matrix_server_key::old_signing_keys(&state.db).await?;
    let valid_until_ts = now_ms().saturating_add(KEY_VALIDITY_MS);
    let document = own_document(&matrix.signing_key, &old, valid_until_ts)?;
    Ok(Json(document))
}

/// `POST /v2/query`: the notary answer for every server and key in the body.
async fn query_keys(
    State(state): State<AppState>,
    MatrixJson(body): MatrixJson<QueryBody>,
) -> Result<Json<Value>, MatrixError> {
    answer(&state, &body.into_requests()).await
}

/// The `minimum_valid_until_ts` of a `GET` query, 0 when absent.
fn minimum_param(params: &BTreeMap<String, String>) -> Result<i64, MatrixError> {
    params.get(MINIMUM_PARAM).map_or(Ok(0), |raw| {
        raw.parse::<i64>().map_err(|err| {
            MatrixError::invalid_param(&format!("{MINIMUM_PARAM} is not an integer: {err}"))
        })
    })
}

/// `GET /v2/query/{serverName}`: the notary answer for all of one server's keys.
async fn query_server_keys(
    State(state): State<AppState>,
    Path(server_name): Path<String>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let request = KeyRequest {
        server_name,
        key_id: None,
        minimum_valid_until_ts: minimum_param(&params)?,
    };
    answer(&state, &[request]).await
}

#[cfg(test)]
mod tests;
