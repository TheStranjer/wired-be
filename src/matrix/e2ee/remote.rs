//! Hooks for the keys of users on other servers.
//!
//! `/keys/query` and `/keys/claim` answer for their own users from the
//! database and hand every other server's users to a [`RemoteKeys`]. The
//! routes use [`FederatedKeys`](super::remote_devices::FederatedKeys), which
//! asks the other servers; [`NoRemoteKeys`] finds nothing and never fails.

use std::{collections::BTreeMap, future::Future};

use ruma::{OwnedDeviceId, OwnedUserId, ServerName};
use serde_json::Value;

use crate::matrix::error::MatrixError;

/// The users to query and the devices wanted of each; an empty list means all.
pub type DeviceFilter = BTreeMap<OwnedUserId, Vec<OwnedDeviceId>>;

/// The keys to claim: per user and device, the algorithm wanted.
pub type ClaimRequest = BTreeMap<OwnedUserId, BTreeMap<OwnedDeviceId, String>>;

/// Per user and device, a JSON value: device keys, or a claimed key.
pub type KeysByDevice = BTreeMap<OwnedUserId, BTreeMap<OwnedDeviceId, Value>>;

/// Per user, one JSON value: a cross-signing key.
pub type KeysByUser = BTreeMap<OwnedUserId, Value>;

/// What a server knows of the keys of some of its users.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteQueryAnswer {
    /// Each user's devices and their keys.
    pub devices: KeysByDevice,
    /// Each user's master key.
    pub master: KeysByUser,
    /// Each user's self-signing key.
    pub self_signing: KeysByUser,
}

impl From<KeysByDevice> for RemoteQueryAnswer {
    fn from(devices: KeysByDevice) -> Self {
        Self {
            devices,
            ..Self::default()
        }
    }
}

/// Where the keys of users on other servers come from.
pub trait RemoteKeys: Sync {
    /// Asks `server` for the device and cross-signing keys of `users`.
    ///
    /// An error is reported to the client under `failures` for that server.
    fn query_remote_keys(
        &self,
        server: &ServerName,
        users: &DeviceFilter,
    ) -> impl Future<Output = Result<RemoteQueryAnswer, MatrixError>> + Send;

    /// Asks `server` to hand out the one-time keys in `request`.
    ///
    /// An error is reported to the client under `failures` for that server.
    fn claim_remote_keys(
        &self,
        server: &ServerName,
        request: &ClaimRequest,
    ) -> impl Future<Output = Result<KeysByDevice, MatrixError>> + Send;
}

/// A hook that asks nobody: remote users have no keys and nothing fails.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoRemoteKeys;

impl RemoteKeys for NoRemoteKeys {
    fn query_remote_keys(
        &self,
        _server: &ServerName,
        _users: &DeviceFilter,
    ) -> impl Future<Output = Result<RemoteQueryAnswer, MatrixError>> + Send {
        std::future::ready(Ok(RemoteQueryAnswer::default()))
    }

    fn claim_remote_keys(
        &self,
        _server: &ServerName,
        _request: &ClaimRequest,
    ) -> impl Future<Output = Result<KeysByDevice, MatrixError>> + Send {
        std::future::ready(Ok(BTreeMap::new()))
    }
}

/// The `failures` entry for a server whose hook failed.
#[must_use]
pub fn failure_entry(err: &MatrixError) -> Value {
    serde_json::json!({ "errcode": err.errcode(), "error": err.error })
}
