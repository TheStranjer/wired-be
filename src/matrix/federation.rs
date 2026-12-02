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

use crate::state::AppState;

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
