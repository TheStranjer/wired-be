//! The `m.device_list_update` EDU: a remote user's device list changes.
//!
//! The content names one device of a user of the origin, its `stream_id` and
//! the ids it follows in `prev_id`, and carries the device's new keys, or
//! says it was deleted. The user must belong to the origin. An update of a
//! user who shares no room with a local user is ignored: nothing of theirs
//! is cached. Otherwise it goes to
//! [`apply_device_list_update`], which applies it in place or resyncs the
//! user's devices when one was missed.
//!
//! Spec: server-server API, "Device Management". Reference: Synapse
//! `DeviceListUpdater.incoming_device_list_update`.

use futures::future::BoxFuture;
use ruma::OwnedUserId;
use serde_json::Value;

use super::EduHandler;
use crate::{
    matrix::e2ee::remote_devices::{DeviceListUpdate, apply_device_list_update},
    models::matrix_remote_device,
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The `edu_type` this handler takes.
pub const EDU_TYPE: &str = "m.device_list_update";

/// Takes `m.device_list_update` EDUs and applies them to the cached device lists.
#[derive(Clone, Copy, Debug)]
pub struct DeviceListUpdateHandler;

/// Applies the EDU `content` that `origin` sent.
async fn apply(state: &AppState, origin: &str, content: &Value) -> Result<(), String> {
    let update: DeviceListUpdate = serde_json::from_value(content.clone())
        .map_err(|err| format!("malformed m.device_list_update: {err}"))?;
    let user = OwnedUserId::try_from(update.user_id.as_str())
        .map_err(|err| format!("the user is not a user ID: {err}"))?;
    if !user.server_name().as_str().eq_ignore_ascii_case(origin) {
        return Err(format!("the user {user} is not on the origin {origin}"));
    }
    let suffix = format!(":{}", state.config.matrix.server_name);
    let tracked = matrix_remote_device::tracked_among(
        &state.db,
        std::slice::from_ref(&update.user_id),
        &suffix,
    )
    .await
    .map_err(|err| err.to_string())?;
    if tracked.is_empty() {
        return Ok(());
    }
    apply_device_list_update(state, &update)
        .await
        .map(|_outcome| ())
        .map_err(|err| err.to_string())
}

impl EduHandler for DeviceListUpdateHandler {
    fn handle_edu<'a>(
        &'a self,
        state: &'a AppState,
        origin: &'a str,
        content: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(apply(state, origin, content))
    }
}
