//! Matrix event storage and the persist pipeline.
//!
//! Holds the event builder ([`builder`]: it picks `prev_events`, `depth` and
//! `auth_events`, then hashes, signs and names the event) and its clock
//! ([`clock`]). The event graph tables' access lives in
//! [`crate::models::matrix_event`]; the pipeline that checks, authorises and
//! persists an event will join this module.

pub mod auth_select;
pub mod builder;
pub mod client_format;
pub mod clock;
