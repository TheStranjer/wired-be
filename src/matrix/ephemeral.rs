//! Matrix ephemeral events: what `/sync` delivers in a room's `ephemeral` section.
//!
//! Read receipts and the fully-read marker are in [`receipts`]; typing
//! notifications and presence will join them.

#[cfg(test)]
pub mod fixtures;
pub mod receipts;
