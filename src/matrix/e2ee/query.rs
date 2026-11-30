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
    cross_signing::read::{CrossSigningKeys, SignatureIndex, cross_signing_keys},
    keys::db_error,
    remote::{DeviceFilter, KeysByDevice, RemoteKeys, RemoteQueryAnswer, failure_entry},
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

/// The answer to `/keys/query`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct QueryAnswer {
    /// Servers that could not be asked, with why.
    pub failures: BTreeMap<String, Value>,
    /// Each queried user's devices and their keys.
    pub device_keys: KeysByDevice,
    /// The cross-signing keys, from [`cross_signing_keys`].
    ///
    /// Only local users have any; the signatures stored for them are merged in.
    #[serde(flatten)]
    pub cross_signing: CrossSigningKeys,
}

/// `keys` with `unsigned.device_display_name` set to `name`, when there is one.
pub(super) fn with_display_name(mut keys: Value, name: Option<String>) -> Value {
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

/// Adds the stored signatures over `user`'s cross-signing `key` to it.
fn merge_key_signatures(signatures: &SignatureIndex, user: &OwnedUserId, key: &mut Value) {
    let id = key
        .get("keys")
        .and_then(Value::as_object)
        .and_then(|keys| keys.keys().next())
        .and_then(|id| id.strip_prefix("ed25519:"))
        .map(str::to_owned);
    if let Some(id) = id {
        signatures.merge_into(user.as_str(), &id, key);
    }
}

/// Files what a remote server answered in `answer`, with the stored signatures merged in.
fn file_remote_answer(
    answer: &mut QueryAnswer,
    signatures: &SignatureIndex,
    found: RemoteQueryAnswer,
) {
    for (user, mut devices) in found.devices {
        signatures.merge_devices(user.as_str(), &mut devices);
        answer.device_keys.entry(user).or_default().extend(devices);
    }
    for (user, mut key) in found.master {
        merge_key_signatures(signatures, &user, &mut key);
        let _previous = answer.cross_signing.master.insert(user, key);
    }
    for (user, mut key) in found.self_signing {
        merge_key_signatures(signatures, &user, &mut key);
        let _previous = answer.cross_signing.self_signing.insert(user, key);
    }
}

/// Asks each server in `remote_users` and files what comes back in `answer`.
async fn query_servers<R: RemoteKeys>(
    remote: &R,
    remote_users: BTreeMap<&ServerName, DeviceFilter>,
    signatures: &SignatureIndex,
    answer: &mut QueryAnswer,
) {
    for (server, users) in remote_users {
        match remote.query_remote_keys(server, &users).await {
            Ok(found) => file_remote_answer(answer, signatures, found),
            Err(err) => {
                let _previous = answer
                    .failures
                    .insert(server.as_str().to_owned(), failure_entry(&err));
            }
        }
    }
}

/// Answers `/keys/query` for `wanted`, asked by the user `viewer`.
///
/// Users of `server_name` are read from the database; every other server's
/// users go to `remote` in one call. A requested local user who is unknown or
/// has no keys appears with no devices. The stored signatures are merged into
/// the keys, and a user-signing key is shown to `viewer` only if it is theirs.
///
/// # Errors
///
/// A database failure arrives as a 500 `M_UNKNOWN`; a failing `remote` is not
/// an error but an entry under `failures`.
pub async fn query_keys<R: RemoteKeys>(
    pool: &PgPool,
    server_name: &str,
    viewer: &str,
    remote: &R,
    wanted: &DeviceFilter,
) -> Result<QueryAnswer, MatrixError> {
    let mut answer = QueryAnswer::default();
    let mut remote_users: BTreeMap<&ServerName, DeviceFilter> = BTreeMap::new();
    let local: Vec<String> = wanted
        .keys()
        .filter(|user| user.server_name().as_str() == server_name)
        .map(ToString::to_string)
        .collect();
    let everyone: Vec<String> = wanted.keys().map(ToString::to_string).collect();
    let signatures = SignatureIndex::load(pool, &everyone, viewer).await?;
    for (user, devices) in wanted {
        if user.server_name().as_str() == server_name {
            let mut found = local_device_keys(pool, user.localpart(), devices).await?;
            signatures.merge_devices(user.as_str(), &mut found);
            let _previous = answer.device_keys.insert(user.clone(), found);
        } else {
            let _previous = remote_users
                .entry(user.server_name())
                .or_default()
                .insert(user.clone(), devices.clone());
        }
    }
    answer.cross_signing = cross_signing_keys(pool, &local, viewer, &signatures).await?;
    query_servers(remote, remote_users, &signatures, &mut answer).await;
    Ok(answer)
}
