//! Storing an invite of a local user to a room this server may not be in.
//!
//! This server has no state of such a room to place the event in, so the
//! invite is held as an outlier. The user's membership becomes `invite` and
//! the stripped state the inviting server sent is kept for `/sync`.

use serde_json::Value;

use crate::{
    error::{AppError, AppResult},
    matrix::{
        appservice::push::invite_received, events::builder::Pdu, state_handle::MatrixState,
        sync::notifier::Wakeup,
    },
    models::{
        matrix_event::{self, NewMatrixEvent},
        matrix_invite_room_state::{self, RemoteInvite},
        matrix_room_state::{StateChange, apply_current_state_delta},
    },
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// A countersigned invite and what came with it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Invite<'a> {
    /// The invite event, with this server's signature.
    pub(super) pdu: &'a Pdu,
    /// The invited local user.
    pub(super) invitee: &'a str,
    /// The user that sent the invite.
    pub(super) sender: &'a str,
    /// The stripped state events the inviting server sent.
    pub(super) room_state: &'a [Value],
}

/// Whether the event is stored already, which makes it a repeat of an invite.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
pub(super) async fn is_known(state: &AppState, event_id: &str) -> AppResult<bool> {
    Ok(matrix_event::get(&state.db, event_id).await?.is_some())
}

/// Stores `invite` as an outlier, makes it the user's membership and keeps its stripped state.
///
/// The three writes commit together. The invitee's waiting `/sync` is woken
/// once they have.
///
/// # Errors
///
/// [`AppError::Internal`] when the event is not JSON; any database failure
/// arrives as [`AppError::Database`].
pub(super) async fn record(
    state: &AppState,
    matrix: &MatrixState,
    invite: &Invite<'_>,
) -> AppResult<()> {
    let pdu = invite.pdu;
    let event_json = serde_json::to_value(&pdu.json)
        .map_err(|err| AppError::Internal(format!("the invite is not JSON: {err}")))?;
    let mut tx = state.db.begin().await?;
    let new = NewMatrixEvent {
        event_id: &pdu.event_id,
        room_id: &pdu.room_id,
        kind: MEMBER,
        state_key: Some(invite.invitee),
        sender: invite.sender,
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
        state_key: invite.invitee,
        event_id: Some(&pdu.event_id),
    };
    apply_current_state_delta(&mut tx, &pdu.room_id, &[slot]).await?;
    let stub = RemoteInvite {
        room_id: pdu.room_id.clone(),
        user_id: invite.invitee.to_owned(),
        sender: invite.sender.to_owned(),
        event_id: pdu.event_id.clone(),
        invite_room_state: Value::Array(invite.room_state.to_vec()),
    };
    matrix_invite_room_state::upsert(&mut *tx, &stub).await?;
    tx.commit().await?;
    matrix.notifier.notify(Wakeup {
        users: vec![invite.invitee.to_owned()],
        rooms: Vec::new(),
    });
    invite_received(state, &matrix.app_services, pdu, invite.room_state).await;
    Ok(())
}
