//! Telling other servers about a local user's device and cross-signing key changes.
//!
//! A change of a local user's device list is a row of
//! `matrix_device_list_stream` that names the device. [`send_device_list_updates`]
//! turns the rows not yet sent into `m.device_list_update` EDUs for every
//! server that shares a joined room with the user; `stream_id` is the row's
//! id and `prev_id` the ids of the user's earlier rows, so the receiver can
//! tell when it missed one. [`send_signing_key_update`] sends the
//! `m.signing_key_update` of changed master and self-signing keys.
//!
//! Spec: server-server API, "Device Management" and "End-to-End Encryption".
//! Reference: Synapse `DeviceHandler.notify_device_update` and
//! `FederationSender.send_device_messages`.

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::{
    matrix::{
        e2ee::{cross_signing::read::SignatureIndex, keys::db_error},
        error::MatrixError,
        federation::sender::Sender,
    },
    models::{matrix_account, matrix_device},
    state::AppState,
};

/// The `edu_type` of a device-list update.
pub const DEVICE_LIST_UPDATE: &str = "m.device_list_update";

/// The `edu_type` of a cross-signing key update.
pub const SIGNING_KEY_UPDATE: &str = "m.signing_key_update";

/// [`send_device_list_updates`]: takes the user's rows that were not sent.
const CLAIM_SQL: &str = "UPDATE matrix_device_list_stream SET federated = true
 WHERE user_id = $1 AND NOT federated
RETURNING stream_id, device_id, deleted";

/// [`prev_ids`]: the user's latest earlier row, and the latest earlier row of a device.
const PREVIOUS_SQL: &str = "SELECT
    (SELECT MAX(stream_id) FROM matrix_device_list_stream
      WHERE user_id = $1 AND stream_id < $2),
    (SELECT MAX(stream_id) FROM matrix_device_list_stream
      WHERE user_id = $1 AND stream_id < $2 AND device_id IS NOT NULL)";

/// [`sharing_servers`]: the servers of everyone joined to a room with the user.
const SERVERS_SQL: &str = "SELECT DISTINCT substr(theirs.user_id, strpos(theirs.user_id, ':') + 1)
  FROM matrix_memberships mine
  JOIN matrix_memberships theirs ON theirs.room_id = mine.room_id
 WHERE mine.user_id = $1 AND mine.membership = 'join' AND theirs.membership = 'join'
 ORDER BY 1";

/// [`device_keys`]: the keys a device uploaded.
const DEVICE_KEYS_SQL: &str = "SELECT key_json FROM matrix_device_keys
 WHERE user_id = $1 AND device_id = $2";

/// A claimed row of the stream: its id, its device and whether it deleted the device.
type ClaimedRow = (i64, Option<String>, bool);

/// The cross-signing keys that changed, as an `m.signing_key_update` carries them.
#[derive(Clone, Copy, Debug, Default)]
pub struct ChangedSigningKeys<'a> {
    /// The new master key, if it changed.
    pub master: Option<&'a Value>,
    /// The new self-signing key, if it changed.
    pub self_signing: Option<&'a Value>,
}

/// Sets `key` of `object` to `value`.
fn put(object: &mut Map<String, Value>, key: &str, value: Value) {
    let _previous = object.insert(key.to_owned(), value);
}

/// Whether `user_id` belongs to this server and federation is sending.
pub(super) fn sends_for(state: &AppState, user_id: &str) -> bool {
    state.matrix.is_some()
        && state.config.matrix.federation.get()
        && user_id.ends_with(&format!(":{}", state.config.matrix.server_name))
}

/// The servers other than this one with a member joined to a room with `user_id`.
async fn sharing_servers(state: &AppState, user_id: &str) -> Result<Vec<String>, MatrixError> {
    let servers: Vec<String> = sqlx::query_scalar(SERVERS_SQL)
        .bind(user_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_error)?;
    Ok(servers
        .into_iter()
        .filter(|server| !server.eq_ignore_ascii_case(&state.config.matrix.server_name))
        .collect())
}

/// The `prev_id` of the update numbered `stream_id`: the earlier ids the receiver may hold.
///
/// That is the user's latest earlier row and the latest earlier row that
/// named a device: the receiver's last update is the second, and a copy it
/// fetched from `/user/devices` carries the first.
async fn prev_ids(pool: &PgPool, user_id: &str, stream_id: i64) -> Result<Vec<i64>, MatrixError> {
    let (latest, latest_device): (Option<i64>, Option<i64>) = sqlx::query_as(PREVIOUS_SQL)
        .bind(user_id)
        .bind(stream_id)
        .fetch_one(pool)
        .await
        .map_err(db_error)?;
    let mut ids: Vec<i64> = [latest_device, latest].into_iter().flatten().collect();
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// The localpart of a Matrix user ID, empty when it is not one.
pub(super) fn localpart_of(user_id: &str) -> &str {
    user_id
        .strip_prefix('@')
        .and_then(|rest| rest.split_once(':'))
        .map_or("", |(localpart, _server)| localpart)
}

/// The keys and display name of a local user's device, `None` for a device that is gone.
async fn device_of(
    state: &AppState,
    user_id: &str,
    device_id: &str,
) -> Result<Option<(Option<Value>, Option<String>)>, MatrixError> {
    let Some(account) = matrix_account::get_by_localpart(&state.db, localpart_of(user_id)).await?
    else {
        return Ok(None);
    };
    let Some(device) = matrix_device::get(&state.db, account.user_id, device_id).await? else {
        return Ok(None);
    };
    let keys: Option<Value> = sqlx::query_scalar(DEVICE_KEYS_SQL)
        .bind(account.user_id)
        .bind(device_id)
        .fetch_optional(&state.db)
        .await
        .map_err(db_error)?;
    let Some(mut keys) = keys else {
        return Ok(Some((None, device.display_name)));
    };
    let signatures = SignatureIndex::load(&state.db, &[user_id.to_owned()], "").await?;
    signatures.merge_into(user_id, device_id, &mut keys);
    Ok(Some((Some(keys), device.display_name)))
}

/// The `m.device_list_update` EDU for `device_id` of `user_id`, numbered `stream_id`.
///
/// A deleted device (or one that no longer exists) is `deleted: true`.
pub(super) async fn device_edu(
    state: &AppState,
    user_id: &str,
    row: (i64, &str, bool),
) -> Result<Value, MatrixError> {
    let (stream_id, device_id, deleted) = row;
    let mut content = Map::new();
    put(&mut content, "user_id", json!(user_id));
    put(&mut content, "device_id", json!(device_id));
    put(&mut content, "stream_id", json!(stream_id));
    let earlier = prev_ids(&state.db, user_id, stream_id).await?;
    put(&mut content, "prev_id", json!(earlier));
    let current = if deleted {
        None
    } else {
        device_of(state, user_id, device_id).await?
    };
    match current {
        Some((keys, display_name)) => {
            if let Some(keys) = keys {
                put(&mut content, "keys", keys);
            }
            if let Some(name) = display_name {
                put(&mut content, "device_display_name", json!(name));
            }
        }
        None => put(&mut content, "deleted", json!(true)),
    }
    Ok(json!({ "edu_type": DEVICE_LIST_UPDATE, "content": content }))
}

/// Queues `edu` for each of `servers`.
pub(super) async fn queue_for_all(
    state: &AppState,
    servers: &[String],
    edu: &Value,
) -> Result<(), MatrixError> {
    let sender = Sender::of(state)?;
    for server in servers {
        sender.queue_edu(server, edu).await?;
    }
    Ok(())
}

/// Queues an `m.device_list_update` for each unsent device change of the local user `user_id`.
///
/// Goes to every server that shares a joined room with the user. Changes
/// that name no device are marked sent and send nothing. Does nothing for a
/// user of another server, or while federation is off.
///
/// # Errors
///
/// A database failure is a 500 `M_UNKNOWN`. Changes already claimed are not
/// sent again: an update the receiver misses makes it resync.
pub async fn send_device_list_updates(state: &AppState, user_id: &str) -> Result<(), MatrixError> {
    if !sends_for(state, user_id) {
        return Ok(());
    }
    let mut rows: Vec<ClaimedRow> = sqlx::query_as(CLAIM_SQL)
        .bind(user_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_error)?;
    rows.sort_unstable_by_key(|(stream_id, _device, _deleted)| *stream_id);
    if rows.iter().all(|(_id, device, _deleted)| device.is_none()) {
        return Ok(());
    }
    let servers = sharing_servers(state, user_id).await?;
    if servers.is_empty() {
        return Ok(());
    }
    for (stream_id, device, deleted) in rows {
        let Some(device_id) = device else {
            continue;
        };
        let edu = device_edu(state, user_id, (stream_id, &device_id, deleted)).await?;
        queue_for_all(state, &servers, &edu).await?;
    }
    Ok(())
}

/// Queues an `m.signing_key_update` of the local user `user_id` for the servers sharing a room.
///
/// Does nothing when no key changed, for a user of another server, or while
/// federation is off.
///
/// # Errors
///
/// A database failure is a 500 `M_UNKNOWN`.
pub async fn send_signing_key_update(
    state: &AppState,
    user_id: &str,
    keys: ChangedSigningKeys<'_>,
) -> Result<(), MatrixError> {
    if !sends_for(state, user_id) || (keys.master.is_none() && keys.self_signing.is_none()) {
        return Ok(());
    }
    let mut content = Map::new();
    put(&mut content, "user_id", json!(user_id));
    if let Some(master) = keys.master {
        put(&mut content, "master_key", master.clone());
    }
    if let Some(self_signing) = keys.self_signing {
        put(&mut content, "self_signing_key", self_signing.clone());
    }
    let edu = json!({ "edu_type": SIGNING_KEY_UPDATE, "content": content });
    let servers = sharing_servers(state, user_id).await?;
    queue_for_all(state, &servers, &edu).await
}
