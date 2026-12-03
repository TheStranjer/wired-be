//! The persist pipeline's entry point: check an event, store it, wake the waiters.
//!
//! Every local send and every received federation event goes through
//! [`persist_event`], which runs the pipeline's steps in order:
//!
//! 1. [`compute_context`] gives the state before the event, and
//!    [`check_event`] decides whether it is accepted, rejected or
//!    soft-failed. An outlier has no prev state, so it is checked against the
//!    state its own `auth_events` make.
//! 2. [`write`] stores the event and every consequence in one transaction
//!    under a per-room advisory lock, so the events of one room persist one at
//!    a time across processes.
//!    A live event is evaluated against the local members' push rules before
//!    the transaction ([`evaluate_new_event`]), and the transaction stores its
//!    push actions, so `/sync` sees the event and its unread counts together. A
//!    failed evaluation is logged and the event is stored without them.
//!    The same transaction indexes the event's `m.relates_to` in
//!    `matrix_event_relations` (see the `relation` submodule).
//!    The same transaction applies redactions (see the `redact` submodule): a
//!    stored `m.room.redaction` marks its target `redacted_by`, or waits in
//!    `matrix_pending_redactions` until the target arrives.
//! 3. After the commit the room's joined local users, and the target of a
//!    membership event, are woken through the
//!    [`MatrixNotifier`](crate::matrix::sync::notifier::MatrixNotifier).
//!    For a join, step 5 runs first, so a woken `/sync` sees its changes.
//! 4. A live event sent by a local user is queued for the room's other
//!    servers (`fanout`), and so is a membership event another server sent
//!    through `send_join` or `send_leave` ([`Dispatch::OnBehalfOfSender`]), to
//!    every server but its sender's. An event with [`Dispatch::Withheld`] is
//!    not queued.
//!    A live event, local or remote, is also queued for the application
//!    services interested in it
//!    ([`appservice::push`](crate::matrix::appservice::push)).
//! 5. A live event that makes a user join the room updates the device lists
//!    (the `devices` submodule): the servers the join brings in learn a local
//!    joiner's devices, and a remote user who newly shares a room with a
//!    local user is refetched and reported as changed.
//!
//! An event that is already stored is [`PersistOutcome::AlreadyKnown`]; the
//! exception is an outlier persisted again as a regular event, which is
//! promoted in place and keeps its position, unless it arrives backfilled.
//! [`persist_with_context`] is the entry for an event whose prevs are not
//! stored: the caller gives the state before it. [`persist_with_partial_state`]
//! is that entry for a state known to be incomplete (our own join of a
//! partial-state room): the event is then checked against its own
//! `auth_events` only. Backfilled events, promoted ones included, take
//! negative stream positions and never change the extremities or the current
//! state.
//! Shape follows Synapse's `EventsPersistenceStorageController` and
//! `PersistEventsStore`.
//!
//! Every call that returns an outcome logs one `event_persisted` line through
//! [`telemetry`]; the outcome is accepted, rejected, soft-failed or
//! duplicate. A missing prev state logs `missing_prev_state` instead.
//!
//! The check against the room's current state (soft fail) runs before the
//! room lock is taken, as in Synapse; a concurrent persist in the room can
//! make it a moment stale. The extremities and the current state are read
//! under the lock, so they never are.

mod devices;
mod fanout;
mod redact;
mod relation;
mod write;

use std::{collections::BTreeSet, time::Instant};

use ruma::{CanonicalJsonValue, OwnedEventId, events::StateEventType};
use serde_json::Value;
use sqlx::PgPool;
use tracing::warn;

use super::{
    builder::Pdu,
    check::{IncomingPdu, Verdict, check_against_auth_events, check_event, implied_create},
    context::{ContextError, EventContext, compute_context},
};
use crate::{
    error::{AppError, AppResult},
    matrix::{
        appservice::push::{Subject, event_committed},
        push::{
            actions::{Evaluation, evaluate_new_event},
            evaluate::EventToEvaluate,
        },
        room_version::SupportedRoomVersion,
        state::StateMap,
        state_handle::MatrixState,
        sync::notifier::Wakeup,
        telemetry::{self, EventOutcome, PersistedEvent},
    },
    models::{matrix_event, matrix_room_state},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// How an event reaches the pipeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PersistOptions {
    /// The event is held without its place in the graph: it is checked against
    /// its own `auth_events` only and has no state, extremity or current-state
    /// effect.
    pub outlier: bool,
    /// The event comes from the past of the room: it gets a negative stream
    /// position, skips the soft-fail check and never changes the extremities
    /// or the current state.
    pub backfilled: bool,
    /// Who sends the event on to the room's other servers.
    pub dispatch: Dispatch,
}

/// Who sends a live event to the room's other servers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dispatch {
    /// This server sends the event when a local user sent it, and never otherwise.
    #[default]
    Local,
    /// This server sends the event to every server in the room except the
    /// sender's: it came through `send_join`, `send_leave` or `send_knock`.
    OnBehalfOfSender,
    /// Nobody here sends the event: the server that made it possible does.
    ///
    /// For our own join made through a remote resident server.
    Withheld,
}

/// What [`persist_event`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersistOutcome {
    /// The event was stored before; nothing changed.
    AlreadyKnown,
    /// The event was stored by this call.
    Persisted {
        /// The event ID.
        event_id: String,
        /// The event's position in the server's stream; negative if backfilled.
        stream_ordering: i64,
        /// What the checks decided; it is stored with the event.
        verdict: Verdict,
    },
}

/// Where the state before an event comes from, which also decides what it is checked against.
#[derive(Debug)]
enum Before {
    /// Computed from the event's prevs, or from its auth events for an outlier.
    Computed,
    /// Given by the caller; the event is checked against it.
    Given(EventContext),
    /// Given by the caller but incomplete; the event is checked against its auth events only.
    Partial(EventContext),
}

/// The fields of a PDU the pipeline stores and keys on.
#[derive(Clone, Copy, Debug)]
struct Fields<'a> {
    /// The event type.
    kind: &'a str,
    /// The state key; `None` for a non-state event.
    state_key: Option<&'a str>,
    /// The sending user.
    sender: &'a str,
    /// The `origin_server_ts`.
    origin_server_ts: i64,
}

/// Everything the write step knows about the event it persists.
struct Job<'a> {
    /// The application state, for the database.
    state: &'a AppState,
    /// The Matrix components: state resolution and the notifier.
    matrix: &'a MatrixState,
    /// The room version.
    version: SupportedRoomVersion,
    /// The event.
    pdu: &'a Pdu,
    /// The parsed event ID.
    event_id: &'a OwnedEventId,
    /// The PDU as JSON.
    json: &'a Value,
    /// The fields read out of `json`.
    fields: Fields<'a>,
    /// How the event arrived.
    opts: PersistOptions,
    /// The state before the event.
    context: &'a EventContext,
    /// What the checks decided.
    verdict: &'a Verdict,
}

impl Job<'_> {
    /// Whether the event moves the room: accepted, not an outlier, not backfilled.
    ///
    /// Only such an event becomes a forward extremity, changes the current
    /// state and wakes the waiters.
    const fn live(&self) -> bool {
        matches!(self.verdict, Verdict::Accepted) && !self.opts.outlier && !self.opts.backfilled
    }

    /// The reason the event is rejected, if it is.
    const fn rejection(&self) -> Option<&str> {
        match self.verdict {
            Verdict::Rejected { reason } => Some(reason.as_str()),
            Verdict::Accepted | Verdict::SoftFailed { .. } => None,
        }
    }

    /// Whether the event is soft-failed.
    const fn soft_failed(&self) -> bool {
        matches!(self.verdict, Verdict::SoftFailed { .. })
    }
}

/// A string field of a PDU.
fn text<'v>(json: &'v Value, name: &str) -> Option<&'v str> {
    json.get(name).and_then(Value::as_str)
}

/// The fields of `json` the pipeline needs.
fn fields_of(json: &Value) -> AppResult<Fields<'_>> {
    let missing = |name: &str| AppError::BadRequest(format!("the event has no valid `{name}`"));
    Ok(Fields {
        kind: text(json, "type").ok_or_else(|| missing("type"))?,
        state_key: text(json, "state_key"),
        sender: text(json, "sender").ok_or_else(|| missing("sender"))?,
        origin_server_ts: json
            .get("origin_server_ts")
            .and_then(Value::as_i64)
            .ok_or_else(|| missing("origin_server_ts"))?,
    })
}

/// The error a failed context computation becomes.
///
/// Missing prev state is a conflict: the caller may fetch the prevs and retry.
fn context_error(error: ContextError) -> AppError {
    match error {
        ContextError::MissingPrevState { .. } => AppError::Conflict(error.to_string()),
        ContextError::Resolve(source) => {
            AppError::Internal(format!("could not compute the event context: {source}"))
        }
        ContextError::Store(source) => source,
    }
}

/// The state an outlier is checked against: what its own auth events make.
///
/// An auth event that is not stored is simply absent, which check 1 reports
/// as a rejection.
async fn outlier_context(
    db: &PgPool,
    version: SupportedRoomVersion,
    pdu: &Pdu,
    incoming: &IncomingPdu<'_>,
) -> AppResult<EventContext> {
    let mut wanted = pdu.auth_events.clone();
    if let Some(create) = implied_create(version, incoming) {
        wanted.push(create.as_str().to_owned());
    }
    let mut state_before = StateMap::new();
    for row in matrix_event::get_many(db, &wanted).await? {
        let Some(state_key) = row.state_key else {
            continue;
        };
        let event_id = OwnedEventId::try_from(row.event_id.as_str()).map_err(|source| {
            AppError::Internal(format!(
                "stored event id {} is invalid: {source}",
                row.event_id
            ))
        })?;
        let _old: Option<OwnedEventId> = state_before.insert(
            (StateEventType::from(row.kind.as_str()), state_key),
            event_id,
        );
    }
    Ok(EventContext {
        state_before,
        state_before_group: None,
        prev_state_groups: Vec::new(),
    })
}

/// Whether `event_id` is stored in a way that makes persisting it again pointless.
///
/// A stored outlier does not count when the event now arrives as a regular one.
async fn is_known(db: &PgPool, event_id: &str, opts: PersistOptions) -> AppResult<bool> {
    let stored = matrix_event::get(db, event_id).await?;
    Ok(stored.is_some_and(|event| opts.outlier || !event.outlier))
}

/// Whether `user_id` belongs to the server `server`.
fn is_local(user_id: &str, server: &str) -> bool {
    user_id
        .split_once(':')
        .is_some_and(|(_, host)| host == server)
}

/// The wakeup for a persisted event: the room's joined local users and the target of a membership.
async fn wakeup_for(job: &Job<'_>) -> AppResult<Wakeup> {
    let server = job.matrix.signing_key.server_name.as_str();
    let joined = matrix_room_state::members(&job.state.db, &job.pdu.room_id, "join").await?;
    let mut users: BTreeSet<String> = joined
        .into_iter()
        .map(|member| member.user_id)
        .filter(|user| is_local(user, server))
        .collect();
    if job.fields.kind == MEMBER
        && let Some(target) = job.fields.state_key
        && is_local(target, server)
    {
        let _new: bool = users.insert(target.to_owned());
    }
    Ok(Wakeup {
        users: users.into_iter().collect(),
        rooms: Vec::new(),
    })
}

/// The push actions a live event is to be stored with; none for any other event.
///
/// A failed evaluation costs a log line and the event's push actions, never
/// the event.
async fn push_actions_of(job: &Job<'_>) -> Evaluation {
    if !job.live() {
        return Evaluation::default();
    }
    let server = job.matrix.signing_key.server_name.as_str();
    let event = EventToEvaluate {
        sender: job.fields.sender,
        json: job.json,
    };
    evaluate_new_event(&job.state.db, server, &job.pdu.room_id, event)
        .await
        .unwrap_or_else(|error| {
            warn!(
                room_id = %job.pdu.room_id,
                event_id = %job.pdu.event_id,
                %error,
                "push evaluation failed; storing the event without push actions"
            );
            Evaluation::default()
        })
}

/// Wakes the waiters of a committed event that moved the room.
///
/// A failure costs a log line: the event is stored either way, and a waiter
/// that was not woken still wakes when its timeout runs out.
async fn notify(job: &Job<'_>) {
    if !job.live() {
        return;
    }
    match wakeup_for(job).await {
        Ok(wakeup) => job.matrix.notifier.notify(wakeup),
        Err(error) => telemetry::wakeup_failed(&job.pdu.room_id, &job.pdu.event_id, &error),
    }
}

/// A string field of `pdu`'s JSON, or an empty string when it has none.
fn canonical_text<'p>(pdu: &'p Pdu, name: &str) -> &'p str {
    match pdu.json.get(name) {
        Some(CanonicalJsonValue::String(text)) => text.as_str(),
        _ => "",
    }
}

/// Logs what became of `pdu` as one `event_persisted` line.
///
/// The origin is the sender's server until federation passes the real one.
fn log_outcome(pdu: &Pdu, outcome: EventOutcome, reason: Option<&str>, started: Instant) {
    let sender = canonical_text(pdu, "sender");
    telemetry::event_persisted(&PersistedEvent {
        room_id: &pdu.room_id,
        event_id: &pdu.event_id,
        event_type: canonical_text(pdu, "type"),
        sender,
        origin: telemetry::origin_of(sender),
        outcome,
        reason,
        elapsed_ms: telemetry::elapsed_ms(started),
    });
}

/// Checks `pdu`, stores it with all its consequences and wakes the waiters.
///
/// `version` is the version of the room `pdu` is in. See the module docs for
/// the steps. Nothing is fetched: the signatures must be verified and the
/// auth events and prevs stored by the caller.
///
/// # Errors
///
/// [`AppError::Conflict`] when a prev event is unknown, an outlier or without
/// stored state, so the caller can fetch it and retry;
/// [`AppError::BadRequest`] when the PDU lacks a type, a sender or a
/// timestamp, or its event ID is invalid; [`AppError::Internal`] when Matrix
/// is not enabled or the state cannot be resolved; any database failure
/// arrives as [`AppError::Database`]. Nothing is stored on an error.
pub async fn persist_event(
    state: &AppState,
    version: SupportedRoomVersion,
    pdu: &Pdu,
    opts: PersistOptions,
) -> AppResult<PersistOutcome> {
    persist_with_context(state, version, pdu, opts, None).await
}

/// Checks `pdu`, stores it and wakes the waiters, with `given` as the state before it.
///
/// As [`persist_event`], except that a caller that already knows the state
/// before the event passes it as `given`, and the state is then not computed
/// from the event's prevs. Backfill uses this for the oldest events it
/// fetches, whose prevs this server has never seen: the state comes from the
/// server that sent them. With `None` this is [`persist_event`].
///
/// # Errors
///
/// As [`persist_event`].
pub async fn persist_with_context(
    state: &AppState,
    version: SupportedRoomVersion,
    pdu: &Pdu,
    opts: PersistOptions,
    given: Option<EventContext>,
) -> AppResult<PersistOutcome> {
    let before = given.map_or(Before::Computed, Before::Given);
    persist_from(state, version, pdu, opts, before).await
}

/// Persists `pdu` with `partial`, an incomplete state, as the state before it.
///
/// The event is checked against its own `auth_events` only: the rules would
/// refuse it for what `partial` lacks, such as the member who authorised a
/// restricted join. `partial` is still stored as the state before the event,
/// and the event moves the room like any other. For our own join of a room
/// whose members the resident server left out.
///
/// # Errors
///
/// As [`persist_event`].
pub async fn persist_with_partial_state(
    state: &AppState,
    version: SupportedRoomVersion,
    pdu: &Pdu,
    opts: PersistOptions,
    partial: EventContext,
) -> AppResult<PersistOutcome> {
    persist_from(state, version, pdu, opts, Before::Partial(partial)).await
}

/// The state before `pdu` as its `prev_events` make it.
async fn prev_context(
    db: &PgPool,
    matrix: &MatrixState,
    version: SupportedRoomVersion,
    pdu: &Pdu,
) -> AppResult<EventContext> {
    compute_context(
        db,
        &matrix.state_res_permits,
        version,
        &pdu.room_id,
        &pdu.prev_events,
    )
    .await
    .map_err(|error| {
        if let ContextError::MissingPrevState { event_ids } = &error {
            telemetry::missing_prev_state(&pdu.room_id, &pdu.event_id, event_ids);
        }
        context_error(error)
    })
}

/// The pipeline behind every `persist_*` entry; `before` says what the state before `pdu` is.
async fn persist_from(
    state: &AppState,
    version: SupportedRoomVersion,
    pdu: &Pdu,
    opts: PersistOptions,
    before: Before,
) -> AppResult<PersistOutcome> {
    let started = Instant::now();
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| AppError::Internal("Matrix is not enabled".to_owned()))?;
    if is_known(&state.db, &pdu.event_id, opts).await? {
        log_outcome(pdu, EventOutcome::Duplicate, None, started);
        return Ok(PersistOutcome::AlreadyKnown);
    }
    let event_id = OwnedEventId::try_from(pdu.event_id.as_str())
        .map_err(|source| AppError::BadRequest(format!("invalid event id: {source}")))?;
    let json = serde_json::to_value(&pdu.json)
        .map_err(|source| AppError::Internal(format!("the event is not JSON: {source}")))?;
    let incoming = IncomingPdu {
        event_id: &pdu.event_id,
        json: &json,
        outlier: opts.outlier || opts.backfilled,
    };
    let own_auth_only = matches!(before, Before::Partial(_));
    let context = match before {
        Before::Given(known) | Before::Partial(known) => known,
        Before::Computed if opts.outlier => {
            outlier_context(&state.db, version, pdu, &incoming).await?
        }
        Before::Computed => prev_context(&state.db, matrix, version, pdu).await?,
    };
    let verdict = if own_auth_only {
        check_against_auth_events(&state.db, version, &incoming).await?
    } else {
        check_event(&state.db, version, &incoming, &context).await?
    };
    let job = Job {
        state,
        matrix,
        version,
        pdu,
        event_id: &event_id,
        json: &json,
        fields: fields_of(&json)?,
        opts,
        context: &context,
        verdict: &verdict,
    };
    // Evaluated before the room lock is taken; boxed to keep this future small.
    let push_actions = Box::pin(push_actions_of(&job)).await;
    let Some(stream_ordering) = write::write(&job, &push_actions).await? else {
        log_outcome(pdu, EventOutcome::Duplicate, None, started);
        return Ok(PersistOutcome::AlreadyKnown);
    };
    log_outcome(pdu, EventOutcome::from(&verdict), verdict.reason(), started);
    // Before the wakeup: a `/sync` that sees a join must also see the change it records,
    // or its next one reports the joiner again.
    devices::after_join(&job).await;
    notify(&job).await;
    if job.live() {
        let subject = Subject {
            room_id: &pdu.room_id,
            event_id: &pdu.event_id,
            json: &json,
        };
        event_committed(state, &matrix.app_services, subject).await;
    }
    fanout::fan_out(&job).await;
    Ok(PersistOutcome::Persisted {
        event_id: pdu.event_id.clone(),
        stream_ordering,
        verdict,
    })
}
