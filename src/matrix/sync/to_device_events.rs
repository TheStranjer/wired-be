//! The `to_device` events of a sync response.
//!
//! Empty until it is built; the other sections do not depend on it.

use serde_json::Value;

use super::context::SyncContext;

/// The `to_device` events: empty until they are synced.
#[must_use]
pub const fn build_to_device_events(_ctx: &SyncContext<'_>) -> Vec<Value> {
    Vec::new()
}
