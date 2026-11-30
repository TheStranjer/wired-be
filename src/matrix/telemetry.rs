//! Structured log lines for the Matrix event pipeline.
//!
//! Every outcome of the pipeline (`compute_context`, `check_event`,
//! `resolve_state`, `persist_event`) is one `tracing` event with the target
//! [`TARGET`] and fixed field names, so a log reader can group and count them.
//! The fields are listed in the "Logs" section of `docs/MATRIX.md`; new code
//! reuses them rather than inventing names.
//!
//! The helpers take identifiers, counts and reasons only. Event content,
//! tokens and keys have no parameter to travel in, so none can be logged by
//! mistake.

use std::time::Instant;

use tracing::Level;

use super::{events::check::Verdict, state::resolve::ResolveError};
use crate::error::AppError;

#[cfg(test)]
pub mod capture;
#[cfg(test)]
mod tests;

/// The `tracing` target of every Matrix pipeline log line.
pub const TARGET: &str = "wired::matrix";

/// What happened to an event, as logged in the `outcome` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventOutcome {
    /// The event passed every check and was stored.
    Accepted,
    /// The event failed an authorisation check and was stored with a reason.
    Rejected,
    /// The event failed only the check against the current state.
    SoftFailed,
    /// The event was already stored; nothing changed.
    Duplicate,
}

impl EventOutcome {
    /// The value of the `outcome` field: `accepted`, `rejected`, `soft_failed` or `duplicate`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::SoftFailed => "soft_failed",
            Self::Duplicate => "duplicate",
        }
    }
}

impl From<&Verdict> for EventOutcome {
    fn from(verdict: &Verdict) -> Self {
        match verdict {
            Verdict::Accepted => Self::Accepted,
            Verdict::Rejected { .. } => Self::Rejected,
            Verdict::SoftFailed { .. } => Self::SoftFailed,
        }
    }
}

/// The fields of an [`event_persisted`] line.
#[derive(Clone, Copy, Debug)]
pub struct PersistedEvent<'a> {
    /// The room the event is in.
    pub room_id: &'a str,
    /// The event ID.
    pub event_id: &'a str,
    /// The event type, such as `m.room.message`.
    pub event_type: &'a str,
    /// The sending user.
    pub sender: &'a str,
    /// The server the event came from; see [`origin_of`].
    pub origin: &'a str,
    /// What happened to the event.
    pub outcome: EventOutcome,
    /// Why the event is rejected or soft-failed; logged as an empty string otherwise.
    pub reason: Option<&'a str>,
    /// Milliseconds the pipeline took, see [`elapsed_ms`].
    pub elapsed_ms: u64,
}

/// Logs one `event_persisted` line with the fields of `event`.
///
/// The levels are info for an accepted event, warn for a rejected or
/// soft-failed one, and debug for a duplicate.
macro_rules! emit_event_persisted {
    ($level:expr, $event:expr) => {
        tracing::event!(
            target: TARGET,
            $level,
            room_id = %$event.room_id,
            event_id = %$event.event_id,
            event_type = %$event.event_type,
            sender = %$event.sender,
            origin = %$event.origin,
            outcome = $event.outcome.as_str(),
            reason = %$event.reason.unwrap_or_default(),
            elapsed_ms = $event.elapsed_ms,
            "event_persisted"
        )
    };
}

/// Logs the outcome of persisting an event.
///
/// Fields: `room_id`, `event_id`, `event_type`, `sender`, `origin`,
/// `outcome` (`accepted`, `rejected`, `soft_failed` or `duplicate`), `reason`
/// and `elapsed_ms`. Info for accepted, warn for rejected and soft-failed,
/// debug for a duplicate.
pub fn event_persisted(event: &PersistedEvent<'_>) {
    match event.outcome {
        EventOutcome::Accepted => emit_event_persisted!(Level::INFO, event),
        EventOutcome::Rejected | EventOutcome::SoftFailed => {
            emit_event_persisted!(Level::WARN, event);
        }
        EventOutcome::Duplicate => emit_event_persisted!(Level::DEBUG, event),
    }
}

/// Logs a finished state resolution at info level.
///
/// Fields: `room_id`, `inputs` (the number of states merged), `conflicted`
/// (the number of conflicted state keys) and `elapsed_ms`.
pub fn state_resolved(room_id: &str, inputs: usize, conflicted: usize, elapsed_ms: u64) {
    tracing::event!(
        target: TARGET,
        Level::INFO,
        room_id = %room_id,
        inputs,
        conflicted,
        elapsed_ms,
        "state_resolved"
    );
}

/// Logs a state resolution that failed, at warn level.
///
/// Fields: `room_id`, `inputs`, `conflicted`, `elapsed_ms` and `error`.
pub fn state_resolution_failed(
    room_id: &str,
    inputs: usize,
    conflicted: usize,
    elapsed_ms: u64,
    error: &ResolveError,
) {
    tracing::event!(
        target: TARGET,
        Level::WARN,
        room_id = %room_id,
        inputs,
        conflicted,
        elapsed_ms,
        error = %error,
        "state_resolution_failed"
    );
}

/// Logs an event whose prev events have no usable state, at info level.
///
/// Fields: `room_id`, `event_id` and `missing`, the comma-separated IDs of the
/// prev events that are unknown, outliers or without stored state.
pub fn missing_prev_state(room_id: &str, event_id: &str, missing: &[String]) {
    tracing::event!(
        target: TARGET,
        Level::INFO,
        room_id = %room_id,
        event_id = %event_id,
        missing = %missing.join(","),
        "missing_prev_state"
    );
}

/// Logs that the waiters of a persisted event could not be worked out, at warn level.
///
/// Fields: `room_id`, `event_id` and `error`.
pub fn wakeup_failed(room_id: &str, event_id: &str, error: &AppError) {
    tracing::event!(
        target: TARGET,
        Level::WARN,
        room_id = %room_id,
        event_id = %event_id,
        error = %error,
        "wakeup_failed"
    );
}

/// The whole milliseconds since `started`, for the `elapsed_ms` field.
#[must_use]
pub fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The server an event came from, as far as its sender says: the part of the user ID after the colon.
///
/// Empty when `sender` is not a user ID. Federation, which knows the server
/// that really delivered the event, may log its own value in `origin`.
#[must_use]
pub fn origin_of(sender: &str) -> &str {
    sender.split_once(':').map_or("", |(_, server)| server)
}
