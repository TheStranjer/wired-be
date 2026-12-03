//! Keeping the cached device list of a remote user current.
//!
//! A remote server tells us of changes to its users' devices with
//! `m.device_list_update` EDUs, each numbered by a `stream_id` and naming the
//! ids it follows in `prev_id`. [`apply_device_list_update`] applies one in
//! place when it follows the last one we applied, and otherwise marks the
//! copy stale and calls [`resync_user_devices`], which replaces the copy by a
//! fresh `GET /user/devices/{user}`. Either way, when the cached devices or
//! keys end up different, the local users who share a room with the user are
//! told, so their clients query the keys again. A copy that was never filled
//! holds nothing. An update whose `stream_id` is the one last applied to a
//! current copy changes nothing.
//!
//! The caller, the EDU handler, must have checked that the EDU's `user_id`
//! belongs to the server that sent it.

use ruma::OwnedUserId;
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgConnection;
use url::form_urlencoded;

use super::{V1, contact_failed, held_keys, wire};
use crate::{
    matrix::{
        e2ee::{device_list::mark_device_list_changed, keys::db_error},
        error::MatrixError,
        federation::client::CallOptions,
    },
    models::matrix_remote_device::{self, CachedDevice, Snapshot, StreamRow},
    state::AppState,
};

/// An `m.device_list_update` EDU's content: one device of a user changed.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct DeviceListUpdate {
    /// The user who owns the device.
    pub user_id: String,
    /// The device that changed.
    pub device_id: String,
    /// The device's display name; absent when it has none.
    #[serde(default)]
    pub device_display_name: Option<String>,
    /// The number of this update, unique for the user.
    pub stream_id: i64,
    /// The updates this one follows, which no other update has named yet.
    #[serde(default)]
    pub prev_id: Vec<i64>,
    /// Whether the device was deleted.
    #[serde(default)]
    pub deleted: bool,
    /// The device's new `device_keys`; absent when it has none.
    #[serde(default)]
    pub keys: Option<Value>,
}

/// What [`apply_device_list_update`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// The update followed the last one applied and was applied in place.
    Applied,
    /// An update was missed: the copy was marked stale and fetched anew.
    Resynced,
    /// The copy already is at the update's `stream_id`: nothing was done.
    AlreadyApplied,
}

/// `user_id` as a user of another server.
fn remote_user(state: &AppState, user_id: &str) -> Result<OwnedUserId, MatrixError> {
    let user = OwnedUserId::try_from(user_id)
        .map_err(|err| MatrixError::invalid_param(&format!("Not a valid user ID: {err}")))?;
    if user.server_name().as_str() == state.config.matrix.server_name {
        return Err(MatrixError::invalid_param(
            "The device list of a local user is not cached",
        ));
    }
    Ok(user)
}

/// `segment` percent-encoded for use in a URL path.
pub(super) fn encode(segment: &str) -> String {
    form_urlencoded::byte_serialize(segment.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

/// Replaces the cached devices of `user_id` by their server's current list.
///
/// Fetches `GET /user/devices/{user_id}`, stores the devices, the master and
/// self-signing keys and the `stream_id` it answers with, and clears the
/// copy's stale mark. When the devices or keys differ from those cached
/// before, the local users who share a room with the user are told their
/// device list changed. Devices whose keys do not name the user and device
/// are dropped.
///
/// # Errors
///
/// A `user_id` that is not a remote user is a 400 `M_INVALID_PARAM`; a server
/// that cannot be reached, or answers with something else than a device list
/// of the user, is a 500 `M_UNKNOWN`, and the cache is left as it was; a
/// database failure is a 500 `M_UNKNOWN`.
pub async fn resync_user_devices(state: &AppState, user_id: &str) -> Result<(), MatrixError> {
    let user = remote_user(state, user_id)?;
    let matrix = state
        .matrix
        .as_ref()
        .ok_or_else(|| MatrixError::unknown("The Matrix homeserver is not running"))?;
    let path = format!("{V1}/user/devices/{}", encode(user.as_str()));
    let body = matrix
        .federation
        .get_json_with(user.server_name().as_str(), &path, &CallOptions::default())
        .await
        .map_err(|err| contact_failed(user.server_name().as_str(), &err))?;
    let (stream_id, keys) = wire::from_devices(&user, &body)?;
    let mut tx = state.db.begin().await.map_err(db_error)?;
    let _locked = matrix_remote_device::stream_row_for_update(&mut tx, user.as_str()).await?;
    let before = held_keys(&mut tx, user.as_str()).await?;
    matrix_remote_device::replace(
        &mut tx,
        user.as_str(),
        &Snapshot {
            stream_id: Some(stream_id),
            devices: &keys.devices,
            master: keys.master.as_ref(),
            self_signing: keys.self_signing.as_ref(),
        },
    )
    .await?;
    let changed = held_keys(&mut tx, user.as_str()).await? != before;
    tx.commit().await.map_err(db_error)?;
    if changed {
        mark_device_list_changed(state, user.as_str()).await?;
    }
    Ok(())
}

/// Whether the current copy described by `row` already is at `stream_id`.
fn already_applied(row: Option<StreamRow>, stream_id: i64) -> bool {
    row.is_some_and(|current| !current.stale && current.stream_id == Some(stream_id))
}

/// Whether an update naming `prev_id` follows the copy described by `row`.
fn follows(row: Option<StreamRow>, prev_id: &[i64]) -> bool {
    row.is_some_and(|current| {
        !current.stale
            && current
                .stream_id
                .is_some_and(|applied| prev_id.contains(&applied))
    })
}

/// The device an update carries keys for, or `None` when it carries none.
///
/// # Errors
///
/// Keys that do not name the update's user and device are a 400 `M_INVALID_PARAM`.
fn update_device(edu: &DeviceListUpdate) -> Result<Option<CachedDevice>, MatrixError> {
    let Some(keys) = edu.keys.as_ref().filter(|keys| !keys.is_null()) else {
        return Ok(None);
    };
    wire::cached_device(
        &edu.user_id,
        &edu.device_id,
        keys,
        edu.device_display_name.as_deref(),
    )
    .map(Some)
    .ok_or_else(|| MatrixError::invalid_param("The keys do not belong to the device"))
}

/// Applies the change `edu` describes to the cached copy of `user`.
///
/// Says whether the cached devices differ afterwards.
async fn apply_in_place(
    tx: &mut PgConnection,
    user: &OwnedUserId,
    edu: &DeviceListUpdate,
    device: Option<&CachedDevice>,
) -> Result<bool, MatrixError> {
    let name = user.as_str();
    let before = held_keys(tx, name).await?;
    if edu.deleted {
        matrix_remote_device::delete_device(tx, name, &edu.device_id).await?;
    } else if let Some(device) = device {
        matrix_remote_device::upsert_device(
            tx,
            name,
            &edu.device_id,
            (&device.keys, device.display_name.as_deref()),
        )
        .await?;
    } else {
        matrix_remote_device::rename_device(
            tx,
            name,
            &edu.device_id,
            edu.device_display_name.as_deref(),
        )
        .await?;
    }
    matrix_remote_device::set_stream(tx, name, edu.stream_id).await?;
    Ok(held_keys(tx, name).await? != before)
}

/// Applies an `m.device_list_update` EDU to the cached device list of its user.
///
/// An update whose `stream_id` is that of a current copy was applied already
/// and does nothing. When `prev_id` names the `stream_id` of the last update
/// applied, and the copy is not stale, the device is stored, renamed or
/// deleted in place and the copy's `stream_id` becomes the update's.
/// Otherwise an update was missed (or nothing is cached): the copy is marked
/// stale and [`resync_user_devices`] replaces it. Either way the local users
/// who share a room with the user are told only if the cached devices or keys
/// changed.
///
/// # Errors
///
/// A user that is not a remote user, or keys that do not name the update's
/// user and device, are a 400 `M_INVALID_PARAM` and change nothing; a
/// failing resync is as for [`resync_user_devices`], and leaves the copy
/// marked stale; a database failure is a 500 `M_UNKNOWN`.
pub async fn apply_device_list_update(
    state: &AppState,
    edu: &DeviceListUpdate,
) -> Result<UpdateOutcome, MatrixError> {
    let user = remote_user(state, &edu.user_id)?;
    let device = update_device(edu)?;
    let mut tx = state.db.begin().await.map_err(db_error)?;
    let row = matrix_remote_device::stream_row_for_update(&mut tx, user.as_str()).await?;
    if already_applied(row, edu.stream_id) {
        return Ok(UpdateOutcome::AlreadyApplied);
    }
    if follows(row, &edu.prev_id) {
        let changed = apply_in_place(&mut tx, &user, edu, device.as_ref()).await?;
        tx.commit().await.map_err(db_error)?;
        if changed {
            mark_device_list_changed(state, user.as_str()).await?;
        }
        return Ok(UpdateOutcome::Applied);
    }
    matrix_remote_device::mark_stale(&mut *tx, user.as_str()).await?;
    tx.commit().await.map_err(db_error)?;
    resync_user_devices(state, user.as_str()).await?;
    Ok(UpdateOutcome::Resynced)
}
