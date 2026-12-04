//! The [`PduHandler`] that checks the PDUs other servers push and persists them.
//!
//! For each PDU, in order (Server-Server API, "Checks performed on receipt of
//! a PDU"):
//!
//! 1. The room must be known and this server in it, and the room's server
//!    ACL must let the origin take part (else the PDU is dropped, "server
//!    ACL"). The one PDU taken for a room this server is not in is the
//!    rescission of a local user's invite (see `rescission`): it goes through
//!    steps 2 and 3 and is stored as an outlier, with nothing fetched.
//! 2. The format must fit the room version.
//! 3. The signatures must verify (the sender's server, and any other signer
//!    the room version requires): a failure drops the PDU. A content hash
//!    that does not match keeps the PDU in its redacted form.
//! 4. Prev events this server lacks are asked for once, with
//!    `get_missing_events` of the origin (`latest_events` is the PDU itself),
//!    and what it returns is persisted. If prevs of the PDU are still missing
//!    after that, the PDU is refused (`missing_prev_events`), with no state
//!    fetched for it, as Synapse does.
//! 5. Auth events this server lacks are fetched from the origin, as outliers.
//! 6. [`persist_event`](crate::matrix::events::persist::persist_event) runs the auth checks and stores the PDU: rejected, or
//!    soft-failed, as the checks decide. In a room whose state is partial
//!    (see `partial`), a PDU the checks would reject is held back instead and
//!    reprocessed once the state is complete.
//!
//! The events fetched in step 4 go through the same steps, except that their
//! own missing prevs are filled from the room state at them, fetched from the
//! origin, never with another `get_missing_events`; they are refused only
//! when that state cannot be fetched. PDUs of one room are handled one at a
//! time, so filling a gap does not race another PDU of the room. Each PDU is
//! logged once, with its `room_id`, `event_id`, `origin`, `outcome`, `reason`
//! and the number of events `fetched` for it.
//!
//! The answer to the sender is Synapse's: `{"error": ...}` only for a PDU
//! that fails before step 4 (the server ACL, the format, the signatures), and
//! `{}` for every later ending, which Synapse reaches in the background. A
//! PDU of a room this server is not in, or of a room version it does not
//! support, is left out of the answer.
//!
//! Reference: Synapse `federation_event.py` (`on_receive_pdu`,
//! `_process_pulled_events`, `_get_missing_events_for_pdu`,
//! `_compute_event_context_with_maybe_missing_prevs`) and
//! `federation_server.py` (`_handle_pdus_in_txn`, `_handle_received_pdu`).

mod format;
mod gap;
mod partial;
mod rescission;

#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures::future::BoxFuture;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tracing::{info, warn};

use super::pdu::{PduHandler, PduOutcome};
use crate::{
    error::{AppError, AppResult},
    matrix::{
        events::{
            builder::Pdu,
            check::Verdict,
            context::EventContext,
            persist::{PersistOptions, PersistOutcome, persist_with_context},
        },
        room_version::{SupportedRoomVersion, event_id_for},
        signing::to_canonical_object,
        state::StateMap,
        state_handle::MatrixState,
    },
    models::{matrix_event, matrix_room_state},
    state::AppState,
};

/// How the prev events a PDU lacks may be fetched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fetching {
    /// A PDU the origin sent: ask for the events in between, then refuse it if prevs stay missing.
    Gap,
    /// An event fetched for a PDU: go straight to the state at its missing prevs.
    StateOnly,
}

/// Why a PDU of a server the room's ACL denies is dropped.
const SERVER_ACL_REASON: &str = "server ACL";

/// What the sender of a PDU is told of it in the answer to the transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Told {
    /// `{}`: the PDU got past the checks made before it is processed.
    Nothing,
    /// `{"error": reason}`: the PDU failed the server ACL, the format or the signatures.
    Error,
    /// Nothing at all: the PDU is left out of the answer.
    Omitted,
}

/// How handling a PDU ended: what is logged, and what the sender is told.
#[derive(Debug)]
struct Ended {
    /// The outcome, as logged: `accepted`, `soft_failed`, `rejected`, `dropped`, ...
    outcome: &'static str,
    /// Why, for the log, and for the sender when it is told an error; empty for an accepted PDU.
    reason: String,
    /// What the sender is told.
    told: Told,
}

/// How a PDU of a room is taken, with the room's version.
#[derive(Clone, Copy, Debug)]
enum Route {
    /// This server is in the room.
    Joined(SupportedRoomVersion),
    /// This server is not in the room, and the PDU rescinds a local user's invite.
    Rescission(SupportedRoomVersion),
}

impl Route {
    /// The version of the room.
    const fn version(self) -> SupportedRoomVersion {
        match self {
            Self::Joined(version) | Self::Rescission(version) => version,
        }
    }
}

/// `Ok` when the PDU is in (stored now, or before), `Err` when it is refused.
type Handled = Result<Ended, Ended>;

/// An ending with `outcome` and `reason`, after which the sender is told `{}`.
fn ended(outcome: &'static str, reason: &str) -> Ended {
    Ended {
        outcome,
        reason: reason.to_owned(),
        told: Told::Nothing,
    }
}

/// An ending before the PDU is processed, which the sender is told as an error.
fn refused_early(outcome: &'static str, reason: &str) -> Ended {
    Ended {
        told: Told::Error,
        ..ended(outcome, reason)
    }
}

/// An ending that leaves the PDU out of the answer.
fn omitted(outcome: &'static str, reason: &str) -> Ended {
    Ended {
        told: Told::Omitted,
        ..ended(outcome, reason)
    }
}

/// The outcome of a PDU for a room this server is not in.
const NOT_IN_ROOM: &str = "not_in_room";

/// The ending of a PDU for a room this server is not in.
fn not_in_room() -> Ended {
    omitted(NOT_IN_ROOM, "not in room")
}

/// The ending of a PDU of a room whose version this server does not support.
fn unsupported_version() -> Ended {
    omitted("unsupported_version", "the room has an unsupported version")
}

/// The ending of a server fault, which is logged and not told to the sender.
fn internal(error: &AppError) -> Ended {
    warn!(%error, "handling a received PDU failed");
    ended("error", "internal error")
}

/// `result`, with a failure turned into the ending of a server fault.
fn read<T>(result: AppResult<T>) -> Result<T, Ended> {
    result.map_err(|error| internal(&error))
}

/// What handling one PDU shares across its steps.
struct Ctx<'a> {
    /// The application state, for the database and the persist pipeline.
    state: &'a AppState,
    /// The Matrix components: signing key, key ring and federation client.
    matrix: &'a MatrixState,
    /// The servers fetches go to: the origin of the PDU.
    destinations: Vec<String>,
    /// The server that sent the transaction holding the PDU.
    origin: &'a str,
    /// The room of the PDU.
    room_id: &'a str,
    /// The version of the room.
    version: SupportedRoomVersion,
    /// How many events were fetched from the origin for the PDU.
    fetched: AtomicUsize,
}

impl Ctx<'_> {
    /// Adds `count` to the events fetched.
    fn count(&self, count: usize) {
        let _previous = self.fetched.fetch_add(count, Ordering::Relaxed);
    }

    /// How many events were fetched so far.
    fn fetched(&self) -> usize {
        self.fetched.load(Ordering::Relaxed)
    }

    /// Whether the room's server ACL lets the origin of the PDU take part.
    async fn origin_allowed(&self) -> bool {
        self.matrix
            .acls
            .server_allowed(&self.state.db, self.room_id, self.origin)
            .await
    }
}

/// The lock of one room.
type RoomLock = Arc<AsyncMutex<()>>;

/// One lock per room, so the PDUs of a room are handled one at a time.
#[derive(Debug, Default)]
struct RoomLocks {
    /// The lock of each room that has been locked and may still be.
    rooms: Mutex<HashMap<String, RoomLock>>,
}

impl RoomLocks {
    /// Waits for the lock of `room_id` and holds it until the guard is dropped.
    async fn lock(&self, room_id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut rooms = self.rooms.lock().unwrap_or_else(PoisonError::into_inner);
            rooms.retain(|_, lock| Arc::strong_count(lock) > 1);
            Arc::clone(rooms.entry(room_id.to_owned()).or_default())
        };
        lock.lock_owned().await
    }
}

/// Checks the PDUs of other servers, fills the gaps before them and persists them.
///
/// See the [module docs](self) for the steps.
#[derive(Debug, Default)]
pub struct ReceivingPduHandler {
    /// Serialises the PDUs of one room.
    locks: RoomLocks,
}

impl PduHandler for ReceivingPduHandler {
    fn handle_pdu<'a>(
        &'a self,
        state: &'a AppState,
        origin: &'a str,
        pdu: &'a Value,
    ) -> BoxFuture<'a, Option<PduOutcome>> {
        Box::pin(self.receive(state, origin, pdu))
    }
}

impl ReceivingPduHandler {
    /// Handles `raw`, which `origin` sent, and logs how it ended.
    ///
    /// `None` when the PDU has no event ID, is of a room this server is not
    /// in or does not support, or Matrix is not running.
    async fn receive(&self, state: &AppState, origin: &str, raw: &Value) -> Option<PduOutcome> {
        let matrix = state.matrix.as_deref()?;
        let object = to_canonical_object(raw).ok()?;
        let room_id = raw
            .get("room_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let route = route_of(state, matrix, room_id, raw).await;
        let version = route
            .as_ref()
            .ok()
            .copied()
            .map_or(SupportedRoomVersion::DEFAULT, Route::version);
        let event_id = event_id_for(&object, version).ok()?;
        let ctx = Ctx {
            state,
            matrix,
            destinations: vec![origin.to_owned()],
            origin,
            room_id,
            version,
            fetched: AtomicUsize::new(0),
        };
        let handled = match route {
            Ok(route) => self.locked(&ctx, route, raw).await,
            Err(refusal) => Err(refusal),
        };
        let (Ok(done) | Err(done)) = &handled;
        info!(
            room_id,
            %event_id,
            origin,
            outcome = done.outcome,
            reason = %done.reason,
            fetched = ctx.fetched(),
            "handled a received PDU"
        );
        let result = match done.told {
            Told::Nothing => Ok(()),
            Told::Error => Err(done.reason.clone()),
            Told::Omitted => return None,
        };
        Some(PduOutcome { event_id, result })
    }

    /// Handles `raw` of a known room, holding the room's lock.
    async fn locked(&self, ctx: &Ctx<'_>, route: Route, raw: &Value) -> Handled {
        let room = self.locks.lock(ctx.room_id).await;
        let handled = if ctx.origin_allowed().await {
            match route {
                Route::Joined(_) => process(ctx, raw).await,
                Route::Rescission(_) => rescission::process(ctx, raw).await,
            }
        } else {
            Err(refused_early("dropped", SERVER_ACL_REASON))
        };
        drop(room);
        handled
    }
}

/// How `raw`, a PDU of the room `room_id`, is taken, or why it is not.
async fn route_of(
    state: &AppState,
    matrix: &MatrixState,
    room_id: &str,
    raw: &Value,
) -> Result<Route, Ended> {
    match known_room(state, matrix, room_id).await {
        Ok(version) => Ok(Route::Joined(version)),
        Err(refusal) if refusal.outcome == NOT_IN_ROOM => {
            rescission::candidate(state, matrix, room_id, raw)
                .await?
                .map(Route::Rescission)
                .ok_or(refusal)
        }
        Err(refusal) => Err(refusal),
    }
}

/// The version of the room `room_id`, when it is known and this server is in it.
async fn known_room(
    state: &AppState,
    matrix: &MatrixState,
    room_id: &str,
) -> Result<SupportedRoomVersion, Ended> {
    if room_id.is_empty() {
        return Err(not_in_room());
    }
    let Some(version) = read(matrix_room_state::room_version(&state.db, room_id).await)? else {
        return Err(not_in_room());
    };
    let servers = read(matrix_room_state::joined_servers(&state.db, room_id).await)?;
    if !servers.contains(&matrix.signing_key.server_name) {
        return Err(not_in_room());
    }
    SupportedRoomVersion::parse(&version).map_err(|_unsupported| unsupported_version())
}

/// Steps 2 and 3: `raw` as a PDU of the right format whose signatures verify.
async fn verified(ctx: &Ctx<'_>, raw: &Value) -> Result<Pdu, Ended> {
    format::validate(raw, ctx.version).map_err(|reason| refused_early("invalid", &reason))?;
    ctx.matrix
        .fetcher()
        .verify_pdu(raw, ctx.version)
        .await
        .map_err(|error| refused_early("dropped", &error.to_string()))
}

/// Steps 2 and 3 for `raw`, then the rest of the way.
async fn process(ctx: &Ctx<'_>, raw: &Value) -> Handled {
    let pdu = verified(ctx, raw).await?;
    accept(ctx, pdu, Fetching::Gap).await
}

/// Steps 4 to 6 for the verified `pdu`; `fetching` says how its missing prevs may be fetched.
fn accept<'a>(ctx: &'a Ctx<'a>, pdu: Pdu, fetching: Fetching) -> BoxFuture<'a, Handled> {
    Box::pin(async move {
        if is_stored(ctx, &pdu.event_id).await? {
            return Ok(ended("already_known", ""));
        }
        let state_before = gap::fill_prevs(ctx, &pdu, fetching).await?;
        gap::fill_auth(ctx, &pdu).await?;
        persist(ctx, &pdu, state_before).await
    })
}

/// Whether the event is stored as a regular event, so there is nothing to do for it.
async fn is_stored(ctx: &Ctx<'_>, event_id: &str) -> Result<bool, Ended> {
    let stored = read(matrix_event::get(&ctx.state.db, event_id).await)?;
    Ok(stored.is_some_and(|event| !event.outlier))
}

/// Step 6: persists `pdu`, in the state fetched for it when it has one.
async fn persist(ctx: &Ctx<'_>, pdu: &Pdu, state_before: Option<StateMap>) -> Handled {
    if let Some(held) = partial::hold_back(ctx, pdu, state_before.as_ref()).await? {
        return Ok(held);
    }
    let opts = PersistOptions::default();
    let given = state_before.map(|state_before| EventContext {
        state_before,
        state_before_group: None,
        prev_state_groups: Vec::new(),
    });
    let stored = persist_with_context(ctx.state, ctx.version, pdu, opts, given).await;
    match stored {
        Ok(PersistOutcome::AlreadyKnown) => Ok(ended("already_known", "")),
        Ok(PersistOutcome::Persisted { verdict, .. }) => verdict_result(&verdict),
        Err(AppError::Conflict(reason)) => Err(ended("missing_prev_events", &reason)),
        Err(error) => Err(internal(&error)),
    }
}

/// The ending a stored PDU's verdict means: soft-failed is in, rejected is refused.
fn verdict_result(verdict: &Verdict) -> Handled {
    match verdict {
        Verdict::Accepted => Ok(ended("accepted", "")),
        Verdict::SoftFailed { reason } => Ok(ended("soft_failed", reason)),
        Verdict::Rejected { reason } => Err(ended("rejected", reason)),
    }
}
