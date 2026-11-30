//! Federation invite endpoints.
//!
//! Will hold `PUT /v2/invite/{roomId}/{eventId}`: an invite for a local user
//! to a room on another server. It must refuse a server the room's ACL
//! denies with [`acl::require`](super::acl::require).

use axum::Router;

use crate::state::AppState;

/// The invites area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
