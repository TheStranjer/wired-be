//! The leave endpoints other servers call on us.
//!
//! A remote user invited to one of our rooms leaves (rejects the invite)
//! through these, and so does a remote member who wants out:
//!
//! - `GET /v1/make_leave/{roomId}/{userId}`: a template of the leave event.
//!   The user must be on the requesting server and currently invited or
//!   joined, and this server must have a member in the room, or the answer is
//!   403 `M_FORBIDDEN` (404 `M_NOT_FOUND` for a room we are not in);
//! - `PUT /v2/send_leave/{roomId}/{eventId}`: the template, filled in and
//!   signed by the user's server. It is checked (400 `M_INVALID_PARAM` when it
//!   is not a leave of a user of the origin server, or its signatures or its
//!   event ID are wrong), persisted, and the answer is `{}`. An event the
//!   auth rules reject is 403;
//! - `PUT /v1/send_leave/{roomId}/{eventId}`: the same, answered `[200, {}]`.
//!
//! Spec: Server-Server API, "Leaving Rooms (Rejecting Invites)".

use axum::{
    Json, Router,
    extract::{Path, State},
    response::{IntoResponse as _, Response},
    routing::{get, put},
};
use serde_json::{Map, Value, json};

use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::{
            builder::{BuildRequest, build_event, local_room_version},
            check::Verdict,
            clock::SystemEventClock,
            persist::{Dispatch, PersistOptions, PersistOutcome, persist_event},
        },
        federation::{
            acl,
            auth::{FederationOrigin, FederationRequest},
            fetch::verify_pdu,
            v1_wrap::wrap_v1,
        },
        room_version::SupportedRoomVersion,
        state_handle::MatrixState,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The membership of a leave.
const LEAVE: &str = "leave";
/// The memberships that may leave: invited and joined.
const LEAVABLE: [&str; 2] = ["invite", "join"];

/// The leaves area's inbound routes.
pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/make_leave/{room_id}/{user_id}", get(make_leave))
        .route("/v1/send_leave/{room_id}/{event_id}", put(send_leave_v1))
        .route("/v2/send_leave/{room_id}/{event_id}", put(send_leave))
}

/// The Matrix state, or a 500 when Matrix is not enabled.
fn matrix_of(state: &AppState) -> Result<&MatrixState, MatrixError> {
    state
        .matrix
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Matrix is not enabled"))
}

/// The server part of a user ID: what follows its first `:`.
fn server_of(user_id: &str) -> Option<&str> {
    user_id.split_once(':').map(|(_, server)| server)
}

/// The version of a room this server is resident in.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` when the room is unknown here or no local user is
/// joined to it.
async fn resident_version(
    state: &AppState,
    matrix: &MatrixState,
    room_id: &str,
) -> Result<SupportedRoomVersion, MatrixError> {
    let version = local_room_version(&state.db, room_id)
        .await?
        .ok_or_else(|| MatrixError::not_found("Unknown room"))?;
    let servers = matrix_room_state::joined_servers(&state.db, room_id).await?;
    if servers
        .iter()
        .any(|server| *server == matrix.signing_key.server_name)
    {
        Ok(version)
    } else {
        Err(MatrixError::not_found("This server is not in the room"))
    }
}

/// `GET /v1/make_leave/{roomId}/{userId}`: a leave event template for a user of the origin.
///
/// The event is built as one of our own would be (previous events, depth and
/// auth events from the room) and handed over without hashes or signatures.
async fn make_leave(
    State(state): State<AppState>,
    Path((room_id, user_id)): Path<(String, String)>,
    FederationOrigin(origin): FederationOrigin,
) -> Result<Json<Value>, MatrixError> {
    if server_of(&user_id) != Some(origin.as_str()) {
        return Err(MatrixError::forbidden(
            "The user is not on the origin server",
        ));
    }
    acl::require(&state, &room_id, origin.as_str()).await?;
    let matrix = matrix_of(&state)?;
    let _version = resident_version(&state, matrix, &room_id).await?;
    let membership = matrix_room_state::membership_of(&state.db, &room_id, &user_id).await?;
    if !membership.is_some_and(|row| LEAVABLE.contains(&row.membership.as_str())) {
        return Err(MatrixError::forbidden(
            "The user is neither invited to nor in the room",
        ));
    }
    let content = json!({"membership": LEAVE});
    let pdu = build_event(
        &state,
        &SystemEventClock,
        &BuildRequest {
            room_id: &room_id,
            sender: &user_id,
            event_type: MEMBER,
            state_key: Some(&user_id),
            content: &content,
            redacts: None,
        },
    )
    .await?;
    let mut event: Map<String, Value> = serde_json::to_value(&pdu.json)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| MatrixError::unknown("The leave event could not be built"))?;
    for signed in ["hashes", "signatures"] {
        let _removed = event.remove(signed);
    }
    let _previous = event.insert(
        "origin".to_owned(),
        Value::from(matrix.signing_key.server_name.clone()),
    );
    Ok(Json(json!({
        "room_version": pdu.version.as_str(),
        "event": event,
    })))
}

/// Checks that `body` is a leave event of a user of `origin` in `room_id`.
///
/// The spec has the server answer `M_INVALID_PARAM` when the type is not
/// `m.room.member`, the membership is not `leave`, the sender is not a user
/// of the origin, or the `state_key` is not the sender.
fn check_leave(body: &Value, room_id: &str, origin: &str) -> Result<(), MatrixError> {
    let text = |name: &str| body.get(name).and_then(Value::as_str);
    let membership = body.pointer("/content/membership").and_then(Value::as_str);
    let sender = text("sender");
    let valid = text("type") == Some(MEMBER)
        && membership == Some(LEAVE)
        && sender.is_some_and(|user| server_of(user) == Some(origin))
        && text("state_key") == sender
        && text("room_id").is_none_or(|id| id == room_id);
    if valid {
        Ok(())
    } else {
        Err(MatrixError::invalid_param(
            "Not a leave event of a user of the origin server in this room",
        ))
    }
}

/// The error a failed persist is answered with.
///
/// A prev event this server does not hold is the sender's mistake.
fn persist_failure(error: AppError) -> MatrixError {
    if let AppError::Conflict(detail) = &error {
        return MatrixError::invalid_param(detail);
    }
    MatrixError::from(error)
}

/// `PUT /v2/send_leave/{roomId}/{eventId}`: accepts the signed leave of a user of the origin.
async fn send_leave(
    State(state): State<AppState>,
    Path((room_id, event_id)): Path<(String, String)>,
    request: FederationRequest<Value>,
) -> Result<Json<Value>, MatrixError> {
    let FederationRequest { origin, body } = request;
    acl::require(&state, &room_id, origin.as_str()).await?;
    let matrix = matrix_of(&state)?;
    let version = resident_version(&state, matrix, &room_id).await?;
    check_leave(&body, &room_id, origin.as_str())?;
    let pdu = verify_pdu(&matrix.key_ring, version, &body, &event_id)
        .await
        .map_err(|error| MatrixError::invalid_param(&error.to_string()))?;
    if pdu.room_id != room_id {
        return Err(MatrixError::invalid_param("The event is in another room"));
    }
    let options = PersistOptions {
        dispatch: Dispatch::OnBehalfOfSender,
        ..PersistOptions::default()
    };
    let outcome = persist_event(&state, version, &pdu, options)
        .await
        .map_err(persist_failure)?;
    match outcome {
        PersistOutcome::Persisted {
            verdict: Verdict::Rejected { reason },
            ..
        } => Err(MatrixError::forbidden(&reason)),
        PersistOutcome::Persisted { .. } | PersistOutcome::AlreadyKnown => Ok(Json(json!({}))),
    }
}

/// `PUT /v1/send_leave/{roomId}/{eventId}`: the `v2` answer wrapped as `[200, {...}]`.
async fn send_leave_v1(
    state: State<AppState>,
    path: Path<(String, String)>,
    request: FederationRequest<Value>,
) -> Result<Response, MatrixError> {
    let answer = send_leave(state, path, request).await?;
    Ok(wrap_v1(answer.into_response()))
}
