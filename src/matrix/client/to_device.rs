//! Client API to-device messaging endpoints.
//!
//! `PUT /v3/sendToDevice/{eventType}/{txnId}` sends messages straight to
//! devices. A recipient on this server gets one row in each target device's
//! inbox (`*` is every device of the user) and its `/sync` waiters wake; a
//! recipient on another server is handed to
//! [`queue_remote_to_device`].
//! A repeated `txnId` from the same device changes nothing. The inbox, and
//! how `/sync` drains it, is in [`crate::matrix::e2ee::to_device`].

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::put,
};
use futures::future::BoxFuture;
use ruma::{OwnedServerName, OwnedUserId, ServerName};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::warn;
use uuid::Uuid;

use crate::{
    error::{AppError, AppResult},
    matrix::{
        appservice,
        auth::MatrixUser,
        e2ee::to_device::{
            self, DeviceContents, Header, Messages, RemoteMessages, queue_remote_to_device,
        },
        error::MatrixError,
        json::MatrixJson,
    },
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The to-device area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v3/sendToDevice/{eventType}/{txnId}", put(send_to_device))
}

/// The body of `PUT /sendToDevice`.
#[derive(Debug, Deserialize)]
struct SendBody {
    /// A user ID to the content for each of that user's devices.
    messages: Messages,
}

/// Where each recipient of a send is, by server.
#[derive(Debug, Default, PartialEq, Eq)]
struct Plan {
    /// The recipients on this server, with the content for their devices.
    local: Vec<(OwnedUserId, DeviceContents)>,
    /// The recipients elsewhere, grouped by their server.
    remote: BTreeMap<OwnedServerName, Messages>,
}

/// Sorts the recipients of `messages` into local and remote ones.
///
/// `local_server` is this server's name. A recipient that is not a valid
/// Matrix user ID is a 400 `M_INVALID_PARAM`.
fn split_recipients(local_server: &str, messages: Messages) -> Result<Plan, MatrixError> {
    let mut plan = Plan::default();
    for (user, contents) in messages {
        let user_id = OwnedUserId::try_from(user.as_str())
            .map_err(|_err| MatrixError::invalid_param(&format!("Invalid user ID '{user}'")))?;
        if user_id.server_name().as_str() == local_server {
            plan.local.push((user_id, contents));
        } else {
            let _previous = plan
                .remote
                .entry(user_id.server_name().to_owned())
                .or_default()
                .insert(user, contents);
        }
    }
    Ok(plan)
}

/// `PUT /v3/sendToDevice/{eventType}/{txnId}`.
async fn send_to_device(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((event_type, txn_id)): Path<(String, String)>,
    MatrixJson(body): MatrixJson<SendBody>,
) -> Result<Json<Value>, MatrixError> {
    let plan = split_recipients(&state.config.matrix.server_name, body.messages)?;
    let mut tx = state.db.begin().await.map_err(AppError::from)?;
    let fresh = to_device::claim_txn(&mut tx, caller.user.id, caller.device_key(), &txn_id).await?;
    if !fresh {
        return Ok(Json(json!({})));
    }
    let header = Header {
        sender: caller.user_id.as_str(),
        event_type: &event_type,
    };
    let woken = to_device::store_for_users(&mut tx, &plan.local, header).await?;
    let bridged = appservice::e2ee::queue_to_device(&mut tx, &state, &woken).await?;
    tx.commit().await.map_err(AppError::from)?;
    to_device::wake(&state, woken);
    appservice::e2ee::schedule_to_device(&state, &bridged).await;
    if state.config.matrix.federation.get() {
        let batch = Batch {
            sender: &caller.user_id,
            event_type: &event_type,
        };
        route_remote(&state, batch, plan.remote, queue_hook).await;
    }
    Ok(Json(json!({})))
}

/// The sender and event type shared by the messages of one send.
#[derive(Clone, Copy, Debug)]
struct Batch<'a> {
    /// The sending user.
    sender: &'a OwnedUserId,
    /// The event type.
    event_type: &'a str,
}

/// A hook that takes one server's messages.
type Hook =
    for<'a> fn(&'a AppState, &'a ServerName, &'a RemoteMessages) -> BoxFuture<'a, AppResult<()>>;

/// [`queue_remote_to_device`] as a [`Hook`].
fn queue_hook<'a>(
    state: &'a AppState,
    server: &'a ServerName,
    messages: &'a RemoteMessages,
) -> BoxFuture<'a, AppResult<()>> {
    Box::pin(queue_remote_to_device(state, server, messages))
}

/// Hands each server's messages to `hook`, one call per server.
///
/// A hook that fails costs a log line: the local part of the send is done,
/// and the other servers still get theirs.
async fn route_remote(
    state: &AppState,
    batch: Batch<'_>,
    remote: BTreeMap<OwnedServerName, Messages>,
    hook: Hook,
) {
    for (server, messages) in remote {
        let outgoing = RemoteMessages {
            sender: batch.sender.clone(),
            event_type: batch.event_type.to_owned(),
            message_id: Uuid::now_v7().to_string(),
            messages,
        };
        if let Err(err) = hook(state, &server, &outgoing).await {
            warn!(%err, %server, "could not queue to-device messages for federation");
        }
    }
}
