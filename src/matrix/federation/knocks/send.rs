//! `PUT /v1/send_knock/{roomId}/{eventId}`: a remote user's signed knock enters the room.

use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::{
            builder::Pdu,
            check::{IncomingPdu, Verdict, check_event},
            context::compute_context,
            persist::{Dispatch, PersistOptions, PersistOutcome, persist_event},
        },
        federation::{
            acl,
            auth::FederationRequest,
            joins::{
                check_room_id, resident_version,
                send::context_failure,
                verify::{Expected, check_knock},
            },
            pdu_json,
        },
        room_version::SupportedRoomVersion,
        state_handle::MatrixState,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The state events a knocker is shown, each with the state key `""`.
///
/// The same set an invite carries, here as full PDUs.
const STRIPPED_TYPES: [&str; 7] = [
    "m.room.create",
    "m.room.join_rules",
    "m.room.name",
    "m.room.avatar",
    "m.room.canonical_alias",
    "m.room.encryption",
    "m.room.topic",
];

/// The 403 for a knock the room's rules do not allow.
fn refusal(verdict: &Verdict) -> MatrixError {
    MatrixError::forbidden(
        verdict
            .reason()
            .unwrap_or("The room does not allow this knock"),
    )
}

/// Checks the knock against the rules and persists it, to be sent on behalf of its origin.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the rules refuse the knock.
async fn admit(
    state: &AppState,
    matrix: &MatrixState,
    version: SupportedRoomVersion,
    pdu: &Pdu,
) -> Result<(), MatrixError> {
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
        .map_err(|source| AppError::Internal(format!("the knock is not JSON: {source}")))?;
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
        PersistOutcome::Persisted { .. } | PersistOutcome::AlreadyKnown => Ok(()),
    }
}

/// The room's stripped state as full PDUs without `unsigned`, `m.room.create` first.
async fn knock_room_state(state: &AppState, room_id: &str) -> Result<Vec<Value>, MatrixError> {
    let mut events = Vec::new();
    for kind in STRIPPED_TYPES {
        if let Some(event) =
            matrix_room_state::current_state_event(&state.db, room_id, kind, "").await?
        {
            events.push(pdu_json(&event.json));
        }
    }
    Ok(events)
}

/// `PUT /v1/send_knock/{roomId}/{eventId}`: persists the signed knock and answers with the room's stripped state.
///
/// The event must be the `m.room.member` knock of a user of the calling
/// server, with the ID in the path, and its hash and signatures must verify;
/// anything else is 400 `M_INVALID_PARAM`. A knock the room's rules refuse is
/// 403 `M_FORBIDDEN`. The stored knock is sent on to the room's other
/// servers on behalf of the origin.
pub(super) async fn send_knock(
    State(state): State<AppState>,
    Path((room_id, event_id)): Path<(String, String)>,
    request: FederationRequest<Value>,
) -> Result<Json<Value>, MatrixError> {
    check_room_id(&room_id)?;
    acl::require(&state, &room_id, request.origin.as_str()).await?;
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
    let pdu = check_knock(matrix, &request.body, &expected).await?;
    admit(&state, matrix, version, &pdu).await?;
    let events = knock_room_state(&state, &room_id).await?;
    Ok(Json(json!({"knock_room_state": events})))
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
            "The room does not allow this knock",
            "no reason, a generic message"
        );
    }

    /// The create event leads the stripped types.
    #[test]
    fn the_create_event_is_listed_first() {
        assert_eq!(
            STRIPPED_TYPES.first(),
            Some(&"m.room.create"),
            "create first"
        );
    }
}
