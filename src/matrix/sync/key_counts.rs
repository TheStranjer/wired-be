//! The `device_one_time_keys_count` and `device_unused_fallback_key_types` of a sync response.
//!
//! Both are sent on every sync, so a client learns when its pool of one-time
//! keys runs low or its fallback key was used, and uploads more.

use std::collections::BTreeMap;

use serde_json::Value;

use super::context::SyncContext;
use crate::matrix::{
    e2ee::keys::{one_time_key_counts, unused_fallback_key_types},
    error::MatrixError,
};

/// What the server holds of the requesting device's one-time and fallback keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyCounts {
    /// The unclaimed one-time keys per algorithm; an algorithm with none is absent.
    pub one_time: BTreeMap<String, i64>,
    /// The algorithms whose fallback key has not been used.
    pub unused_fallback: Vec<String>,
}

impl KeyCounts {
    /// The `device_one_time_keys_count` object of the response.
    #[must_use]
    pub fn one_time_json(&self) -> Value {
        Value::from_iter(self.one_time.clone())
    }

    /// The `device_unused_fallback_key_types` list of the response.
    #[must_use]
    pub fn unused_fallback_json(&self) -> Value {
        Value::from(self.unused_fallback.clone())
    }
}

/// The key counts of the requesting device.
///
/// # Errors
///
/// `M_UNKNOWN` (500) on a database failure.
pub async fn build_key_counts(ctx: &SyncContext<'_>) -> Result<KeyCounts, MatrixError> {
    let one_time = one_time_key_counts(&ctx.state.db, ctx.user, ctx.device_id).await?;
    let unused_fallback = unused_fallback_key_types(&ctx.state.db, ctx.user, ctx.device_id).await?;
    Ok(KeyCounts {
        one_time,
        unused_fallback,
    })
}
