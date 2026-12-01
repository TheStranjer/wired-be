//! Matrix event storage and the persist pipeline.
//!
//! Holds the event builder ([`builder`]: it picks `prev_events`, `depth` and
//! `auth_events`, then hashes, signs and names the event), its clock
//! ([`clock`]), and the history-visibility filter ([`visibility`]) every
//! event-returning endpoint applies. The event graph tables' access lives in
//! [`crate::models::matrix_event`]; the pipeline that checks, authorises and
//! persists an event is [`context`] (the state before a new event), [`check`]
//! (the three authorisation checks and their verdict) and [`persist`] (the
//! entry point that runs them, writes the event and wakes the waiters).
//! [`redaction`] holds the rules of who may redact what, which the pipeline
//! applies when it stores a redaction.

pub mod aggregations;
pub mod auth_select;
pub mod builder;
pub mod check;
pub mod client_format;
pub mod clock;
pub mod context;
pub mod persist;
pub mod redaction;
pub mod render;
pub mod state_context;
pub mod visibility;
