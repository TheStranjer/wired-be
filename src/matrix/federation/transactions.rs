//! Federation transaction endpoints.
//!
//! Will hold `PUT /v1/send/{txnId}`: the inbound events and ephemeral data
//! from another server, authenticated with `X-Matrix` signatures.

use axum::Router;

use crate::state::AppState;

/// The transactions area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
