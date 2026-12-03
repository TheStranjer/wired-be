//! Whether a local user's join or invite rejection is made here or through another server.
//!
//! Like Synapse (`_should_perform_remote_join` and `remote_reject_invite`),
//! this server makes the event itself only when it can trust its copy of the
//! room: a local user is joined, the room's state is complete here and the
//! user's invite is in the room's state. Otherwise the copy may be stale (this
//! server left and never saw an unban), partial (a faster join) or without the
//! invite (another server sent it, and it is still an outlier), so a server
//! that has the room is asked instead. A caller who is joined already is
//! always served here.
//!
//! A room nobody on any server is joined to, with an invite a local user
//! sent, is one this server hosts alone: there is nobody else to ask, so it
//! is served here too.

use crate::{
    matrix::{error::MatrixError, events::builder::local_room_version},
    models::{
        matrix_event,
        matrix_invite_room_state::{self, RemoteInvite},
        matrix_partial_state,
        matrix_room_state::{self, MatrixMembership},
    },
    state::AppState,
};

/// The server part of a user ID.
fn server_of(user_id: &str) -> Option<&str> {
    user_id.split_once(':').map(|(_, server)| server)
}

/// Whether `user_id` is a user of this server.
fn is_own(state: &AppState, user_id: &str) -> bool {
    server_of(user_id) == Some(state.config.matrix.server_name.as_str())
}

/// Whether a local user is among the joined members that `joined_servers` come from.
fn has_local_member(state: &AppState, joined_servers: &[String]) -> bool {
    joined_servers
        .iter()
        .any(|server| *server == state.config.matrix.server_name)
}

/// Whether `membership` is an invite from another server that is not in the room's state yet.
async fn is_outlier_invite(
    state: &AppState,
    membership: Option<&MatrixMembership>,
) -> Result<bool, MatrixError> {
    let Some(invite) =
        membership.filter(|row| row.membership == "invite" && !is_own(state, &row.sender))
    else {
        return Ok(false);
    };
    let event = matrix_event::get(&state.db, &invite.event_id).await?;
    Ok(event.is_some_and(|stored| stored.outlier))
}

/// Whether the copy of a room with a local member holds all that `membership` rests on.
async fn view_is_complete(
    state: &AppState,
    room_id: &str,
    membership: Option<&MatrixMembership>,
) -> Result<bool, MatrixError> {
    if matrix_partial_state::is_partial(&state.db, room_id).await? {
        return Ok(false);
    }
    Ok(!is_outlier_invite(state, membership).await?)
}

/// Whether the join of a user whose membership is `existing` is made on this server.
///
/// See the [module docs](self).
///
/// # Errors
///
/// Any database failure arrives as a 500.
pub(super) async fn joins_here(
    state: &AppState,
    room_id: &str,
    existing: Option<&MatrixMembership>,
) -> Result<bool, MatrixError> {
    let joined = matrix_room_state::joined_servers(&state.db, room_id).await?;
    if has_local_member(state, &joined) {
        if existing.is_some_and(|row| row.membership == "join") {
            return Ok(true);
        }
        return view_is_complete(state, room_id, existing).await;
    }
    let invited_locally =
        existing.is_some_and(|row| row.membership == "invite" && is_own(state, &row.sender));
    Ok(joined.is_empty()
        && invited_locally
        && matrix_room_state::room_version(&state.db, room_id)
            .await?
            .is_some())
}

/// The servers to name for a join through another server.
///
/// The client's `via`, then the server of whoever invited the user, then the
/// servers of a partial-state room. The alias's server and the room ID's are
/// added after these by the remote join.
///
/// # Errors
///
/// Any database failure arrives as a 500.
pub(super) async fn join_via(
    state: &AppState,
    room_id: &str,
    existing: Option<&MatrixMembership>,
    mut via: Vec<String>,
) -> Result<Vec<String>, MatrixError> {
    let inviter = existing
        .filter(|row| row.membership == "invite")
        .and_then(|row| server_of(&row.sender));
    via.extend(inviter.map(str::to_owned));
    via.extend(matrix_partial_state::servers(&state.db, room_id).await?);
    Ok(via)
}

/// The invite of `user_id` to reject through the inviting server, if it has to be.
///
/// That is the stored invite of a room this server has no record of, and one
/// another server sent to a room whose copy here cannot be trusted (see the
/// [module docs](self)). `None` means the leave, if any, is made here.
///
/// # Errors
///
/// Any database failure arrives as a 500.
pub(super) async fn invite_to_reject_remotely(
    state: &AppState,
    room_id: &str,
    user_id: &str,
) -> Result<Option<RemoteInvite>, MatrixError> {
    let Some(invite) = matrix_invite_room_state::get(&state.db, room_id, user_id).await? else {
        return Ok(None);
    };
    if local_room_version(&state.db, room_id).await?.is_none() {
        return Ok(Some(invite));
    }
    let membership = matrix_room_state::membership_of(&state.db, room_id, user_id).await?;
    let Some(row) = membership.filter(|row| row.membership == "invite") else {
        return Ok(None);
    };
    if is_own(state, &invite.sender) {
        return Ok(None);
    }
    let joined = matrix_room_state::joined_servers(&state.db, room_id).await?;
    let here =
        has_local_member(state, &joined) && view_is_complete(state, room_id, Some(&row)).await?;
    Ok((!here).then_some(invite))
}
