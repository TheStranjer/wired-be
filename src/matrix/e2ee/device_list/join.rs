//! Device-list consequences of a user joining a room.
//!
//! A server must learn the devices of a user as soon as it shares a room with
//! them, not at their next change. [`user_joined`] runs after the join of a
//! user to a room has been committed:
//!
//! * A local user's join that brings in servers that shared no room with them
//!   before sends those servers one `m.device_list_update` per device of the
//!   user. Each gets a fresh row of `matrix_device_list_stream`, already
//!   marked sent, so `stream_id` and `prev_id` follow one another and are the
//!   same for every server. The rows also put the user in `device_lists.changed`
//!   of their own and their roommates' syncs.
//! * Remote users who now share a room with a local user for the first time
//!   (the joiner, or, when the first local user joins, the room's remote
//!   members) have their cached device list marked stale, so a query fetches
//!   it afresh instead of serving a copy from before they left. A remote user
//!   who joins is also recorded as changed, so the local users who share a
//!   room with them see them in `device_lists.changed` again.
//!
//! Spec: server-server API, "Device Management". Reference: Synapse
//! `DeviceHandler`, which sends a user's devices to the hosts a join adds.

use std::collections::BTreeSet;

use super::{
    federation::{device_edu, localpart_of, queue_for_all, sends_for},
    mark_device_list_changed,
};
use crate::{
    matrix::{e2ee::keys::db_error, error::MatrixError},
    models::{
        matrix_account, matrix_device, matrix_partial_state, matrix_remote_device,
        matrix_room_state,
    },
    state::AppState,
};

/// [`new_servers`]: the servers of the other rooms `$2` shares with the user `$1`.
const OTHER_SERVERS_SQL: &str =
    "SELECT DISTINCT substr(theirs.user_id, strpos(theirs.user_id, ':') + 1)
  FROM matrix_memberships mine
  JOIN matrix_memberships theirs ON theirs.room_id = mine.room_id
 WHERE mine.user_id = $1 AND mine.room_id <> $2
   AND mine.membership = 'join' AND theirs.membership = 'join'";

/// [`announce_devices`]: appends one already-sent row per device of the user `$1`.
const RECORD_SENT_SQL: &str = "INSERT INTO matrix_device_list_stream
     (user_id, device_id, deleted, federated)
SELECT $1::text, listed.device_id, false, true FROM unnest($2::text[]) AS listed(device_id)
RETURNING stream_id, device_id";

/// A stream row of an announced device: its id and the device.
type SentRow = (i64, String);

/// Whether `user_id` is a user of this server.
fn is_ours(state: &AppState, user_id: &str) -> bool {
    user_id.ends_with(&format!(":{}", state.config.matrix.server_name))
}

/// The servers `room_id` has, or may have, joined members on, which shared no other room with `user_id`.
async fn new_servers(
    state: &AppState,
    room_id: &str,
    user_id: &str,
) -> Result<Vec<String>, MatrixError> {
    let mut candidates: BTreeSet<String> = matrix_room_state::joined_servers(&state.db, room_id)
        .await?
        .into_iter()
        .collect();
    candidates.extend(matrix_partial_state::servers(&state.db, room_id).await?);
    let known: Vec<String> = sqlx::query_scalar(OTHER_SERVERS_SQL)
        .bind(user_id)
        .bind(room_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_error)?;
    let own = &state.config.matrix.server_name;
    Ok(candidates
        .into_iter()
        .filter(|server| !server.eq_ignore_ascii_case(own))
        .filter(|server| !known.iter().any(|seen| seen.eq_ignore_ascii_case(server)))
        .collect())
}

/// Sends every device of the local user `user_id` to the servers `room_id` newly shares them with.
async fn announce_devices(
    state: &AppState,
    room_id: &str,
    user_id: &str,
) -> Result<(), MatrixError> {
    if !sends_for(state, user_id) {
        return Ok(());
    }
    let servers = new_servers(state, room_id, user_id).await?;
    if servers.is_empty() {
        return Ok(());
    }
    let Some(account) = matrix_account::get_by_localpart(&state.db, localpart_of(user_id)).await?
    else {
        return Ok(());
    };
    let device_ids: Vec<String> = matrix_device::list_for_user(&state.db, account.user_id)
        .await?
        .into_iter()
        .map(|device| device.device_id)
        .collect();
    if device_ids.is_empty() {
        return Ok(());
    }
    let mut rows: Vec<SentRow> = sqlx::query_as(RECORD_SENT_SQL)
        .bind(user_id)
        .bind(&device_ids)
        .fetch_all(&state.db)
        .await
        .map_err(db_error)?;
    rows.sort_unstable_by_key(|(stream_id, _device)| *stream_id);
    for (stream_id, device_id) in rows {
        let edu = device_edu(state, user_id, (stream_id, &device_id, false)).await?;
        queue_for_all(state, &servers, &edu).await?;
    }
    Ok(())
}

/// The users among `candidates` whom no room but `room_id` shares with a local user.
async fn newly_tracked(
    state: &AppState,
    room_id: &str,
    candidates: &[String],
) -> Result<Vec<String>, MatrixError> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let suffix = format!(":{}", state.config.matrix.server_name);
    let before: BTreeSet<String> =
        matrix_remote_device::tracked_elsewhere(&state.db, candidates, &suffix, room_id)
            .await?
            .into_iter()
            .collect();
    Ok(candidates
        .iter()
        .filter(|user| !before.contains(*user))
        .cloned()
        .collect())
}

/// Handles the join of `user_id` to `room_id`, which has been committed.
///
/// Does nothing when Matrix is not running. See the module docs for what
/// follows from a local and from a remote user's join.
///
/// # Errors
///
/// A database failure is a 500 `M_UNKNOWN`. What was done before the failure
/// stays done: a missed update makes the receiver resync.
pub async fn user_joined(
    state: &AppState,
    room_id: &str,
    user_id: &str,
) -> Result<(), MatrixError> {
    if state.matrix.is_none() {
        return Ok(());
    }
    let (ours, theirs): (Vec<String>, Vec<String>) =
        matrix_room_state::members(&state.db, room_id, "join")
            .await?
            .into_iter()
            .map(|member| member.user_id)
            .partition(|member| is_ours(state, member));
    if is_ours(state, user_id) {
        if ours.len() == 1 {
            let tracked = newly_tracked(state, room_id, &theirs).await?;
            matrix_remote_device::mark_stale_all(&state.db, &tracked).await?;
        }
        return announce_devices(state, room_id, user_id).await;
    }
    if ours.is_empty() {
        return Ok(());
    }
    let newcomer = [user_id.to_owned()];
    if newly_tracked(state, room_id, &newcomer).await?.is_empty() {
        return Ok(());
    }
    matrix_remote_device::mark_stale_all(&state.db, &newcomer).await?;
    mark_device_list_changed(state, user_id).await?;
    Ok(())
}
