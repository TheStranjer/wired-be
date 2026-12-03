//! The Matrix server-server API, mounted under `/_matrix/federation`.
//!
//! One submodule per API area, each with its own `router()`; this file merges
//! them all into the one [`router`] the Matrix root nests.

pub mod acl;
pub mod auth;
pub mod backfill;
pub mod client;
pub mod edu;
pub mod events;
pub mod fetch;
pub mod hierarchy;
pub mod invites;
pub mod joins;
pub mod keyring;
pub mod keys;
pub mod knocks;
pub mod leaves;
pub mod media;
pub mod partial_state;
pub mod public_rooms;
pub mod queries;
pub mod remote_join;
pub mod resolve;
pub mod sender;
pub mod transactions;
mod v1_wrap;
pub mod version;

use axum::Router;
use serde_json::Value;

use crate::state::AppState;

/// A stored event's JSON as it goes over federation: the full PDU without `unsigned`.
///
/// `unsigned` is local to this server and covered by no signature or hash.
pub(in crate::matrix) fn pdu_json(stored: &Value) -> Value {
    let mut event = stored.clone();
    if let Some(object) = event.as_object_mut() {
        let _removed = object.remove("unsigned");
    }
    event
}

/// The server-server API: every area's router, merged.
pub fn router() -> Router<AppState> {
    Router::new()
        .merge(transactions::router())
        .merge(events::router())
        .merge(joins::router())
        .merge(invites::router())
        .merge(leaves::router())
        .merge(knocks::router())
        .merge(backfill::router())
        .merge(queries::router())
        .merge(keys::router())
        .merge(media::router())
        .merge(public_rooms::router())
        .merge(hierarchy::router())
        .merge(version::router())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Only `unsigned` is dropped from an event sent over federation.
    #[test]
    fn a_federation_pdu_has_no_unsigned() {
        let stored = json!({"type": "m.room.name", "origin_server_ts": 1, "unsigned": {"age": 3}});
        assert_eq!(
            pdu_json(&stored),
            json!({"type": "m.room.name", "origin_server_ts": 1}),
            "the rest is kept"
        );
    }
}
