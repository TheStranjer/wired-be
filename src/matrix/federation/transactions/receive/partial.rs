//! Holding back the events a room with partial state cannot judge yet.
//!
//! While a room is joined with partial state the members are not all known,
//! so the auth rules can refuse a good event for want of its sender's
//! membership. [`hold_back`] checks such an event without storing it; when the
//! rules refuse it, it is queued in `matrix_partial_state_pending` and the
//! sender is told it was accepted. The resync hands it to the pipeline again
//! once the state is complete (see
//! [`partial_state`](crate::matrix::federation::partial_state)).

use serde_json::Value;
use tracing::info;

use super::{Ctx, Ended, ended, internal, read};
use crate::{
    error::AppError,
    matrix::{
        events::{
            builder::Pdu,
            check::{IncomingPdu, Verdict, check_event},
            context::{EventContext, compute_context},
        },
        state::StateMap,
    },
    models::matrix_partial_state,
};

/// The reason the rules refuse `pdu` in the room's state before it, if they do.
///
/// `None` also when the state before the event cannot be computed: the
/// persist step reports that itself.
async fn refusal(
    ctx: &Ctx<'_>,
    pdu: &Pdu,
    json: &Value,
    state_before: Option<&StateMap>,
) -> Result<Option<String>, Ended> {
    let context = if let Some(before) = state_before {
        EventContext {
            state_before: before.clone(),
            state_before_group: None,
            prev_state_groups: Vec::new(),
        }
    } else {
        let computed = compute_context(
            &ctx.state.db,
            &ctx.matrix.state_res_permits,
            ctx.version,
            ctx.room_id,
            &pdu.prev_events,
        )
        .await;
        match computed {
            Ok(context) => context,
            Err(_unusable) => return Ok(None),
        }
    };
    let incoming = IncomingPdu {
        event_id: &pdu.event_id,
        json,
        outlier: false,
    };
    let verdict = read(check_event(&ctx.state.db, ctx.version, &incoming, &context).await)?;
    Ok(match verdict {
        Verdict::Rejected { reason } => Some(reason),
        Verdict::Accepted | Verdict::SoftFailed { .. } => None,
    })
}

/// Queues `pdu` when the room's state is partial and the rules refuse it.
///
/// Returns the ending of a held-back event, or `None` when the event is to be
/// persisted as usual: the room's state is complete, or the rules let it in.
///
/// # Errors
///
/// The ending of a server fault, when the database fails.
pub(super) async fn hold_back(
    ctx: &Ctx<'_>,
    pdu: &Pdu,
    state_before: Option<&StateMap>,
) -> Result<Option<Ended>, Ended> {
    if !read(matrix_partial_state::is_partial(&ctx.state.db, ctx.room_id).await)? {
        return Ok(None);
    }
    let json = serde_json::to_value(&pdu.json)
        .map_err(|error| internal(&AppError::Internal(error.to_string())))?;
    let Some(reason) = refusal(ctx, pdu, &json, state_before).await? else {
        return Ok(None);
    };
    read(matrix_partial_state::queue_pdu(&ctx.state.db, ctx.room_id, ctx.origin, &json).await)?;
    info!(
        room_id = ctx.room_id,
        event_id = %pdu.event_id,
        origin = ctx.origin,
        reason = %reason,
        "held back an event until the room's state is complete"
    );
    Ok(Some(ended("queued", &reason)))
}
