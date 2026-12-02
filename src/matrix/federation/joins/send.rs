//! `PUT /v2/send_join/{roomId}/{eventId}`: a remote user's signed join enters the room.

use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse as _, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    check_room_id, require_full_state, resident_version,
    snapshot::{Join, snapshot},
    verify::{Expected, check_join},
};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::{
            builder::Pdu,
            check::{IncomingPdu, Verdict, check_event},
            context::{ContextError, compute_context},
            persist::{Dispatch, PersistOptions, PersistOutcome, persist_event},
        },
        federation::{
            acl,
            auth::FederationRequest,
            events::stream::{PAGE_SIZE, object_body_with},
            v1_wrap::wrap_v1,
        },
        room_version::SupportedRoomVersion,
        state::StateMap,
        state_handle::MatrixState,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The query of `send_join`.
#[derive(Debug, Deserialize)]
pub(super) struct SendJoinQuery {
    /// Whether the caller accepts an answer without most member events.
    pub(super) omit_members: Option<bool>,
}

/// The 400 or 500 a failed context computation is answered with.
pub(in crate::matrix::federation) fn context_failure(err: ContextError) -> MatrixError {
    match err {
        ContextError::MissingPrevState { .. } => {
            MatrixError::invalid_param("The prev_events of the event are not known to this server")
        }
        ContextError::Resolve(source) => MatrixError::from(AppError::Internal(format!(
            "could not compute the room state: {source}"
        ))),
        ContextError::Store(source) => MatrixError::from(source),
    }
}

/// The 403 for a join the room's rules do not allow.
fn refusal(verdict: &Verdict) -> MatrixError {
    MatrixError::forbidden(
        verdict
            .reason()
            .unwrap_or("The room does not allow this join"),
    )
}

/// Checks the join against the rules, persists it and returns the room state before it.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the rules refuse the join.
async fn admit(
    state: &AppState,
    matrix: &MatrixState,
    version: SupportedRoomVersion,
    pdu: &Pdu,
) -> Result<StateMap, MatrixError> {
    let context = compute_context(
        &state.db,
        &matrix.state_res_permits,
        version,
        &pdu.room_id,
        &pdu.prev_events,
    )
    .await
    .map_err(context_failure)?;
    let json = serde_json::to_value(&pdu.json)
        .map_err(|source| AppError::Internal(format!("the join is not JSON: {source}")))?;
    let incoming = IncomingPdu {
        event_id: &pdu.event_id,
        json: &json,
        outlier: false,
    };
    let verdict = check_event(&state.db, version, &incoming, &context).await?;
    if verdict != Verdict::Accepted {
        return Err(refusal(&verdict));
    }
    let options = PersistOptions {
        dispatch: Dispatch::OnBehalfOfSender,
        ..PersistOptions::default()
    };
    match persist_event(state, version, pdu, options).await? {
        PersistOutcome::Persisted {
            verdict: stored, ..
        } if stored != Verdict::Accepted => Err(refusal(&stored)),
        PersistOutcome::Persisted { .. } | PersistOutcome::AlreadyKnown => Ok(context.state_before),
    }
}

/// The answer: the state before the join and its auth chain, streamed.
async fn respond(
    state: &AppState,
    join: &Join<'_>,
    servers: &[String],
    omit_members: bool,
) -> Result<Response, MatrixError> {
    let events = snapshot(state, join, omit_members).await?;
    let event = serde_json::to_value(&join.pdu.json)
        .map_err(|source| AppError::Internal(format!("the join is not JSON: {source}")))?;
    let scalars = [
        ("event", event),
        ("origin", json!(state.config.matrix.server_name)),
        ("members_omitted", json!(omit_members)),
        ("servers_in_room", json!(servers)),
    ];
    let fields = vec![
        ("auth_chain", events.chain_ids),
        ("state", events.state_ids),
    ];
    let body = object_body_with(&state.db, &scalars, fields, PAGE_SIZE);
    Ok((StatusCode::OK, [(CONTENT_TYPE, "application/json")], body).into_response())
}

/// `PUT /v2/send_join/{roomId}/{eventId}`: persists the signed join and answers with the room.
///
/// The event must be the `m.room.member` join of a user of the calling
/// server, with the ID in the path, and its hash and signatures must verify.
/// A join the room's rules refuse is 403 `M_FORBIDDEN`. The answer holds the
/// state before the join, the auth chain, the stored event (with this
/// server's signature when a local user authorised the join), this server's
/// name, `members_omitted` and the servers in the room before the join.
pub(super) async fn send_join(
    State(state): State<AppState>,
    Path((room_id, event_id)): Path<(String, String)>,
    query: Result<Query<SendJoinQuery>, QueryRejection>,
    request: FederationRequest<Value>,
) -> Result<Response, MatrixError> {
    check_room_id(&room_id)?;
    acl::require(&state, &room_id, request.origin.as_str()).await?;
    require_full_state(&state, &room_id, "send_join").await?;
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Matrix federation is not running"))?;
    let version = resident_version(&state, &room_id).await?;
    let expected = Expected {
        room_id: &room_id,
        event_id: &event_id,
        origin: request.origin.as_str(),
        version,
    };
    let pdu = check_join(matrix, &request.body, &expected).await?;
    let servers = matrix_room_state::joined_servers(&state.db, &room_id).await?;
    let before = admit(&state, matrix, version, &pdu).await?;
    let user = request
        .body
        .get("state_key")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let join = Join {
        pdu: &pdu,
        user,
        before: &before,
    };
    respond(&state, &join, &servers, query.omit_members.unwrap_or(false)).await
}

/// `PUT /v1/send_join/{roomId}/{eventId}`: the `v2` answer wrapped as `[200, {...}]`.
///
/// Same checks and errors as `v2`; the answer always holds the whole state,
/// as `v1` has no `omit_members`.
pub(super) async fn send_join_v1(
    state: State<AppState>,
    path: Path<(String, String)>,
    request: FederationRequest<Value>,
) -> Result<Response, MatrixError> {
    let query = Ok(Query(SendJoinQuery { omit_members: None }));
    send_join(state, path, query, request).await.map(wrap_v1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refused verdict gives its reason; an accepted one a generic message.
    #[test]
    fn a_refusal_carries_the_reason() {
        let rejected = Verdict::Rejected {
            reason: "not allowed".to_owned(),
        };
        assert_eq!(refusal(&rejected).error, "not allowed", "the reason");
        assert_eq!(refusal(&rejected).errcode, "M_FORBIDDEN", "forbidden");
        assert_eq!(
            refusal(&Verdict::Accepted).error,
            "The room does not allow this join",
            "no reason, a generic message"
        );
    }

    /// Prev events the server lacks are the caller's mistake, not a server fault.
    #[test]
    fn missing_prevs_are_invalid() {
        let err = context_failure(ContextError::MissingPrevState {
            event_ids: vec!["$a".to_owned()],
        });
        assert_eq!(err.errcode, "M_INVALID_PARAM", "a 400");
    }
}
