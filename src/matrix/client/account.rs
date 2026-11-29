//! Client API account endpoints.
//!
//! Will hold `/account/whoami`, password change, deactivation, and the
//! third-party identifier and availability checks.

use axum::Router;

use crate::state::AppState;

/// The account area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
