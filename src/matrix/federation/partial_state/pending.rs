//! Reprocessing the events held back while a room's state was partial.
//!
//! An event another server pushed that the room's rules refused while the
//! members were missing is not rejected but held in
//! `matrix_partial_state_pending` (see the receiving pipeline). Once the state
//! is complete each goes through the pipeline again, oldest first, as if it had
//! just arrived. An event that is held after the flag cleared, by a pass that
//! raced the end of the resync, is picked up by the next pass.

use tracing::info;

use super::Room;
use crate::{error::AppResult, models::matrix_partial_state};

/// The most passes over the held-back events: a pass finds those the previous one raced with.
const MAX_PASSES: usize = 3;

/// Hands every held-back event of the room to the receiving pipeline again; returns how many.
///
/// An event is forgotten once the pipeline answered, whatever it decided.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(super) async fn reprocess(room: &Room<'_>) -> AppResult<usize> {
    let mut total = 0_usize;
    for _pass in 0..MAX_PASSES {
        let held = matrix_partial_state::pending(&room.state.db, room.id).await?;
        if held.is_empty() {
            break;
        }
        for item in held {
            let outcome = room
                .matrix
                .inbound
                .pdu
                .handle_pdu(room.state, &item.origin, &item.pdu)
                .await;
            matrix_partial_state::forget_pending(&room.state.db, item.id).await?;
            total = total.saturating_add(1);
            info!(
                room_id = room.id,
                origin = %item.origin,
                event_id = outcome.as_ref().map_or("", |done| done.event_id.as_str()),
                accepted = outcome.as_ref().is_some_and(|done| done.result.is_ok()),
                "reprocessed an event held back during the partial state"
            );
        }
    }
    Ok(total)
}
