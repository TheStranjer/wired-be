//! Matrix push notifications.
//!
//! Will hold the push rule store and pushers. [`rules`] builds a user's
//! ruleset, [`evaluate`] runs an event against the rulesets of a room's
//! local members and [`validate`] checks the actions a client sets on a rule.
//! [`actions`] records, in the background, which events notify which users.

pub mod actions;
pub mod evaluate;
pub mod rules;
pub mod validate;
