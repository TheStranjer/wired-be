//! Finding the event nearest a timestamp on the room's other servers.
//!
//! [`pull_event_for_timestamp`] asks a few of the room's other servers, with
//! `GET /v1/timestamp_to_event/{roomId}`, which event is nearest a timestamp.
//! The event the first usable answer names is fetched from the servers,
//! verified and persisted as a backfilled event, so that a client can ask for
//! its context and page from it. Reference: Synapse `TimestampLookupHandler`.

use tracing::{debug, warn};

use super::outbound::{Batch, other_servers, persist_one, room_version};
use crate::{
    error::AppResult,
    matrix::{federation::fetch::TimestampRequest, timestamp_query::Lookup},
    models::matrix_event,
    state::AppState,
};

/// The most servers one lookup asks.
const MAX_SERVERS: usize = 3;

/// Asks the room's other servers for the event nearest `lookup` and stores it; true when one was stored.
///
/// Does nothing when Matrix or federation is off, the room is unknown, or no
/// other server is in the room. An event this server already holds in the
/// room's timeline is left alone. A server that cannot be reached, or whose
/// answer does not verify, costs a log line, not an error. The caller decides
/// what the stored event means for its answer: the event is only persisted.
///
/// # Errors
///
/// [`AppError`](crate::error::AppError) when the database fails or the room's version is unusable.
pub async fn pull_event_for_timestamp(
    state: &AppState,
    room_id: &str,
    lookup: Lookup,
) -> AppResult<bool> {
    let Some(matrix) = state.matrix.as_deref() else {
        return Ok(false);
    };
    if !state.config.matrix.federation.get() {
        return Ok(false);
    }
    let Some(version) = room_version(&state.db, room_id).await? else {
        return Ok(false);
    };
    let mut servers = other_servers(&state.db, room_id, &matrix.signing_key.server_name).await?;
    servers.truncate(MAX_SERVERS);
    let request = TimestampRequest {
        room_id,
        ts: lookup.ts,
        direction: lookup.direction,
    };
    let hit = match matrix
        .fetcher()
        .timestamp_to_event(&servers, &request)
        .await
    {
        Ok(hit) => hit,
        Err(error) => {
            debug!(room_id, %error, "no server named an event for the timestamp");
            return Ok(false);
        }
    };
    let held = matrix_event::get(&state.db, &hit.event_id).await?;
    if held.is_some_and(|event| !event.outlier) {
        return Ok(false);
    }
    let mut asked = vec![hit.server.clone()];
    asked.extend(
        servers
            .iter()
            .filter(|server| **server != hit.server)
            .cloned(),
    );
    let pdu = match matrix
        .fetcher()
        .fetch_event(&asked, &hit.event_id, version)
        .await
    {
        Ok(pdu) if pdu.room_id == room_id => pdu,
        Ok(pdu) => {
            warn!(room_id, event_id = %pdu.event_id, "the event named for a timestamp is of another room");
            return Ok(false);
        }
        Err(error) => {
            warn!(room_id, event_id = %hit.event_id, %error, "the event named for a timestamp could not be fetched");
            return Ok(false);
        }
    };
    let batch = Batch {
        matrix,
        version,
        destinations: &asked,
    };
    match persist_one(state, &batch, &pdu).await {
        Ok(stored) => Ok(stored),
        Err(error) => {
            warn!(room_id, event_id = %pdu.event_id, %error, "the event named for a timestamp could not be persisted");
            Ok(false)
        }
    }
}
