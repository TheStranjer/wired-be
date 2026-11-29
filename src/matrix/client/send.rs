//! Client API event sending endpoints.
//!
//! Will hold `PUT /rooms/{roomId}/send/{eventType}/{txnId}` and
//! `/rooms/{roomId}/redact/{eventId}/{txnId}`, with transaction-ID
//! idempotency.

use axum::Router;

use crate::state::AppState;

/// The send area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
