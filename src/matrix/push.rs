//! Matrix push notifications.
//!
//! Will hold the push rule store, pushers and the evaluation of an event
//! against a user's rules. [`rules`] builds a user's ruleset and
//! [`validate`] checks the actions a client sets on a rule.

pub mod rules;
pub mod validate;
