//! Matrix push notifications.
//!
//! Will hold the push rule store and pushers. [`rules`] builds a user's
//! ruleset and [`evaluate`] runs an event against the rulesets of a room's
//! local members.

pub mod evaluate;
pub mod rules;
