//! The `device_lists` section of a sync response.
//!
//! An incremental sync reports the users whose device lists changed since the
//! client's position, or who newly share a room with it, in `changed`, and
//! the users who no longer share a room in `left`. An initial sync has no
//! earlier state to differ from, so it reports nothing.

use serde_json::{Value, json};

use super::context::SyncContext;
use crate::matrix::{e2ee::device_list::device_list_changes, error::MatrixError};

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

/// The `device_lists` section: what changed between `ctx.since` and `ctx.now`.
///
/// # Errors
///
/// `M_UNKNOWN` (500) on a database failure.
pub async fn build_device_lists(ctx: &SyncContext<'_>) -> Result<DeviceLists, MatrixError> {
    let Some(since) = ctx.since else {
        return Ok(DeviceLists::default());
    };
    if ctx.now.rooms <= since.rooms && ctx.now.device_lists <= since.device_lists {
        return Ok(DeviceLists::default());
    }
    let changes = device_list_changes(&ctx.state.db, ctx.user_id, since, ctx.now).await?;
    Ok(DeviceLists {
        changed: changes.changed.into_iter().collect(),
        left: changes.left.into_iter().collect(),
    })
}
