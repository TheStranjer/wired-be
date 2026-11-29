//! The Matrix homeserver core, compiled by the `matrix` Cargo feature.
//!
//! The adapter façade in [`crate::protocols::matrix`] delegates here. This file
//! declares the submodules and composes their routers into the one
//! [`router`] the adapter mounts; the module map is in `docs/MATRIX.md`.

pub mod client;
pub mod e2ee;
pub mod error;
pub mod events;
pub mod federation;
pub mod keys_server;
pub mod media;
pub mod push;
pub mod signing;
pub mod state;
pub mod sync;

use axum::{Json, Router, http::StatusCode};
use serde_json::{Value, json};

use crate::state::AppState;

/// The path prefix of the client-server API.
const CLIENT_PREFIX: &str = "/_matrix/client";
/// The path prefix of the server-server (federation) API.
const FEDERATION_PREFIX: &str = "/_matrix/federation";
/// The path prefix of this server's signing key endpoints.
const KEY_PREFIX: &str = "/_matrix/key";
/// The path prefix of the content repository.
const MEDIA_PREFIX: &str = "/_matrix/media";

/// The spec's answer to a path no Matrix endpoint serves: 404 `M_UNRECOGNIZED`.
async fn unrecognized() -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "errcode": "M_UNRECOGNIZED",
            "error": "Unrecognized request",
        })),
    )
}

/// Every Matrix route, each family under its `/_matrix/...` prefix.
///
/// A path under a prefix that no endpoint serves answers 404 `M_UNRECOGNIZED`
/// from the Matrix router, not the application fallback.
pub fn router() -> Router<AppState> {
    Router::new()
        .nest(CLIENT_PREFIX, client::router().fallback(unrecognized))
        .nest(
            FEDERATION_PREFIX,
            federation::router().fallback(unrecognized),
        )
        .nest(KEY_PREFIX, keys_server::router().fallback(unrecognized))
        .nest(MEDIA_PREFIX, media::router().fallback(unrecognized))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The prefixes are the spec's four `/_matrix` families.
    #[test]
    fn prefixes_are_the_spec_families() {
        assert_eq!(CLIENT_PREFIX, "/_matrix/client");
        assert_eq!(FEDERATION_PREFIX, "/_matrix/federation");
        assert_eq!(KEY_PREFIX, "/_matrix/key");
        assert_eq!(MEDIA_PREFIX, "/_matrix/media");
    }

    /// The fallback body is the spec's `M_UNRECOGNIZED` error with a 404.
    #[tokio::test]
    async fn unrecognized_is_a_404_with_the_spec_errcode() {
        let (status, Json(body)) = unrecognized().await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["errcode"], "M_UNRECOGNIZED");
    }

    /// Composing the router must not panic (overlapping or empty nests would).
    #[test]
    fn the_router_builds() {
        let _router: Router<AppState> = router();
    }
}
