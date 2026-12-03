//! Backfilling a room from the servers in it.
//!
//! A room we joined remotely has only its recent events; the older ones are
//! fetched on demand, when `/messages` pages back to the start of what we
//! hold. The backward extremities are the oldest events we hold whose
//! `prev_events` we lack or hold only as outliers, which are not part of the
//! timeline. [`backfill_room`] asks the room's other servers,
//! those that joined first before the later ones and skipping any that are
//! backing off, for up to [`BACKFILL_LIMIT`] events before them. Every event
//! that verifies is persisted as backfilled, oldest first, so each is stored
//! after the events it follows; one that fails verification is dropped.
//!
//! A backfilled event whose prevs have no stored state (the oldest of a
//! batch, right after a join) gets its state from the server: the state at
//! that event is fetched, its events stored as outliers, and the event is
//! persisted with that state as the state before it.
//!
//! One backfill runs per room at a time, and a bounded number overall, see
//! [`Backfills`](super::Backfills). Reference: Synapse
//! `synapse/handlers/federation.py` (`maybe_backfill`, `backfill`).

use ruma::{CanonicalJsonValue, OwnedEventId, events::StateEventType};
use sqlx::PgPool;
use tracing::{debug, info, warn};

use crate::{
    error::{AppError, AppResult},
    matrix::{
        events::{
            builder::Pdu,
            context::EventContext,
            persist::{
                Dispatch, PersistOptions, PersistOutcome, persist_event, persist_with_context,
            },
        },
        federation::fetch::BackfillRequest,
        room_version::SupportedRoomVersion,
        state::StateMap,
        state_handle::MatrixState,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The most events one backfill asks a server for.
const BACKFILL_LIMIT: u32 = 100;

/// The most backward extremities one backfill asks from.
const EXTREMITY_LIMIT: i64 = 5;

/// The oldest events of a room, not outliers, with a prev not stored as other than an outlier.
const EXTREMITIES_SQL: &str = "SELECT e.event_id FROM matrix_events e
     WHERE e.room_id = $1 AND NOT e.outlier AND e.rejected_reason IS NULL
       AND EXISTS (
           SELECT 1 FROM matrix_event_edges g
            WHERE g.event_id = e.event_id
              AND NOT EXISTS (
                  SELECT 1 FROM matrix_events p
                   WHERE p.event_id = g.prev_event_id AND NOT p.outlier
              )
       )
  ORDER BY e.depth, e.event_id
     LIMIT $2";

/// The servers with a joined member in a room, the one that joined first first.
const SERVERS_SQL: &str = "SELECT server FROM (
    SELECT substr(user_id, strpos(user_id, ':') + 1) AS server,
           min(stream_ordering) AS joined_at
      FROM matrix_memberships
     WHERE room_id = $1 AND membership = 'join'
     GROUP BY 1
) AS servers
ORDER BY joined_at, server COLLATE \"C\"";

/// What one call of [`backfill_room`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// How many events arrived verified.
    pub fetched: usize,
    /// How many of them this call stored.
    pub persisted: usize,
    /// Whether another backfill of the room was already running, and this call waited for it.
    pub waited: bool,
}

/// A state entry: the `(type, state key)` slot and the event holding it.
type StateSlot = ((StateEventType, String), OwnedEventId);

/// What persisting a batch needs besides the events.
pub(super) struct Batch<'a> {
    /// The Matrix components.
    pub(super) matrix: &'a MatrixState,
    /// The room version.
    pub(super) version: SupportedRoomVersion,
    /// The servers to ask for state, in order.
    pub(super) destinations: &'a [String],
}

/// The IDs of the room's backward extremities, oldest first.
async fn backward_extremities(db: &PgPool, room_id: &str) -> AppResult<Vec<String>> {
    let ids = sqlx::query_scalar::<_, String>(EXTREMITIES_SQL)
        .bind(room_id)
        .bind(EXTREMITY_LIMIT)
        .fetch_all(db)
        .await?;
    Ok(ids)
}

/// The servers of the room other than `own`, the first to join first.
pub(super) async fn other_servers(db: &PgPool, room_id: &str, own: &str) -> AppResult<Vec<String>> {
    let servers = sqlx::query_scalar::<_, String>(SERVERS_SQL)
        .bind(room_id)
        .fetch_all(db)
        .await?;
    Ok(servers.into_iter().filter(|server| server != own).collect())
}

/// The version of the room, or `None` for a room this server does not know.
pub(super) async fn room_version(
    db: &PgPool,
    room_id: &str,
) -> AppResult<Option<SupportedRoomVersion>> {
    let Some(text) = matrix_room_state::room_version(db, room_id).await? else {
        return Ok(None);
    };
    SupportedRoomVersion::parse(&text)
        .map(Some)
        .map_err(|err| AppError::Internal(format!("room {room_id} has an unusable version: {err}")))
}

/// The string field `name` of `pdu`.
fn text_field<'a>(pdu: &'a Pdu, name: &str) -> Option<&'a str> {
    if let Some(CanonicalJsonValue::String(text)) = pdu.json.get(name) {
        Some(text.as_str())
    } else {
        None
    }
}

/// The state slot `pdu` fills, or `None` when it is not a state event.
fn state_slot(pdu: &Pdu) -> Option<StateSlot> {
    let kind = text_field(pdu, "type")?;
    let key = text_field(pdu, "state_key")?;
    let id = OwnedEventId::try_from(pdu.event_id.as_str()).ok()?;
    Some(((StateEventType::from(kind), key.to_owned()), id))
}

/// Stores `pdu` as an outlier: held for its own sake, not part of the timeline.
async fn hold(state: &AppState, version: SupportedRoomVersion, pdu: &Pdu) -> AppResult<()> {
    let opts = PersistOptions {
        outlier: true,
        backfilled: true,
        dispatch: Dispatch::Local,
    };
    persist_event(state, version, pdu, opts).await.map(drop)
}

/// The state at `pdu`, fetched from the room's servers, as the context to persist it in.
///
/// The events of the state and of its auth chain are stored as outliers
/// first, so the event's own auth events are there to be checked against.
/// The state is the one after `pdu`, which is also taken as the state
/// before it: the old value of the slot a state event replaces is unknown.
async fn context_from_servers(
    state: &AppState,
    batch: &Batch<'_>,
    pdu: &Pdu,
) -> AppResult<EventContext> {
    let fetched = batch
        .matrix
        .fetcher()
        .fetch_state(
            batch.destinations,
            &pdu.room_id,
            &pdu.event_id,
            batch.version,
        )
        .await
        .map_err(|err| {
            AppError::Internal(format!(
                "no state at {} to backfill from: {err}",
                pdu.event_id
            ))
        })?;
    let mut held: Vec<&Pdu> = fetched.auth_chain.iter().chain(&fetched.pdus).collect();
    held.sort_by_key(|item| item.depth);
    for item in held {
        hold(state, batch.version, item).await?;
    }
    let mut before = StateMap::new();
    for item in &fetched.pdus {
        if let Some(slot) = state_slot(item) {
            before.extend([slot]);
        }
    }
    Ok(EventContext {
        state_before: before,
        state_before_group: None,
        prev_state_groups: Vec::new(),
    })
}

/// Persists `pdu` as a backfilled event; true when this call stored it.
///
/// An event whose prevs have no stored state is persisted with the state
/// the servers give for it.
pub(super) async fn persist_one(state: &AppState, batch: &Batch<'_>, pdu: &Pdu) -> AppResult<bool> {
    let opts = PersistOptions {
        outlier: false,
        backfilled: true,
        dispatch: Dispatch::Local,
    };
    let first = persist_event(state, batch.version, pdu, opts).await;
    let outcome = if matches!(first, Err(AppError::Conflict(_))) {
        let context = context_from_servers(state, batch, pdu).await?;
        persist_with_context(state, batch.version, pdu, opts, Some(context)).await?
    } else {
        first?
    };
    Ok(matches!(outcome, PersistOutcome::Persisted { .. }))
}

/// Persists `pdus`, oldest first; returns how many were stored.
///
/// An event that cannot be persisted is logged and skipped.
async fn persist_all(state: &AppState, batch: &Batch<'_>, pdus: &[Pdu]) -> usize {
    let mut persisted = 0_usize;
    for pdu in pdus {
        match persist_one(state, batch, pdu).await {
            Ok(true) => persisted = persisted.saturating_add(1),
            Ok(false) => {}
            Err(error) => warn!(
                room_id = %pdu.room_id,
                event_id = %pdu.event_id,
                %error,
                "a backfilled event could not be persisted"
            ),
        }
    }
    persisted
}

/// Fetches older events of `room_id` and persists them.
async fn fetch_and_persist(
    state: &AppState,
    matrix: &MatrixState,
    room_id: &str,
) -> AppResult<Outcome> {
    let Some(version) = room_version(&state.db, room_id).await? else {
        return Ok(Outcome::default());
    };
    let extremities = backward_extremities(&state.db, room_id).await?;
    if extremities.is_empty() {
        debug!(
            room_id,
            "the room's history is complete: nothing to backfill"
        );
        return Ok(Outcome::default());
    }
    let destinations = other_servers(&state.db, room_id, &matrix.signing_key.server_name).await?;
    let request = BackfillRequest {
        room_id,
        from_events: &extremities,
        limit: BACKFILL_LIMIT,
    };
    let found = match matrix
        .fetcher()
        .backfill(&destinations, &request, version)
        .await
    {
        Ok(found) => found,
        Err(error) => {
            warn!(room_id, %error, "no server gave any history to backfill");
            return Ok(Outcome::default());
        }
    };
    let mut pdus = found.pdus;
    pdus.sort_by(|first, second| {
        first
            .depth
            .cmp(&second.depth)
            .then_with(|| first.event_id.cmp(&second.event_id))
    });
    let batch = Batch {
        matrix,
        version,
        destinations: &destinations,
    };
    let persisted = persist_all(state, &batch, &pdus).await;
    info!(
        room_id,
        server = %found.server,
        fetched = pdus.len(),
        persisted,
        "backfilled a room"
    );
    Ok(Outcome {
        fetched: pdus.len(),
        persisted,
        waited: false,
    })
}

/// Fetches older history of `room_id` from the room's other servers and persists it.
///
/// Does nothing when Matrix or federation is off, the room is unknown, or no
/// event of it is missing its prevs. When a backfill of the room is already
/// running this waits for it to finish and reports [`Outcome::waited`]; the
/// events it brought are in the database then. A server that cannot be
/// reached, or whose events do not verify, costs a log line, not an error.
///
/// # Errors
///
/// [`AppError`] when the database fails or the room's version is unusable.
pub async fn backfill_room(state: &AppState, room_id: &str) -> AppResult<Outcome> {
    let Some(matrix) = state.matrix.as_deref() else {
        return Ok(Outcome::default());
    };
    if !state.config.matrix.federation.get() {
        return Ok(Outcome::default());
    }
    let Some(_claim) = matrix.backfills.try_claim(room_id) else {
        matrix.backfills.wait_idle(room_id).await;
        return Ok(Outcome {
            waited: true,
            ..Outcome::default()
        });
    };
    let Some(_permit) = matrix.backfills.permit().await else {
        return Ok(Outcome::default());
    };
    fetch_and_persist(state, matrix, room_id).await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::models::matrix_event::{self, NewMatrixEvent, Promotion};

    /// The room the test stores events in.
    const ROOM: &str = "!extremities:example.test";

    /// Stores `id` following `prev`, as an outlier or not.
    async fn put(db: &PgPool, id: &str, prev: &str, outlier: bool) {
        let body = json!({"type": "m.room.message", "content": {}});
        let prevs = [prev.to_owned()];
        let new = NewMatrixEvent {
            event_id: id,
            room_id: ROOM,
            kind: "m.room.message",
            state_key: None,
            sender: "@alice:example.test",
            origin_server_ts: 1,
            depth: 1,
            topological_ordering: 1,
            json: &body,
            outlier,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &prevs,
            auth_events: &[],
        };
        let mut conn = db.acquire().await.expect("a connection");
        let stored = matrix_event::insert(&mut conn, &new)
            .await
            .expect("the event inserts");
        assert!(stored.is_some(), "{id} is new");
    }

    #[tokio::test]
    async fn a_prev_held_only_as_an_outlier_is_missing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        put(pool, "$older", "$oldest", true).await;
        put(pool, "$prev", "$older", true).await;
        put(pool, "$join", "$prev", false).await;

        let before = backward_extremities(pool, ROOM).await.expect("reads");
        let promotion = Promotion {
            event_id: "$prev",
            rejected_reason: None,
            soft_failed: false,
            topological_ordering: 1,
            backfilled: true,
        };
        let mut conn = pool.acquire().await.expect("a connection");
        let promoted = matrix_event::promote_outlier(&mut conn, &promotion)
            .await
            .expect("the promotion runs");
        let after = backward_extremities(pool, ROOM).await.expect("reads");

        assert_eq!(before, ["$join"], "the join's prev is only an outlier");
        assert!(promoted.is_some(), "the prev is promoted");
        assert_eq!(after, ["$prev"], "now the prev's own prev is missing");
    }
}
