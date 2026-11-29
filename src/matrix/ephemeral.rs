//! Matrix ephemeral data: the events that describe a moment, not a room's history.
//!
//! [`presence`] holds the presence of local users: its states, the idle and
//! sync timeouts, the sweep that applies them and the changes `/sync` reads.

pub mod presence;
