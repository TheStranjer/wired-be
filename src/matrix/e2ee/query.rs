//! `POST /keys/query`: the device keys of other users.
//!
//! [`query_keys`] answers for users of this server from `matrix_device_keys`
//! (adding each device's display name) and hands the users of other servers to
//! a [`RemoteKeys`], one call per server.
//!
//! Spec: client-server API, "Querying keys for users". Reference: Synapse
//! `E2eKeysHandler.query_devices`.

use std::collections::BTreeMap;

use ruma::{OwnedDeviceId, OwnedUserId, ServerName};
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::PgPool;

use super::{
    keys::db_error,
    remote::{DeviceFilter, KeysByDevice, RemoteKeys, failure_entry},
};
use crate::{matrix::error::MatrixError, models::matrix_account};

/// The devices of one account that have uploaded keys, with their display names.
const QUERY_DEVICE_KEYS_SQL: &str = "SELECT k.device_id, k.key_json, d.display_name
  FROM matrix_device_keys k
  JOIN matrix_devices d ON d.user_id = k.user_id AND d.device_id = k.device_id
 WHERE k.user_id = $1 AND (cardinality($2::text[]) = 0 OR k.device_id = ANY($2))
 ORDER BY k.device_id";

/// A stored device's keys, its device id and its display name.
type DeviceKeysRow = (String, Value, Option<String>);

/// Cross-signing keys by user, as `/keys/query` reports them.
///
/// The cross-signing tables do not exist yet, so [`cross_signing_keys`] leaves
/// every map empty; the ticket that adds them fills it in.
#[derive(Clone, Debug, Default, Serialize)]
pub struct CrossSigningKeys {
    /// Each user's master key.
    #[serde(rename = "master_keys")]
    pub master: BTreeMap<OwnedUserId, Value>,
    /// Each user's self-signing key.
    #[serde(rename = "self_signing_keys")]
    pub self_signing: BTreeMap<OwnedUserId, Value>,
    /// Each user's user-signing key; only the requester's own is ever shown.
    #[serde(rename = "user_signing_keys")]
    pub user_signing: BTreeMap<OwnedUserId, Value>,
}

/// The cross-signing keys of `users` for `/keys/query`.
///
/// This is the extension point for cross-signing: an empty answer until the
/// tables exist.
#[must_use]
pub const fn cross_signing_keys(_users: &DeviceFilter) -> CrossSigningKeys {
    CrossSigningKeys {
        master: BTreeMap::new(),
        self_signing: BTreeMap::new(),
        user_signing: BTreeMap::new(),
    }
}

/// The answer to `/keys/query`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct QueryAnswer {
    /// Servers that could not be asked, with why.
    pub failures: BTreeMap<String, Value>,
    /// Each queried user's devices and their keys.
    pub device_keys: KeysByDevice,
    /// The cross-signing keys, from [`cross_signing_keys`].
    #[serde(flatten)]
    pub cross_signing: CrossSigningKeys,
}

/// `keys` with `unsigned.device_display_name` set to `name`, when there is one.
fn with_display_name(mut keys: Value, name: Option<String>) -> Value {
    if let (Some(name), Some(object)) = (name, keys.as_object_mut()) {
        let unsigned = object
            .entry("unsigned")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(fields) = unsigned.as_object_mut() {
            let _previous = fields.insert("device_display_name".to_owned(), Value::String(name));
        }
    }
    keys
}

/// The keys of the devices of the local account `localpart`.
///
/// An empty `devices` means every device; devices that never uploaded keys,
/// and accounts that do not exist, are absent.
async fn local_device_keys(
    pool: &PgPool,
    localpart: &str,
    devices: &[OwnedDeviceId],
) -> Result<BTreeMap<OwnedDeviceId, Value>, MatrixError> {
    let Some(account) = matrix_account::get_by_localpart(pool, localpart).await? else {
        return Ok(BTreeMap::new());
    };
    let wanted: Vec<&str> = devices.iter().map(|device| device.as_str()).collect();
    let rows: Vec<DeviceKeysRow> = sqlx::query_as(QUERY_DEVICE_KEYS_SQL)
        .bind(account.user_id)
        .bind(&wanted)
        .fetch_all(pool)
        .await
        .map_err(db_error)?;
    Ok(rows
        .into_iter()
        .map(|(device, keys, name)| (OwnedDeviceId::from(device), with_display_name(keys, name)))
        .collect())
}

/// Asks each server in `remote_users` and files what comes back in `answer`.
async fn query_servers<R: RemoteKeys>(
    remote: &R,
    remote_users: BTreeMap<&ServerName, DeviceFilter>,
    answer: &mut QueryAnswer,
) {
    for (server, users) in remote_users {
        match remote.query_remote_keys(server, &users).await {
            Ok(found) => {
                for (user, devices) in found {
                    answer.device_keys.entry(user).or_default().extend(devices);
                }
            }
            Err(err) => {
                let _previous = answer
                    .failures
                    .insert(server.as_str().to_owned(), failure_entry(&err));
            }
        }
    }
}

/// Answers `/keys/query` for `wanted`.
///
/// Users of `server_name` are read from the database; every other server's
/// users go to `remote` in one call. A requested local user who is unknown or
/// has no keys appears with no devices.
///
/// # Errors
///
/// A database failure arrives as a 500 `M_UNKNOWN`; a failing `remote` is not
/// an error but an entry under `failures`.
pub async fn query_keys<R: RemoteKeys>(
    pool: &PgPool,
    server_name: &str,
    remote: &R,
    wanted: &DeviceFilter,
) -> Result<QueryAnswer, MatrixError> {
    let mut answer = QueryAnswer::default();
    let mut remote_users: BTreeMap<&ServerName, DeviceFilter> = BTreeMap::new();
    for (user, devices) in wanted {
        if user.server_name().as_str() == server_name {
            let found = local_device_keys(pool, user.localpart(), devices).await?;
            let _previous = answer.device_keys.insert(user.clone(), found);
        } else {
            let _previous = remote_users
                .entry(user.server_name())
                .or_default()
                .insert(user.clone(), devices.clone());
        }
    }
    query_servers(remote, remote_users, &mut answer).await;
    answer.cross_signing = cross_signing_keys(wanted);
    Ok(answer)
}
