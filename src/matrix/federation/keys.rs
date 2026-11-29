//! Federation signing key endpoints.
//!
//! Will hold the `/_matrix/key/v2` queries other servers use, served under
//! the federation prefix as well where the spec allows; the key material is
//! in [`crate::matrix::keys_server`].

use axum::Router;

use crate::state::AppState;

/// The keys area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
