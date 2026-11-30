//! Matrix ephemeral data: the events that describe a moment, not a room's history.
//!
//! [`presence`] holds the presence of local users: its states, the idle and
//! sync timeouts, the sweep that applies them and the changes `/sync` reads.
//! [`typing`] holds typing notifications. Read receipts and the fully-read marker
//! are in [`receipts`].

#[cfg(test)]
pub mod fixtures;
pub mod presence;
pub mod receipts;
pub mod typing;
