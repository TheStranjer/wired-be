//! Rejecting a local user's invite to, or rescinding their knock on, a room this server is not in.
//!
//! This server has no state of such a room, so it cannot build a leave event
//! itself. [`reject_remote_invite`] has the inviting server take the leave
//! (`make_leave`, then `send_leave`, see [`remote`](super::remote)), and
//! [`rescind_remote_knock`] has the server that took the knock do the same.
//! When that server cannot be reached, or refuses, the invite or knock is
//! still ended here alone, with a leave event signed by this server, which
//! the spec allows; the failure is logged. Either way the user's membership
//! becomes `leave` and the stored invite or knock is dropped. A reason the
//! user gave is in the content of the leave event, however it was made.

#[cfg(test)]
mod tests;

use serde_json::Value;
use tracing::warn;

use super::remote::{leave_through, local_rejection};
use crate::{
    error::{AppError, AppResult},
    matrix::{events::builder::Pdu, state_handle::MatrixState, sync::notifier::Wakeup},
    models::{
        matrix_event::{self, NewMatrixEvent},
        matrix_invite_room_state::{self, RemoteInvite},
        matrix_knock_room_state::{self, RemoteKnock},
        matrix_room_state::{StateChange, apply_current_state_delta},
    },
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// The leave of the invited user through `destination`, the server that invited them.
///
/// The error is what went wrong, for the log.
async fn through(
    matrix: &MatrixState,
    destination: Option<&str>,
    invite: &RemoteInvite,
    reason: Option<&str>,
) -> Result<Pdu, String> {
    let destination = destination.ok_or_else(|| "there is no server to ask".to_owned())?;
    leave_through(
        matrix,
        destination,
        &invite.room_id,
        &invite.user_id,
        reason,
    )
    .await
    .map_err(|error| error.to_string())
}

/// Rejects `invite`, a local user's invite to a room this server is not in.
///
/// The inviting server is asked to take the leave; if that fails, the invite
/// is rejected here alone and the failure is logged. The user's waiting
/// `/sync` is woken once the membership has changed.
///
/// # Errors
///
/// [`AppError::Internal`] when Matrix is not enabled or the leave event
/// cannot be built; any database failure arrives as [`AppError::Database`].
pub async fn reject_remote_invite(
    state: &AppState,
    invite: &RemoteInvite,
    reason: Option<&str>,
) -> AppResult<()> {
    reject_through(state, invite, invite.inviting_server(), reason).await
}

/// Rescinds `knock`, a local user's knock on a room this server is not in.
///
/// The server that took the knock is asked to take the leave, as for a
/// rejected invite; if that fails, the knock is rescinded here alone and the
/// failure is logged. The user's waiting `/sync` is woken once the membership
/// has changed.
///
/// # Errors
///
/// As [`reject_remote_invite`].
pub async fn rescind_remote_knock(
    state: &AppState,
    knock: &RemoteKnock,
    reason: Option<&str>,
) -> AppResult<()> {
    let stand_in = RemoteInvite {
        room_id: knock.room_id.clone(),
        user_id: knock.user_id.clone(),
        sender: knock.user_id.clone(),
        event_id: knock.event_id.clone(),
        invite_room_state: knock.knock_room_state.clone(),
    };
    reject_through(state, &stand_in, Some(&knock.server), reason).await
}

/// Has `destination` take the leave of the user of `invite`, or leaves here alone.
async fn reject_through(
    state: &AppState,
    invite: &RemoteInvite,
    destination: Option<&str>,
    reason: Option<&str>,
) -> AppResult<()> {
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| AppError::Internal("Matrix is not enabled".to_owned()))?;
    let pdu = match through(matrix, destination, invite, reason).await {
        Ok(pdu) => pdu,
        Err(failure) => {
            warn!(
                room_id = %invite.room_id,
                user_id = %invite.user_id,
                error = %failure,
                "the resident server could not take the leave; leaving locally"
            );
            let now_ms = matrix.federation.now_ms();
            local_rejection(&matrix.signing_key, invite, now_ms, reason)
                .map_err(|error| AppError::Internal(format!("no local leave event: {error}")))?
        }
    };
    let departure = OutOfBandLeave {
        room_id: &invite.room_id,
        user_id: &invite.user_id,
        sender: &invite.user_id,
        pdu: &pdu,
    };
    record_leave(state, &departure).await?;
    matrix.notifier.notify(Wakeup {
        users: vec![invite.user_id.clone()],
        rooms: Vec::new(),
    });
    Ok(())
}

/// A leave that ends a local user's invite to, or knock on, a room this server is not in.
#[derive(Clone, Copy, Debug)]
pub(in crate::matrix::federation) struct OutOfBandLeave<'a> {
    /// The room.
    pub(in crate::matrix::federation) room_id: &'a str,
    /// The local user who leaves.
    pub(in crate::matrix::federation) user_id: &'a str,
    /// Who sent the leave: the user, or the inviter rescinding their invite.
    pub(in crate::matrix::federation) sender: &'a str,
    /// The leave event.
    pub(in crate::matrix::federation) pdu: &'a Pdu,
}

/// Stores a leave, makes it the user's membership and drops the invite or knock.
///
/// The event is held as an outlier: this server has no state of the room to
/// place it in. The writes commit together.
///
/// # Errors
///
/// [`AppError::Internal`] when the event is not JSON; any database failure
/// arrives as [`AppError::Database`].
pub(in crate::matrix::federation) async fn record_leave(
    state: &AppState,
    leave: &OutOfBandLeave<'_>,
) -> AppResult<()> {
    let OutOfBandLeave {
        room_id,
        user_id,
        sender,
        pdu,
    } = *leave;
    let event_json = serde_json::to_value(&pdu.json)
        .map_err(|err| AppError::Internal(format!("the leave event is not JSON: {err}")))?;
    let mut tx = state.db.begin().await?;
    let new = NewMatrixEvent {
        event_id: &pdu.event_id,
        room_id,
        kind: MEMBER,
        state_key: Some(user_id),
        sender,
        origin_server_ts: event_json
            .get("origin_server_ts")
            .and_then(Value::as_i64)
            .unwrap_or_default(),
        depth: pdu.depth,
        topological_ordering: pdu.depth,
        json: &event_json,
        outlier: true,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &pdu.prev_events,
        auth_events: &pdu.auth_events,
    };
    let _stored = matrix_event::insert(&mut tx, &new).await?;
    let slot = StateChange {
        kind: MEMBER,
        state_key: user_id,
        event_id: Some(&pdu.event_id),
    };
    apply_current_state_delta(&mut tx, room_id, &[slot]).await?;
    matrix_invite_room_state::delete(&mut *tx, room_id, user_id)
        .await
        .map(drop)?;
    matrix_knock_room_state::delete(&mut *tx, room_id, user_id)
        .await
        .map(drop)?;
    tx.commit().await?;
    Ok(())
}
