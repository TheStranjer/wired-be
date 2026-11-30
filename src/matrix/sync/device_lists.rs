//! The `device_lists` section of a sync response.
//!
//! Empty until it is built; the other sections do not depend on it.

use serde_json::{Value, json};

use super::context::SyncContext;

/// The users whose device lists changed, and those who no longer share a room.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceLists {
    /// Users whose device lists changed since the last sync.
    pub changed: Vec<String>,
    /// Users the requester no longer shares an encrypted room with.
    pub left: Vec<String>,
}

impl DeviceLists {
    /// Whether nothing changed.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.left.is_empty()
    }

    /// The `device_lists` object of the response.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({"changed": self.changed, "left": self.left})
    }
}

/// The `device_lists` section: empty until device-list changes are synced.
#[must_use]
pub const fn build_device_lists(_ctx: &SyncContext<'_>) -> DeviceLists {
    DeviceLists {
        changed: Vec::new(),
        left: Vec::new(),
    }
}
