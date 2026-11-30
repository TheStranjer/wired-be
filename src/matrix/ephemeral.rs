//! Ephemeral events: state that is delivered through `/sync` and never stored
//! as a room event.
//!
//! Typing notifications are in [`typing`]; read receipts and presence will
//! join them.

pub mod typing;
