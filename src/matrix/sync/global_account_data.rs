//! The global `account_data` events of a sync response.
//!
//! Empty until it is built; the other sections do not depend on it.

use serde_json::Value;

use super::context::SyncContext;

/// The global `account_data` events: empty until they are synced.
#[must_use]
pub const fn build_global_account_data(_ctx: &SyncContext<'_>) -> Vec<Value> {
    Vec::new()
}
