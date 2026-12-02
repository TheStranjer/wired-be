//! The `m.direct_to_device` EDU: to-device messages for local users.
//!
//! The content is `{sender, type, message_id, messages}`, where `messages`
//! maps a user ID to a device ID (or `*`, every device) to the message
//! content. The sender must belong to the origin that sent the EDU. A
//! `(origin, message_id)` is delivered once: a repeat within 24 hours is
//! accepted and dropped. Messages for users of other servers are ignored.
//! Delivery is the same as for `PUT /sendToDevice` (see
//! [`crate::matrix::e2ee::to_device`]).
//!
//! Spec: server-server API, "Send-to-device messaging". Reference: Synapse
//! `DeviceMessageHandler.on_direct_to_device_edu`.

use futures::future::BoxFuture;
use ruma::OwnedUserId;
use serde::Deserialize;
use serde_json::Value;

use super::EduHandler;
use crate::{
    matrix::{
        appservice,
        e2ee::to_device::{self, DeviceContents, Header, Messages},
    },
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The `edu_type` this handler takes.
pub const EDU_TYPE: &str = "m.direct_to_device";

/// How long a `message_id` is remembered: 24 hours.
const REMEMBER_HOURS: i32 = 24;

/// Forgets the message ids older than [`REMEMBER_HOURS`].
const SWEEP_SQL: &str = "DELETE FROM matrix_federation_to_device_seen
 WHERE inserted_at < now() - make_interval(hours => $1)";

/// Remembers a message id; no row is written when it was seen.
const CLAIM_SQL: &str = "INSERT INTO matrix_federation_to_device_seen (origin, message_id)
     VALUES ($1, $2)
ON CONFLICT DO NOTHING";

/// The content of an `m.direct_to_device` EDU.
#[derive(Debug, Deserialize)]
struct Content {
    /// The user who sent the messages.
    sender: String,
    /// The event type of every message.
    #[serde(rename = "type")]
    event_type: String,
    /// Identifies the EDU, so a repeat is delivered once.
    message_id: String,
    /// The content for each device of each user.
    #[serde(default)]
    messages: Messages,
}

/// Takes `m.direct_to_device` EDUs and delivers them to the inboxes of local devices.
#[derive(Clone, Copy, Debug)]
pub struct DirectToDeviceHandler;

/// The error text for a database failure.
fn database(err: &sqlx::Error) -> String {
    format!("database error: {err}")
}

/// The local recipients among `messages`; users of other servers and bad IDs are left out.
fn local_recipients(local_server: &str, messages: Messages) -> Vec<(OwnedUserId, DeviceContents)> {
    messages
        .into_iter()
        .filter_map(|(user, contents)| {
            let user_id = OwnedUserId::try_from(user.as_str()).ok()?;
            (user_id.server_name().as_str() == local_server).then_some((user_id, contents))
        })
        .collect()
}

/// Delivers the EDU `content` that `origin` sent.
async fn deliver(state: &AppState, origin: &str, content: &Value) -> Result<(), String> {
    let content: Content = serde_json::from_value(content.clone())
        .map_err(|err| format!("malformed m.direct_to_device: {err}"))?;
    let sender = OwnedUserId::try_from(content.sender.as_str())
        .map_err(|err| format!("the sender is not a user ID: {err}"))?;
    if !sender.server_name().as_str().eq_ignore_ascii_case(origin) {
        return Err(format!("the sender {sender} is not on the origin {origin}"));
    }
    let mut tx = state.db.begin().await.map_err(|err| database(&err))?;
    let _swept = sqlx::query(SWEEP_SQL)
        .bind(REMEMBER_HOURS)
        .execute(&mut *tx)
        .await
        .map_err(|err| database(&err))?;
    let fresh = sqlx::query(CLAIM_SQL)
        .bind(origin)
        .bind(&content.message_id)
        .execute(&mut *tx)
        .await
        .map_err(|err| database(&err))?
        .rows_affected();
    if fresh == 0 {
        return Ok(());
    }
    let recipients = local_recipients(&state.config.matrix.server_name, content.messages);
    let header = Header {
        sender: sender.as_str(),
        event_type: &content.event_type,
    };
    let woken = to_device::store_for_users(&mut tx, &recipients, header)
        .await
        .map_err(|err| err.to_string())?;
    let bridged = appservice::e2ee::queue_to_device(&mut tx, state, &woken)
        .await
        .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| database(&err))?;
    to_device::wake(state, woken);
    appservice::e2ee::schedule_to_device(state, &bridged).await;
    Ok(())
}

impl EduHandler for DirectToDeviceHandler {
    fn handle_edu<'a>(
        &'a self,
        state: &'a AppState,
        origin: &'a str,
        content: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(deliver(state, origin, content))
    }
}
