//! The `m.signing_key_update` EDU: a remote user's cross-signing key changes.
//!
//! The content is `{user_id, master_key?, self_signing_key?}`. The user must
//! belong to the origin, and each key must be that user's. An update of a
//! user who shares no room with a local user is ignored. Otherwise the keys
//! replace the ones cached for the user and, when that changes any of them,
//! the user is marked changed, so the `/sync` of the local users who share a
//! room with them reports it and their clients query the keys again.
//!
//! Spec: server-server API, "End-to-End Encryption". Reference: Synapse
//! `SigningKeyEduUpdater.incoming_signing_key_update`.

use futures::future::BoxFuture;
use ruma::OwnedUserId;
use serde::Deserialize;
use serde_json::Value;

use super::EduHandler;
use crate::{
    matrix::e2ee::device_list::mark_device_list_changed, models::matrix_remote_device,
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The `edu_type` this handler takes.
pub const EDU_TYPE: &str = "m.signing_key_update";

/// The content of an `m.signing_key_update` EDU.
#[derive(Debug, Deserialize)]
struct Content {
    /// The user whose keys changed.
    user_id: String,
    /// The new master key, if it changed.
    #[serde(default)]
    master_key: Option<Value>,
    /// The new self-signing key, if it changed.
    #[serde(default)]
    self_signing_key: Option<Value>,
}

/// Takes `m.signing_key_update` EDUs and updates the cached cross-signing keys.
#[derive(Clone, Copy, Debug)]
pub struct SigningKeyUpdateHandler;

/// A key to store: its `key_type` and the key.
type KeyToStore<'a> = (&'static str, &'a Value);

/// The keys of `content` to store, as `(key_type, key)`, after checking they are `user_id`'s.
fn keys_to_store<'a>(user_id: &str, content: &'a Content) -> Result<Vec<KeyToStore<'a>>, String> {
    let mut keys = Vec::new();
    let given = [
        ("master", content.master_key.as_ref()),
        ("self_signing", content.self_signing_key.as_ref()),
    ];
    for (key_type, key) in given {
        let Some(key) = key.filter(|key| !key.is_null()) else {
            continue;
        };
        if key.get("user_id").and_then(Value::as_str) != Some(user_id) {
            return Err(format!("the {key_type} key is not {user_id}'s"));
        }
        keys.push((key_type, key));
    }
    Ok(keys)
}

/// Applies the EDU `content` that `origin` sent.
async fn apply(state: &AppState, origin: &str, content: &Value) -> Result<(), String> {
    let content: Content = serde_json::from_value(content.clone())
        .map_err(|err| format!("malformed m.signing_key_update: {err}"))?;
    let user = OwnedUserId::try_from(content.user_id.as_str())
        .map_err(|err| format!("the user is not a user ID: {err}"))?;
    if !user.server_name().as_str().eq_ignore_ascii_case(origin) {
        return Err(format!("the user {user} is not on the origin {origin}"));
    }
    let keys = keys_to_store(user.as_str(), &content)?;
    if keys.is_empty() {
        return Ok(());
    }
    let suffix = format!(":{}", state.config.matrix.server_name);
    let tracked = matrix_remote_device::tracked_among(
        &state.db,
        std::slice::from_ref(&content.user_id),
        &suffix,
    )
    .await
    .map_err(|err| err.to_string())?;
    if tracked.is_empty() {
        return Ok(());
    }
    let mut tx = state.db.begin().await.map_err(|err| err.to_string())?;
    let before = matrix_remote_device::cross_signing_keys(&mut *tx, user.as_str())
        .await
        .map_err(|err| err.to_string())?;
    for (key_type, key) in keys {
        matrix_remote_device::insert_cross_signing(&mut tx, user.as_str(), key_type, key)
            .await
            .map_err(|err| err.to_string())?;
    }
    let after = matrix_remote_device::cross_signing_keys(&mut *tx, user.as_str())
        .await
        .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    if before == after {
        return Ok(());
    }
    mark_device_list_changed(state, user.as_str())
        .await
        .map_err(|err| err.to_string())
}

impl EduHandler for SigningKeyUpdateHandler {
    fn handle_edu<'a>(
        &'a self,
        state: &'a AppState,
        origin: &'a str,
        content: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(apply(state, origin, content))
    }
}
