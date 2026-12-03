//! `GET /user/devices/{userId}` over federation: a local user's devices and signing keys.
//!
//! [`user_devices`] lists the devices of a local account that have uploaded
//! keys, with the device-list `stream_id` other servers use to order
//! `m.device_list_update` EDUs against this answer, and the user's master and
//! self-signing keys. The user-signing key is never part of it. Signatures
//! stored for the keys are merged in, as `/keys/query` does.
//!
//! Spec: server-server API, "Get all devices for a user". Reference: Synapse
//! `DeviceHandler.on_federation_query_user_devices`.

use ruma::{OwnedUserId, UserId};
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::PgPool;

use super::{
    cross_signing::read::{SignatureIndex, cross_signing_keys},
    keys::db_error,
};
use crate::{matrix::error::MatrixError, models::matrix_account};

/// [`user_devices`]: the user's latest device-list change, or 0 when there is none.
const LATEST_STREAM_ID_SQL: &str = "SELECT COALESCE(MAX(stream_id), 0)::bigint
  FROM matrix_device_list_stream WHERE user_id = $1";

/// [`user_devices`]: the devices of an account that have keys, with their display names.
const DEVICES_WITH_KEYS_SQL: &str = "SELECT k.device_id, k.key_json, d.display_name
  FROM matrix_device_keys k
  JOIN matrix_devices d ON d.user_id = k.user_id AND d.device_id = k.device_id
 WHERE k.user_id = $1
 ORDER BY k.device_id";

/// A stored device's id, keys and display name.
type DeviceRow = (String, Value, Option<String>);

/// The answer to `GET /user/devices/{userId}`.
#[derive(Clone, Debug, Serialize)]
pub struct UserDevices {
    /// The user the devices belong to.
    pub user_id: OwnedUserId,
    /// The id of the user's latest device-list change.
    pub stream_id: i64,
    /// The devices that have keys, as `{device_id, keys, device_display_name?}`.
    pub devices: Vec<Value>,
    /// The user's master key, if they have one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub master_key: Option<Value>,
    /// The user's self-signing key, if they have one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_signing_key: Option<Value>,
}

/// The entry of `devices` for one device.
fn device_entry(device_id: String, keys: Value, display_name: Option<String>) -> Value {
    let mut entry = Map::new();
    let _id = entry.insert("device_id".to_owned(), Value::String(device_id));
    let _keys = entry.insert("keys".to_owned(), keys);
    if let Some(name) = display_name {
        let _name = entry.insert("device_display_name".to_owned(), Value::String(name));
    }
    Value::Object(entry)
}

/// The devices and signing keys of the local user `user`.
///
/// `None` when there is no such active account. Only devices that uploaded keys are listed. The caller has checked that
/// `user` belongs to this server.
///
/// # Errors
///
/// A database failure arrives as a 500 `M_UNKNOWN`.
pub async fn user_devices(
    pool: &PgPool,
    user: &UserId,
) -> Result<Option<UserDevices>, MatrixError> {
    let Some(account) = matrix_account::get_by_localpart(pool, user.localpart()).await? else {
        return Ok(None);
    };
    if account.deactivated_at.is_some() {
        return Ok(None);
    }
    // The id first: a change in between leaves the list newer than its id, so
    // its update is not taken as already applied.
    let stream_id: i64 = sqlx::query_scalar(LATEST_STREAM_ID_SQL)
        .bind(user.as_str())
        .fetch_one(pool)
        .await
        .map_err(db_error)?;
    let rows: Vec<DeviceRow> = sqlx::query_as(DEVICES_WITH_KEYS_SQL)
        .bind(account.user_id)
        .fetch_all(pool)
        .await
        .map_err(db_error)?;
    let users = [user.to_string()];
    let signatures = SignatureIndex::load(pool, &users, "").await?;
    let mut signing = cross_signing_keys(pool, &users, "", &signatures).await?;
    let devices = rows
        .into_iter()
        .map(|(device_id, mut keys, name)| {
            signatures.merge_into(user.as_str(), &device_id, &mut keys);
            device_entry(device_id, keys, name)
        })
        .collect();
    Ok(Some(UserDevices {
        user_id: user.to_owned(),
        stream_id,
        devices,
        master_key: signing.master.remove(user),
        self_signing_key: signing.self_signing.remove(user),
    }))
}
