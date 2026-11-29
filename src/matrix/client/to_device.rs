//! Client API to-device messaging endpoints.
//!
//! Will hold `PUT /sendToDevice/{eventType}/{txnId}`; the queue a device
//! drains through `/sync` is stored by [`crate::matrix::e2ee`].

use axum::Router;

use crate::state::AppState;

/// The to-device area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
