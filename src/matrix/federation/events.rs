//! Federation event and state retrieval endpoints.
//!
//! Other servers read our rooms through these:
//!
//! - `GET /v1/event/{eventId}`: one PDU, passed through
//!   [`filter_for_server`];
//! - `GET /v1/state/{roomId}?event_id=`: the room state after an event, with
//!   its auth chain, as PDUs;
//! - `GET /v1/state_ids/{roomId}?event_id=`: the same as event IDs;
//! - `GET /v1/event_auth/{roomId}/{eventId}`: the auth chain of an event;
//! - `POST /v1/get_missing_events/{roomId}`: up to 20 events back from the latest ones the sender has.
//!
//! The requesting server must have a member in the room, or the room must be
//! world-readable, or the answer is 403 `M_FORBIDDEN`. PDUs
//! are served as stored, in federation format. State and auth chains are
//! written as a stream, a page of events at a time, so a room
//! with more than 50,000 state events does not have to fit in memory.
//!
//! Spec: Server-Server API, "Retrieving events" and "Room state".

pub(in crate::matrix::federation) mod access;
mod missing;
pub(in crate::matrix::federation) mod stream;
#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse as _, Response},
    routing::{get, post},
};
use ruma::OwnedEventId;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::warn;

use self::{
    access::{find_event, require_access},
    stream::{PAGE_SIZE, object_body},
};
use super::{acl, auth::FederationOrigin};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::visibility::filter_for_server,
        state::auth_chain::{AuthWalkError, auth_chain_ids},
    },
    models::matrix_state_group::{self, StateAt},
    state::AppState,
};

/// The message of the 404 answered when no state is stored at the event.
const NO_STATE_MESSAGE: &str = "The state at that event is not known";

/// The events area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/event/{event_id}", get(event))
        .route("/v1/state/{room_id}", get(room_state))
        .route("/v1/state_ids/{room_id}", get(room_state_ids))
        .route("/v1/event_auth/{room_id}/{event_id}", get(event_auth))
        .route(
            "/v1/get_missing_events/{room_id}",
            post(missing::get_missing_events),
        )
}

/// The query of the state endpoints.
#[derive(Debug, Deserialize)]
struct StateQuery {
    /// The event whose state is wanted.
    event_id: Option<String>,
}

/// A room's state at an event, and the auth chain of that state, as event IDs.
struct Snapshot {
    /// The events making up the state, sorted.
    state_ids: Vec<String>,
    /// The auth chain of the state, sorted.
    chain_ids: Vec<String>,
}

/// The 500 a failed auth chain walk is answered with.
fn chain_failure(err: &AuthWalkError) -> MatrixError {
    match err {
        AuthWalkError::TooLarge { .. } => {
            MatrixError::unknown("The auth chain is too large to serve")
        }
        AuthWalkError::InvalidEventId(_) | AuthWalkError::Database(_) => {
            warn!(error = %err, "an auth chain could not be read");
            MatrixError::unknown("Internal server error")
        }
    }
}

/// The IDs of the auth chain of `seeds`, sorted.
async fn chain_of(
    state: &AppState,
    room_id: &str,
    seeds: &[OwnedEventId],
) -> Result<Vec<String>, MatrixError> {
    let chain = auth_chain_ids(&state.db, room_id, seeds)
        .await
        .map_err(|err| chain_failure(&err))?;
    let mut ids: Vec<String> = chain.iter().map(ToString::to_string).collect();
    ids.sort_unstable();
    Ok(ids)
}

/// A response whose JSON body is streamed.
fn json_stream(body: axum::body::Body) -> Response {
    (StatusCode::OK, [(CONTENT_TYPE, "application/json")], body).into_response()
}

/// Checks access and finds the state after the event the query names.
async fn snapshot(
    state: &AppState,
    origin: &str,
    room_id: &str,
    query: Result<Query<StateQuery>, QueryRejection>,
) -> Result<Snapshot, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let event_id = query
        .event_id
        .ok_or_else(|| MatrixError::missing_param("Missing the event_id query parameter"))?;
    acl::require(state, room_id, origin).await?;
    require_access(&state.db, origin, room_id).await?;
    find_event(&state.db, Some(room_id), &event_id)
        .await
        .map(drop)?;
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let at_event = matrix_state_group::state_for_event(&mut conn, &event_id, StateAt::After)
        .await?
        .ok_or_else(|| MatrixError::not_found(NO_STATE_MESSAGE))?;
    drop(conn);
    let seeds: Vec<OwnedEventId> = at_event.values().cloned().collect();
    let mut state_ids: Vec<String> = seeds.iter().map(ToString::to_string).collect();
    state_ids.sort_unstable();
    let chain_ids = chain_of(state, room_id, &seeds).await?;
    Ok(Snapshot {
        state_ids,
        chain_ids,
    })
}

/// `GET /v1/event/{eventId}`: a transaction holding the one PDU.
async fn event(
    State(state): State<AppState>,
    Path(event_id): Path<String>,
    FederationOrigin(origin): FederationOrigin,
) -> Result<Json<Value>, MatrixError> {
    let stored = find_event(&state.db, None, &event_id).await?;
    acl::require(&state, &stored.room_id, origin.as_str()).await?;
    require_access(&state.db, origin.as_str(), &stored.room_id).await?;
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let visible = filter_for_server(&mut conn, origin.as_str(), vec![stored]).await?;
    let pdus: Vec<Value> = visible.into_iter().map(|found| found.json).collect();
    Ok(Json(json!({
        "origin": state.config.matrix.server_name,
        "origin_server_ts": chrono::Utc::now().timestamp_millis(),
        "pdus": pdus,
    })))
}

/// `GET /v1/state/{roomId}?event_id=`: the state at the event, and its auth chain, as PDUs.
async fn room_state(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    query: Result<Query<StateQuery>, QueryRejection>,
    FederationOrigin(origin): FederationOrigin,
) -> Result<Response, MatrixError> {
    let found = snapshot(&state, origin.as_str(), &room_id, query).await?;
    let fields = vec![("auth_chain", found.chain_ids), ("pdus", found.state_ids)];
    Ok(json_stream(object_body(&state.db, fields, PAGE_SIZE)))
}

/// `GET /v1/state_ids/{roomId}?event_id=`: the state at the event, and its auth chain, as IDs.
async fn room_state_ids(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    query: Result<Query<StateQuery>, QueryRejection>,
    FederationOrigin(origin): FederationOrigin,
) -> Result<Json<Value>, MatrixError> {
    let found = snapshot(&state, origin.as_str(), &room_id, query).await?;
    Ok(Json(json!({
        "auth_chain_ids": found.chain_ids,
        "pdu_ids": found.state_ids,
    })))
}

/// `GET /v1/event_auth/{roomId}/{eventId}`: the auth chain of the event, as PDUs.
async fn event_auth(
    State(state): State<AppState>,
    Path((room_id, event_id)): Path<(String, String)>,
    FederationOrigin(origin): FederationOrigin,
) -> Result<Response, MatrixError> {
    acl::require(&state, &room_id, origin.as_str()).await?;
    require_access(&state.db, origin.as_str(), &room_id).await?;
    let stored = find_event(&state.db, Some(&room_id), &event_id).await?;
    let seed = OwnedEventId::try_from(stored.event_id.as_str())
        .map_err(|_invalid| MatrixError::unknown("Internal server error"))?;
    let chain_ids = chain_of(&state, &room_id, &[seed]).await?;
    Ok(json_stream(object_body(
        &state.db,
        vec![("auth_chain", chain_ids)],
        PAGE_SIZE,
    )))
}
