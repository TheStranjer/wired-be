//! Matrix event storage and the persist pipeline.
//!
//! Will hold the event graph tables' access, the event builder (hashing,
//! signing, event IDs), and the pipeline that checks, authorises and persists
//! an event, and the history-visibility filter every event-returning endpoint
//! applies.

pub mod client_format;
pub mod visibility;
