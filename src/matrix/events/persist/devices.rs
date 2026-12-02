//! A step of the persist pipeline: tell the device lists about a user who joined.
//!
//! After a live `join` that was not one already (a profile change of a member
//! is not a join), [`after_join`] calls
//! [`user_joined`](crate::matrix::e2ee::device_list::join::user_joined): the
//! servers the join brings in learn the joiner's devices, and the device-list
//! cache of the remote users who now share a room with a local user is
//! refreshed. A failure costs a log line; the event is stored either way.

use ruma::events::StateEventType;
use serde_json::Value;
use tracing::warn;

use super::{Job, MEMBER};
use crate::{error::AppResult, matrix::e2ee::device_list::join::user_joined, models::matrix_event};

/// The `membership` in the content of a PDU, if it has one.
fn membership_of(json: &Value) -> Option<&str> {
    json.pointer("/content/membership").and_then(Value::as_str)
}

/// Whether the member `state_key` was joined to the room before the event.
async fn was_joined(job: &Job<'_>, state_key: &str) -> AppResult<bool> {
    let slot = (StateEventType::from(MEMBER), state_key.to_owned());
    let Some(previous) = job.context.state_before.get(&slot) else {
        return Ok(false);
    };
    let stored = matrix_event::get(&job.state.db, previous.as_str()).await?;
    Ok(stored.is_some_and(|event| membership_of(&event.json) == Some("join")))
}

/// The user the committed event makes join the room, or `None` when it is no new join.
async fn is_new_join(job: &Job<'_>) -> AppResult<Option<String>> {
    let Some(target) = job.fields.state_key else {
        return Ok(None);
    };
    if !job.live() || job.fields.kind != MEMBER || membership_of(job.json) != Some("join") {
        return Ok(None);
    }
    if was_joined(job, target).await? {
        return Ok(None);
    }
    Ok(Some(target.to_owned()))
}

/// Updates the device lists for the user whose join the committed event is, if it is one.
pub(super) async fn after_join(job: &Job<'_>) {
    let joined = match is_new_join(job).await {
        Ok(Some(user)) => user,
        Ok(None) => return,
        Err(error) => {
            warn!(%error, room_id = %job.pdu.room_id, "could not tell whether an event is a join");
            return;
        }
    };
    if let Err(error) = user_joined(job.state, &job.pdu.room_id, &joined).await {
        warn!(
            %error,
            room_id = %job.pdu.room_id,
            user_id = %joined,
            "could not update the device lists for a join"
        );
    }
}
