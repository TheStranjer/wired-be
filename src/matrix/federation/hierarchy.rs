//! Federation space hierarchy endpoints.
//!
//! The inbound `GET /v1/hierarchy/{roomId}` (module `inbound`) answers one
//! room of a space tree for another server: the room's summary, the summaries
//! of its children that server may see, and the children it may not. The
//! summaries are those of the client hierarchy endpoint, and the visibility
//! rules take the requesting server into account.
//!
//! The outbound [`fetch_remote_hierarchy`] (module `outbound`) is what that
//! client endpoint calls for a child this server is not in: it asks the
//! servers of the link, and keeps what they give for five minutes
//! ([`HierarchyCache`]).
//!
//! Spec: Server-Server API, `GET /hierarchy/{roomId}`.

mod cache;
mod inbound;
#[cfg(test)]
pub mod mock;
mod outbound;

use axum::{Router, routing::get};

use crate::state::AppState;

pub use self::{
    cache::{HierarchyCache, Known, TTL_MS},
    outbound::fetch_remote_hierarchy,
};

/// The hierarchy area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v1/hierarchy/{room_id}", get(inbound::hierarchy))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The router builds with its route.
    #[test]
    fn the_router_builds() {
        let _router: Router<AppState> = router();
    }
}
