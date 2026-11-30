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
use ruma::{OwnedServerName, OwnedUserId, ServerName};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser,
        e2ee::to_device::{
            self, DeviceContents, Header, Messages, RemoteMessages, queue_remote_to_device,
        },
        error::MatrixError,
        json::MatrixJson,
        sync::notifier::Wakeup,
    },
    models::matrix_account,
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
    let fresh =
        to_device::claim_txn(&mut tx, caller.user.id, caller.device_id.as_str(), &txn_id).await?;
    if !fresh {
        return Ok(Json(json!({})));
    }
    let header = Header {
        sender: caller.user_id.as_str(),
        event_type: &event_type,
    };
    let woken = store_local(&mut tx, &plan.local, header).await?;
    tx.commit().await.map_err(AppError::from)?;
    wake(&state, woken);
    if state.config.matrix.federation.get() {
        route_remote(
            &caller.user_id,
            &event_type,
            plan.remote,
            queue_remote_to_device,
        );
    }
    Ok(Json(json!({})))
}

/// Writes the inboxes of the local recipients, returning those that got a message.
///
/// A user this server does not know is skipped, as is a device a user lacks.
async fn store_local(
    conn: &mut PgConnection,
    local: &[(OwnedUserId, DeviceContents)],
    header: Header<'_>,
) -> Result<Vec<String>, MatrixError> {
    let mut woken = Vec::new();
    for (user_id, contents) in local {
        let Some(account) =
            matrix_account::get_by_localpart(&mut *conn, user_id.localpart()).await?
        else {
            continue;
        };
        if to_device::store(conn, account.user_id, header, contents).await? > 0 {
            woken.push(user_id.to_string());
        }
    }
    Ok(woken)
}

/// Wakes the `/sync` waiters of `users`, if Matrix is running.
fn wake(state: &AppState, users: Vec<String>) {
    if users.is_empty() {
        return;
    }
    if let Some(matrix) = &state.matrix {
        matrix.notifier.notify(Wakeup {
            users,
            rooms: Vec::new(),
        });
    }
}

/// Hands each server's messages to `hook`, one call per server.
fn route_remote(
    sender: &OwnedUserId,
    event_type: &str,
    remote: BTreeMap<OwnedServerName, Messages>,
    hook: fn(&ServerName, &RemoteMessages),
) {
    for (server, messages) in remote {
        hook(
            &server,
            &RemoteMessages {
                sender: sender.clone(),
                event_type: event_type.to_owned(),
                message_id: Uuid::now_v7().to_string(),
                messages,
            },
        );
    }
}
