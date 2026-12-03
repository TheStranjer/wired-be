//! The keys of users on other servers: queries, claims and a cached device list.
//!
//! [`FederatedKeys`] is the [`RemoteKeys`] the `/keys/query` and `/keys/claim`
//! routes use for users of other servers.
//!
//! * A query is answered from the cache for a user we *track* (they share a
//!   joined room with a local user) whose cached copy is not stale. Every
//!   other user is fetched with `POST /user/keys/query` from their server,
//!   one request per server, with a 10 second timeout; what comes back for a
//!   tracked user is cached. A server that cannot be asked is a `failures`
//!   entry of the client's answer.
//! * A claim is `POST /user/keys/claim`, one request per server, and is never
//!   cached: a one-time key is handed out once.
//! * [`resync_user_devices`] replaces a user's cached device list by their
//!   server's, and [`apply_device_list_update`] applies an
//!   `m.device_list_update` EDU in place when it follows the last one
//!   applied, and resyncs when one was missed.
//! * Local users are told a remote user's device list changed only when the
//!   cached devices or keys do.
//!
//! Spec: server-server API, "Device Management" and "End-to-End Encryption".
//! Reference: Synapse `DeviceListUpdater` and `E2eKeysHandler`.

pub mod resync;
pub mod wire;

#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, time::Duration};

use ruma::{OwnedDeviceId, OwnedUserId, ServerName};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use tracing::warn;

use self::wire::UserKeys;
use super::{
    device_list::mark_device_list_changed,
    keys::db_error,
    query::with_display_name,
    remote::{ClaimRequest, DeviceFilter, KeysByDevice, RemoteKeys, RemoteQueryAnswer},
};
use crate::{
    matrix::{
        error::MatrixError,
        federation::client::{CallOptions, FederationError},
    },
    models::matrix_remote_device::{self, Snapshot},
    state::AppState,
};

pub use self::resync::{
    DeviceListUpdate, UpdateOutcome, apply_device_list_update, resync_user_devices,
};

/// The path of the federation API's `v1` endpoints.
const V1: &str = "/_matrix/federation/v1";
/// How long a key query or claim to another server may take.
const KEYS_TIMEOUT: Duration = Duration::from_secs(10);

/// [`RemoteKeys`] over federation and the device-list cache.
#[derive(Clone, Copy, Debug)]
pub struct FederatedKeys<'a> {
    /// Holds the database, the federation client and the configuration.
    state: &'a AppState,
}

impl<'a> FederatedKeys<'a> {
    /// The hook for requests handled with `state`.
    ///
    /// Without a running Matrix homeserver in `state` it finds nothing.
    #[must_use]
    pub const fn new(state: &'a AppState) -> Self {
        Self { state }
    }
}

impl RemoteKeys for FederatedKeys<'_> {
    async fn query_remote_keys(
        &self,
        server: &ServerName,
        users: &DeviceFilter,
    ) -> Result<RemoteQueryAnswer, MatrixError> {
        query_server(self.state, server, users).await
    }

    async fn claim_remote_keys(
        &self,
        server: &ServerName,
        request: &ClaimRequest,
    ) -> Result<KeysByDevice, MatrixError> {
        claim_server(self.state, server, request).await
    }
}

/// The error for a request to `server` that failed with `err`.
#[must_use]
pub fn contact_failed(server: &str, err: &FederationError) -> MatrixError {
    MatrixError::unknown(&format!("Failed to contact {server}: {err}"))
}

/// The options of a key query or claim: the default limits, in 10 seconds.
fn keys_options() -> CallOptions {
    CallOptions::default().with_timeout(KEYS_TIMEOUT)
}

/// Adds what `from` holds to `into`.
fn absorb(into: &mut RemoteQueryAnswer, from: RemoteQueryAnswer) {
    for (user, devices) in from.devices {
        into.devices.entry(user).or_default().extend(devices);
    }
    into.master.extend(from.master);
    into.self_signing.extend(from.self_signing);
}

/// What `keys` says of `user`, limited to the devices in `wanted` (all when empty).
fn answer_for(user: &OwnedUserId, keys: UserKeys, wanted: &[OwnedDeviceId]) -> RemoteQueryAnswer {
    let devices = keys
        .devices
        .into_iter()
        .filter(|device| {
            wanted.is_empty()
                || wanted
                    .iter()
                    .any(|asked| asked.as_str() == device.device_id)
        })
        .map(|device| {
            (
                OwnedDeviceId::from(device.device_id),
                with_display_name(device.keys, device.display_name),
            )
        })
        .collect();
    let mut answer = RemoteQueryAnswer::default();
    let _devices_slot = answer.devices.insert(user.clone(), devices);
    if let Some(master) = keys.master {
        let _master_slot = answer.master.insert(user.clone(), master);
    }
    if let Some(self_signing) = keys.self_signing {
        let _self_signing_slot = answer.self_signing.insert(user.clone(), self_signing);
    }
    answer
}

/// The cached keys of `user`, or `None` when there is no copy or it is stale.
async fn cached_keys(pool: &PgPool, user: &OwnedUserId) -> Result<Option<UserKeys>, MatrixError> {
    let fresh = matrix_remote_device::stream_row(pool, user.as_str())
        .await?
        .is_some_and(|row| !row.stale);
    if !fresh {
        return Ok(None);
    }
    let mut conn = pool.acquire().await.map_err(db_error)?;
    Ok(Some(held_keys(&mut conn, user.as_str()).await?))
}

/// Everything cached for `user_id`, stale or not; empty when nothing is.
async fn held_keys(conn: &mut PgConnection, user_id: &str) -> Result<UserKeys, MatrixError> {
    let mut keys = UserKeys {
        devices: matrix_remote_device::devices(&mut *conn, user_id).await?,
        ..UserKeys::default()
    };
    for (key_type, key) in matrix_remote_device::cross_signing_keys(conn, user_id).await? {
        match key_type.as_str() {
            "master" => keys.master = Some(key),
            "self_signing" => keys.self_signing = Some(key),
            _ => {}
        }
    }
    Ok(keys)
}

/// Caches `keys` as the whole copy of `user`, which carries no stream id.
///
/// Says whether a copy that held keys now holds different ones.
async fn store_snapshot(
    pool: &PgPool,
    user: &OwnedUserId,
    keys: &UserKeys,
) -> Result<bool, MatrixError> {
    let mut tx = pool.begin().await.map_err(db_error)?;
    let _locked = matrix_remote_device::stream_row_for_update(&mut tx, user.as_str()).await?;
    let before = held_keys(&mut tx, user.as_str()).await?;
    matrix_remote_device::replace(
        &mut tx,
        user.as_str(),
        &Snapshot {
            stream_id: None,
            devices: &keys.devices,
            master: keys.master.as_ref(),
            self_signing: keys.self_signing.as_ref(),
        },
    )
    .await?;
    let after = held_keys(&mut tx, user.as_str()).await?;
    tx.commit().await.map_err(db_error)?;
    Ok(before != UserKeys::default() && before != after)
}

/// Caches the `keys` a query fetched for `user`; a failure costs a log line.
///
/// When they differ from an older copy, local users may have been served
/// that one, and a later resync would find nothing new: they are told now.
async fn cache_fetched(state: &AppState, user: &OwnedUserId, keys: &UserKeys) {
    match store_snapshot(&state.db, user, keys).await {
        Ok(false) => {}
        Ok(true) => {
            if let Err(err) = mark_device_list_changed(state, user.as_str()).await {
                warn!(%err, %user, "recording a device list change failed");
            }
        }
        Err(err) => warn!(%err, %user, "caching the devices of a remote user failed"),
    }
}

/// Asks `server` for the keys of `asked`.
///
/// What comes back for a user in `tracked` is cached.
async fn fetch_from(
    state: &AppState,
    server: &ServerName,
    asked: &DeviceFilter,
    tracked: &BTreeSet<String>,
) -> Result<RemoteQueryAnswer, MatrixError> {
    let Some(matrix) = state.matrix.as_ref() else {
        return Ok(RemoteQueryAnswer::default());
    };
    let body = json!({ "device_keys": asked });
    let response = matrix
        .federation
        .post_json_with(
            server.as_str(),
            &format!("{V1}/user/keys/query"),
            &body,
            &keys_options(),
        )
        .await
        .map_err(|err| contact_failed(server.as_str(), &err))?;
    let mut answer = RemoteQueryAnswer::default();
    for user in asked.keys() {
        let keys = wire::from_query(user, &response);
        if tracked.contains(user.as_str()) {
            cache_fetched(state, user, &keys).await;
        }
        absorb(&mut answer, answer_for(user, keys, &[]));
    }
    Ok(answer)
}

/// Keeps in `answer` only the devices `users` wants of each user.
fn limit_devices(answer: &mut RemoteQueryAnswer, users: &DeviceFilter) {
    for (user, devices) in &mut answer.devices {
        if let Some(wanted) = users.get(user).filter(|wanted| !wanted.is_empty()) {
            devices.retain(|device, _keys| wanted.contains(device));
        }
    }
}

/// Answers a query of `users` of `server`: from the cache, else from the server.
async fn query_server(
    state: &AppState,
    server: &ServerName,
    users: &DeviceFilter,
) -> Result<RemoteQueryAnswer, MatrixError> {
    if state.matrix.is_none() {
        return Ok(RemoteQueryAnswer::default());
    }
    let suffix = format!(":{}", state.config.matrix.server_name);
    let names: Vec<String> = users.keys().map(ToString::to_string).collect();
    let tracked: BTreeSet<String> = matrix_remote_device::tracked_among(&state.db, &names, &suffix)
        .await?
        .into_iter()
        .collect();
    let mut answer = RemoteQueryAnswer::default();
    let mut asked = DeviceFilter::new();
    for (user, wanted) in users {
        if tracked.contains(user.as_str()) {
            if let Some(keys) = cached_keys(&state.db, user).await? {
                absorb(&mut answer, answer_for(user, keys, wanted));
                continue;
            }
            let _previous = asked.insert(user.clone(), Vec::new());
        } else {
            let _previous = asked.insert(user.clone(), wanted.clone());
        }
    }
    if !asked.is_empty() {
        let mut fetched = fetch_from(state, server, &asked, &tracked).await?;
        limit_devices(&mut fetched, users);
        absorb(&mut answer, fetched);
    }
    Ok(answer)
}

/// Claims the one-time keys of `request` from `server`.
async fn claim_server(
    state: &AppState,
    server: &ServerName,
    request: &ClaimRequest,
) -> Result<KeysByDevice, MatrixError> {
    let Some(matrix) = state.matrix.as_ref() else {
        return Ok(KeysByDevice::new());
    };
    let body = json!({ "one_time_keys": request });
    let response = matrix
        .federation
        .post_json_with(
            server.as_str(),
            &format!("{V1}/user/keys/claim"),
            &body,
            &keys_options(),
        )
        .await
        .map_err(|err| contact_failed(server.as_str(), &err))?;
    Ok(wire::claimed_keys(request, &response))
}
