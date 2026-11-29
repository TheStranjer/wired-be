//! `GET /_matrix/client/versions`: the spec versions this server speaks.
//!
//! Clients read it, unauthenticated, before anything else to learn which
//! client-server API versions and unstable features the server supports.

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};

use crate::state::AppState;

/// The client-server spec versions this server implements, oldest first.
pub const SUPPORTED_VERSIONS: [&str; 5] = ["v1.11", "v1.12", "v1.13", "v1.14", "v1.15"];

/// The versions area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/versions", get(versions))
}

/// The body of the versions answer: the supported versions and no unstable features.
fn document() -> Value {
    json!({
        "versions": SUPPORTED_VERSIONS,
        "unstable_features": {},
    })
}

/// `GET /versions`: needs no authentication and cannot fail.
async fn versions() -> Json<Value> {
    Json(document())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The document lists `v1.11` to `v1.15` and an empty `unstable_features`.
    #[test]
    fn the_document_lists_the_supported_versions() {
        assert_eq!(
            document(),
            json!({
                "versions": ["v1.11", "v1.12", "v1.13", "v1.14", "v1.15"],
                "unstable_features": {},
            })
        );
    }

    /// The router builds with its route.
    #[test]
    fn the_router_builds() {
        let _router: Router<AppState> = router();
    }
}
