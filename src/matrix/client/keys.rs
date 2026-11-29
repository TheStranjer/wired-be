//! Client API end-to-end encryption key endpoints.
//!
//! Will hold `/keys/upload`, `/keys/query`, `/keys/claim`, `/keys/changes`
//! and the cross-signing and signature upload endpoints; storage lives in
//! [`crate::matrix::e2ee`].

use axum::Router;

use crate::state::AppState;

/// The keys area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
