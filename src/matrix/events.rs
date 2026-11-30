//! Matrix event storage and the persist pipeline.
//!
//! Holds the event builder ([`builder`]: it picks `prev_events`, `depth` and
//! `auth_events`, then hashes, signs and names the event), its clock
//! ([`clock`]), and the history-visibility filter ([`visibility`]) every
//! event-returning endpoint applies. The event graph tables' access lives in
//! [`crate::models::matrix_event`]; the pipeline that checks, authorises and
//! persists an event will join this module: [`context`] (the state before a
//! new event) and [`check`] (the three authorisation checks and their verdict).

pub mod auth_select;
pub mod builder;
pub mod check;
pub mod client_format;
pub mod clock;
pub mod context;
pub mod render;
pub mod visibility;
