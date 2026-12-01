//! `POST /keys/claim`: one one-time key per device, to start an Olm session.
//!
//! [`claim_keys`] takes a key from each local device's pool, falling back to
//! the device's fallback key when the pool is empty, and hands the users of
//! other servers to a [`RemoteKeys`].
//!
//! Spec: client-server API, "Claiming one-time keys". Reference: Synapse
//! `E2eKeysHandler.claim_one_time_keys`.

use std::collections::BTreeMap;

use ruma::{OwnedDeviceId, ServerName};
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    keys::db_error,
    remote::{ClaimRequest, KeysByDevice, RemoteKeys, failure_entry},
};
use crate::{matrix::error::MatrixError, models::matrix_account};

/// Deletes the oldest-uploaded unclaimed one-time key of the algorithm and returns it.
///
/// `FOR UPDATE SKIP LOCKED` makes a concurrent claim take another key, or none.
const CLAIM_ONE_TIME_KEY_SQL: &str = "DELETE FROM matrix_one_time_keys
 WHERE (user_id, device_id, algorithm, key_id) = (
        SELECT user_id, device_id, algorithm, key_id FROM matrix_one_time_keys
         WHERE user_id = $1 AND device_id = $2 AND algorithm = $3
         ORDER BY upload_seq LIMIT 1
           FOR UPDATE SKIP LOCKED)
RETURNING key_id, key_json";

/// Marks the algorithm's fallback key used and returns it.
const CLAIM_FALLBACK_KEY_SQL: &str = "UPDATE matrix_fallback_keys SET used = true
 WHERE user_id = $1 AND device_id = $2 AND algorithm = $3
RETURNING key_id, key_json";

/// A claimed key: its id within the algorithm and its content.
type ClaimedKey = (String, Value);

/// The answer to `/keys/claim`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ClaimAnswer {
    /// Servers that could not be asked, with why.
    pub failures: BTreeMap<String, Value>,
    /// Per user and device, the claimed key as `{"algorithm:key_id": key}`.
    pub one_time_keys: KeysByDevice,
}

/// Claims one key of `algorithm` from the device: its pool first, then its fallback.
///
/// Both steps run in one transaction, so a key is handed out at most once.
async fn claim_one(
    pool: &PgPool,
    user: Uuid,
    device: &OwnedDeviceId,
    algorithm: &str,
) -> Result<Option<ClaimedKey>, MatrixError> {
    let mut tx = pool.begin().await.map_err(db_error)?;
    let pooled: Option<ClaimedKey> = sqlx::query_as(CLAIM_ONE_TIME_KEY_SQL)
        .bind(user)
        .bind(device.as_str())
        .bind(algorithm)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?;
    let claimed = if pooled.is_some() {
        pooled
    } else {
        sqlx::query_as(CLAIM_FALLBACK_KEY_SQL)
            .bind(user)
            .bind(device.as_str())
            .bind(algorithm)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
    };
    tx.commit().await.map_err(db_error)?;
    Ok(claimed)
}

/// Claims the keys wanted of the local user `localpart`, by device.
async fn claim_local(
    pool: &PgPool,
    localpart: &str,
    devices: &BTreeMap<OwnedDeviceId, String>,
) -> Result<BTreeMap<OwnedDeviceId, Value>, MatrixError> {
    let mut claimed = BTreeMap::new();
    let Some(account) = matrix_account::get_by_localpart(pool, localpart).await? else {
        return Ok(claimed);
    };
    for (device, algorithm) in devices {
        if let Some((key_id, key)) = claim_one(pool, account.user_id, device, algorithm).await? {
            let mut entry = Map::new();
            let _key_slot = entry.insert(format!("{algorithm}:{key_id}"), key);
            let _device_slot = claimed.insert(device.clone(), Value::Object(entry));
        }
    }
    Ok(claimed)
}

/// Asks each server in `remote_users` and files what comes back in `answer`.
async fn claim_from_servers<R: RemoteKeys>(
    remote: &R,
    remote_users: BTreeMap<&ServerName, ClaimRequest>,
    answer: &mut ClaimAnswer,
) {
    for (server, request) in remote_users {
        match remote.claim_remote_keys(server, &request).await {
            Ok(found) => {
                for (user, devices) in found {
                    answer
                        .one_time_keys
                        .entry(user)
                        .or_default()
                        .extend(devices);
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

/// Answers `/keys/claim` for `wanted`.
///
/// Users of `server_name` are served from the database: one key per device,
/// taken from its pool or, when that is empty, its fallback key (marked used).
/// Every other server's users go to `remote` in one call. A device with
/// nothing to claim is absent from the answer.
///
/// # Errors
///
/// A database failure arrives as a 500 `M_UNKNOWN`; a failing `remote` is not
/// an error but an entry under `failures`.
pub async fn claim_keys<R: RemoteKeys>(
    pool: &PgPool,
    server_name: &str,
    remote: &R,
    wanted: &ClaimRequest,
) -> Result<ClaimAnswer, MatrixError> {
    let mut answer = ClaimAnswer::default();
    let mut remote_users: BTreeMap<&ServerName, ClaimRequest> = BTreeMap::new();
    for (user, devices) in wanted {
        if user.server_name().as_str() == server_name {
            let claimed = claim_local(pool, user.localpart(), devices).await?;
            if !claimed.is_empty() {
                let _previous = answer.one_time_keys.insert(user.clone(), claimed);
            }
        } else {
            let _previous = remote_users
                .entry(user.server_name())
                .or_default()
                .insert(user.clone(), devices.clone());
        }
    }
    claim_from_servers(remote, remote_users, &mut answer).await;
    Ok(answer)
}
