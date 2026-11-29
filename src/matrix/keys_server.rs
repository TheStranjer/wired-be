//! This server's own signing keys, served under `/_matrix/key`.
//!
//! Will hold generation and storage of the server's ed25519 signing key and
//! `GET /v2/server` plus `/v2/query` (the notary endpoints).

use axum::Router;

use crate::state::AppState;

/// The key endpoints' routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
