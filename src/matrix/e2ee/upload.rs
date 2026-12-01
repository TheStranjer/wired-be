//! `POST /keys/upload`: a device publishes its encryption keys.
//!
//! [`upload_keys`] validates the body, writes the device keys, one-time keys
//! and fallback keys in one transaction, and answers with the device's
//! remaining one-time key counts. Nothing is stored when any part is refused.
//!
//! Spec: client-server API, "Uploading keys". Reference: Synapse
//! `E2eKeysHandler.upload_keys_for_user`.

use std::collections::BTreeMap;

use ruma::{DeviceId, UserId};
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    device_list::{notify_device_list_change, record_device_update},
    keys::{
        DeviceKeysChange, db_error, one_time_key_counts, replace_fallback_key, store_device_keys,
        store_one_time_key,
    },
};
use crate::{matrix::error::MatrixError, state::AppState};

/// The JSON body of `POST /keys/upload`; every part is optional.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct UploadBody {
    /// The device's identity keys, signed by the device itself.
    #[serde(default, rename = "device_keys")]
    pub device: Option<Value>,
    /// New one-time keys, by `algorithm:key_id`.
    #[serde(default, rename = "one_time_keys")]
    pub one_time: BTreeMap<String, Value>,
    /// New fallback keys, by `algorithm:key_id`.
    #[serde(default, rename = "fallback_keys")]
    pub fallback: BTreeMap<String, Value>,
}

/// Stores the device keys of `body`, if it carries any, and says what changed.
async fn store_uploaded_device_keys(
    conn: &mut PgConnection,
    uploader: &Uploader<'_>,
    body: &UploadBody,
) -> Result<Option<DeviceKeysChange>, MatrixError> {
    let Some(keys) = &body.device else {
        return Ok(None);
    };
    store_device_keys(conn, uploader.user, uploader.device_id.as_str(), keys)
        .await
        .map(Some)
}

/// The device that uploads.
#[derive(Clone, Copy, Debug)]
pub struct Uploader<'a> {
    /// The account's row id.
    pub user: Uuid,
    /// The account's Matrix user ID.
    pub user_id: &'a UserId,
    /// The uploading device.
    pub device_id: &'a DeviceId,
}

/// A key as stored: its `(algorithm, key_id)` and its content.
type ParsedKey<'a> = ((&'a str, &'a str), &'a Value);

/// Splits each `algorithm:key_id` of `keys`, refusing an id without both parts.
fn parse_key_ids(keys: &BTreeMap<String, Value>) -> Result<Vec<ParsedKey<'_>>, MatrixError> {
    keys.iter()
        .map(|(full_id, key)| {
            full_id
                .split_once(':')
                .filter(|(algorithm, key_id)| !algorithm.is_empty() && !key_id.is_empty())
                .map(|ids| (ids, key))
                .ok_or_else(|| {
                    MatrixError::invalid_param(&format!(
                        "Key id {full_id} is not of the form algorithm:key_id"
                    ))
                })
        })
        .collect()
}

/// The string field `name` of the object `keys`, if it has one.
fn str_field<'a>(keys: &'a Value, name: &str) -> Option<&'a str> {
    keys.get(name).and_then(Value::as_str)
}

/// Checks that `keys` is an object naming the uploader as its owner.
fn check_device_keys(keys: &Value, uploader: &Uploader<'_>) -> Result<(), MatrixError> {
    if !keys.is_object() {
        return Err(MatrixError::invalid_param("device_keys must be an object"));
    }
    if str_field(keys, "user_id") != Some(uploader.user_id.as_str()) {
        return Err(MatrixError::invalid_param(
            "device_keys.user_id does not match the requesting user",
        ));
    }
    if str_field(keys, "device_id") != Some(uploader.device_id.as_str()) {
        return Err(MatrixError::invalid_param(
            "device_keys.device_id does not match the requesting device",
        ));
    }
    Ok(())
}

/// Stores what `body` carries for `uploader` and returns its one-time key counts.
///
/// A change to the device keys records a device-list change in the same
/// transaction, and wakes the account and its roommates once it is committed.
///
/// # Errors
///
/// Device keys naming another user or device, or a key id that is not
/// `algorithm:key_id`, are 400 `M_INVALID_PARAM`; a one-time key id already
/// stored with other content is 400 `M_INVALID_PARAM`; a database failure is a 500.
pub async fn upload_keys(
    state: &AppState,
    uploader: &Uploader<'_>,
    body: &UploadBody,
) -> Result<BTreeMap<String, i64>, MatrixError> {
    if let Some(keys) = &body.device {
        check_device_keys(keys, uploader)?;
    }
    let one_time = parse_key_ids(&body.one_time)?;
    let fallback = parse_key_ids(&body.fallback)?;
    let (user, device) = (uploader.user, uploader.device_id.as_str());

    let mut tx = state.db.begin().await.map_err(db_error)?;
    let change = store_uploaded_device_keys(&mut tx, uploader, body).await?;
    let changed = change.is_some_and(DeviceKeysChange::changed);
    if changed {
        record_device_update(&mut *tx, uploader.user_id.as_str(), device, false).await?;
    }
    for (full_id, key) in one_time {
        store_one_time_key(&mut tx, user, device, full_id, key).await?;
    }
    for (full_id, key) in fallback {
        replace_fallback_key(&mut tx, user, device, full_id, key).await?;
    }
    tx.commit().await.map_err(db_error)?;

    if changed {
        notify_device_list_change(state, uploader.user_id.as_str()).await;
    }
    one_time_key_counts(&state.db, user, device)
        .await
        .map_err(MatrixError::from)
}
