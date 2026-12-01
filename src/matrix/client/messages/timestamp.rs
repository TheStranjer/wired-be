//! `GET /v1/rooms/{roomId}/timestamp_to_event`: jump to a date.
//!
//! The lookup is local first: the room's timeline is walked from `ts` by
//! `origin_server_ts`, and the first event the caller may see is the answer.
//! That answer may be wrong when this server lacks part of the room's
//! history: no event was found at all, or the nearest one sits next to a gap,
//! an event whose prev events are missing. Then the room's other servers are
//! asked (see [`pull_event_for_timestamp`]), waiting at most [`REMOTE_WAIT`],
//! the event they name is stored, and the local walk runs again, so the
//! history visibility and the ignored users of the caller apply to it as to
//! any other event.
//!
//! The caller must be joined, have been joined, or the room must be
//! `world_readable`; anyone else gets 403 `M_FORBIDDEN`.

use std::{collections::HashSet, time::Duration};

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use ruma::OwnedUserId;
use serde_json::{Value, json};
use tokio::time::timeout;
use tracing::{debug, warn};

use super::{check_access, connection, scan};
use crate::{
    error::AppResult,
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        federation::backfill::pull_event_for_timestamp,
        ignored_users::ignored_users,
        timestamp_query::{Lookup, RawQuery},
    },
    models::{
        matrix_event::{Direction, MatrixEvent},
        matrix_room_state,
        matrix_timeline::{self, Order},
    },
    state::AppState,
};

/// The message of the 404 when no visible event is near the timestamp.
const NO_EVENT_FOR_TIMESTAMP: &str = "Unable to find event from the given timestamp";

/// How long the lookup waits for the other servers before it answers with what it has.
const REMOTE_WAIT: Duration = Duration::from_secs(20);

/// Lets `caller` read the room: joined, once joined, or the room is `world_readable`.
async fn require_readable(
    state: &AppState,
    caller: &MatrixUser,
    room_id: &str,
) -> Result<(), MatrixError> {
    match check_access(state, caller, room_id).await {
        Ok(()) => Ok(()),
        Err(refused) => {
            if matrix_room_state::is_world_readable(&state.db, room_id).await? {
                Ok(())
            } else {
                Err(refused)
            }
        }
    }
}

/// The event of `room_id` nearest `lookup` that `user_id` may see, if there is one.
async fn nearest(
    state: &AppState,
    user_id: &str,
    room_id: &str,
    lookup: Lookup,
    ignored: &HashSet<OwnedUserId>,
) -> AppResult<Option<MatrixEvent>> {
    let order = Order::by_timestamp(lookup.direction);
    let walk = scan::Walk {
        room_id,
        order,
        from: order.start_at(lookup.ts),
        want: 1,
        ignored,
    };
    let mut conn = connection(state).await?;
    let found = scan::collect(&mut conn, user_id, walk, |_event| true).await?;
    Ok(found.events.into_iter().next())
}

/// Whether the other servers may know a nearer event than `local`, the local answer.
///
/// With no local answer they may. With one, they may when an event on the far
/// side of it from the timestamp lacks a prev event: what is missing could
/// lie between the answer and the timestamp.
async fn may_be_nearer(
    state: &AppState,
    room_id: &str,
    lookup: Lookup,
    local: Option<&MatrixEvent>,
) -> AppResult<bool> {
    if state.matrix.is_none() || !state.config.matrix.federation.get() {
        return Ok(false);
    }
    let Some(event) = local else {
        return Ok(true);
    };
    let from = match lookup.direction {
        Direction::Forwards => lookup.ts,
        Direction::Backwards => event.origin_server_ts.saturating_add(1),
    };
    matrix_timeline::has_gap_from(&state.db, room_id, from).await
}

/// Asks the room's other servers for the nearest event; true when one was stored.
///
/// The lookup runs as its own task, so it goes on if the wait runs out; a
/// failed lookup is logged and counts as no news.
async fn ask_servers(state: &AppState, room_id: &str, lookup: Lookup) -> bool {
    let task_state = state.clone();
    let task_room = room_id.to_owned();
    let task =
        tokio::spawn(
            async move { pull_event_for_timestamp(&task_state, &task_room, lookup).await },
        );
    match timeout(REMOTE_WAIT, task).await {
        Ok(Ok(Ok(stored))) => stored,
        Ok(Ok(Err(error))) => {
            warn!(room_id, %error, "asking other servers for a timestamp failed");
            false
        }
        Ok(Err(error)) => {
            warn!(room_id, %error, "the timestamp lookup task did not finish");
            false
        }
        Err(_elapsed) => {
            debug!(
                room_id,
                "the timestamp lookup is still running; answering without it"
            );
            false
        }
    }
}

/// `GET /v1/rooms/{roomId}/timestamp_to_event`: the visible event nearest to `ts`.
pub(super) async fn timestamp_to_event(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    query: Result<Query<RawQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let Query(raw) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let lookup = raw.parse()?;
    require_readable(&state, &caller, &room_id).await?;
    let user_id = caller.user_id.as_str();
    let ignored = {
        let mut conn = connection(&state).await?;
        ignored_users(&mut *conn, user_id).await?
    };
    let mut found = nearest(&state, user_id, &room_id, lookup, &ignored).await?;
    if may_be_nearer(&state, &room_id, lookup, found.as_ref()).await?
        && ask_servers(&state, &room_id, lookup).await
    {
        found = nearest(&state, user_id, &room_id, lookup, &ignored).await?;
    }
    let event = found.ok_or_else(|| MatrixError::not_found(NO_EVENT_FOR_TIMESTAMP))?;
    Ok(Json(json!({
        "event_id": event.event_id,
        "origin_server_ts": event.origin_server_ts,
    })))
}
