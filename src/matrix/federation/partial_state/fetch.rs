//! Fetching the events a partial join left out.
//!
//! `state_ids` at the join event names the room's whole state and its auth
//! chain. The ones this server does not store are fetched one by one
//! (`/event`), a few at a time, verified by the fetcher, and handed back to be
//! persisted. An event of the auth chain that cannot be had is left out with a
//! warning; one of the state is needed, so its absence fails the resync.

use std::collections::BTreeSet;

use futures::{StreamExt as _, stream};
use tracing::warn;

use super::Room;
use crate::{
    error::{AppError, AppResult},
    matrix::{events::builder::Pdu, federation::fetch::StateIds},
    models::matrix_event,
};

/// How many events are asked for at once.
const PARALLEL_FETCHES: usize = 16;

/// What fetching the missing events brought.
#[derive(Debug, Default)]
pub(super) struct Fetched {
    /// The events that verified.
    pub(super) pdus: Vec<Pdu>,
    /// The IDs of state events that could not be had.
    pub(super) failed_state: Vec<String>,
}

/// The IDs of `ids` (state and auth chain) that are not stored.
async fn unstored(room: &Room<'_>, ids: &StateIds) -> AppResult<BTreeSet<String>> {
    let mut wanted: BTreeSet<String> = ids
        .pdu_ids
        .iter()
        .chain(&ids.auth_chain_ids)
        .cloned()
        .collect();
    let all: Vec<String> = wanted.iter().cloned().collect();
    for row in matrix_event::get_many(&room.state.db, &all).await? {
        let _was_wanted: bool = wanted.remove(&row.event_id);
    }
    Ok(wanted)
}

/// Fetches the events of `ids` this server does not store, from the room's servers.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
pub(super) async fn missing(room: &Room<'_>, ids: &StateIds) -> AppResult<Fetched> {
    let wanted = unstored(room, ids).await?;
    let in_state: BTreeSet<&str> = ids.pdu_ids.iter().map(String::as_str).collect();
    let fetcher = room.matrix.fetcher();
    let fetcher = &fetcher;
    let servers = room.servers.as_slice();
    let answers: Vec<_> = stream::iter(wanted)
        .map(move |event_id| async move {
            let found = fetcher.fetch_event(servers, &event_id, room.version).await;
            (event_id, found)
        })
        .buffer_unordered(PARALLEL_FETCHES)
        .collect()
        .await;
    let mut found = Fetched::default();
    for (event_id, answer) in answers {
        match answer {
            Ok(pdu) if pdu.room_id == room.id => found.pdus.push(pdu),
            Ok(_other_room) => {
                warn!(room_id = room.id, %event_id, "a server gave an event of another room");
                fail(&mut found, &in_state, event_id);
            }
            Err(error) => {
                warn!(room_id = room.id, %event_id, %error, "could not fetch an event of the room's state");
                fail(&mut found, &in_state, event_id);
            }
        }
    }
    Ok(found)
}

/// Records that `event_id` could not be had; it matters when it is a state event.
fn fail(fetched: &mut Fetched, in_state: &BTreeSet<&str>, event_id: String) {
    if in_state.contains(event_id.as_str()) {
        fetched.failed_state.push(event_id);
    }
}

/// The error for state events that could not be fetched, when there are any.
///
/// # Errors
///
/// [`AppError::Internal`] naming how many are missing.
pub(super) fn ensure_complete(failed_state: &[String]) -> AppResult<()> {
    let Some(first) = failed_state.first() else {
        return Ok(());
    };
    Err(AppError::Internal(format!(
        "{} state events could not be fetched, such as {first}",
        failed_state.len()
    )))
}
