//! Routes that answer for other paths: the `r0` client prefix and unknown `/_matrix` paths.
//!
//! - `/_matrix/client/r0/...` is the old name of `/_matrix/client/v3/...`.
//!   Synapse serves every endpoint that existed in `r0` under both, and so
//!   does this server: a request under `r0` has its path rewritten to `v3` and
//!   is handed to a second copy of the client router. `v1` routes have no
//!   alias.
//! - A path under `/_matrix/` that no family serves answers 404
//!   `M_UNRECOGNIZED`, as the spec requires of every unknown endpoint.

use std::convert::Infallible;

use axum::{
    Router,
    extract::Request,
    http::Uri,
    response::{IntoResponse as _, Response},
    routing::any,
};
use tower::{ServiceExt as _, service_fn};

use super::{
    CLIENT_PREFIX, UNRECOGNIZED_MESSAGE, client, error::MatrixError, family, unrecognized,
    unrecognized_method,
};
use crate::state::AppState;

/// The path prefix of the `r0` alias.
const R0_PREFIX: &str = "/_matrix/client/r0";
/// The path prefix an `r0` request is rewritten to.
const V3_PREFIX: &str = "/_matrix/client/v3";

/// `uri`, whose `r0` prefix the router stripped, with the `v3` prefix put in front; the query is kept.
///
/// `None` when the result is not a URI.
fn v3_uri(uri: &Uri) -> Option<Uri> {
    let path = uri.path();
    let target = uri.query().map_or_else(
        || format!("{V3_PREFIX}{path}"),
        |query| format!("{V3_PREFIX}{path}?{query}"),
    );
    target.parse().ok()
}

/// The client router the `r0` requests are handed to, with its state.
fn v3_target(state: &AppState) -> Router {
    Router::new()
        .nest(CLIENT_PREFIX, family(client::router(state)))
        .method_not_allowed_fallback(unrecognized_method)
        .with_state(state.clone())
}

/// Hands `request`, rewritten to `v3`, to `target`.
async fn alias(target: Router, mut request: Request) -> Response {
    let Some(uri) = v3_uri(request.uri()) else {
        return MatrixError::unrecognized(UNRECOGNIZED_MESSAGE).into_response();
    };
    *request.uri_mut() = uri;
    target
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {})
}

/// The routes of the aliases: `r0`, and the catch-all for unknown `/_matrix` paths.
///
/// `r0` is nested as a service so that the router drops its tail path
/// parameter; a leftover parameter would reach the `v3` handlers' `Path`
/// extractors. The catch-all matches only what no other route does: the
/// families are nested under longer static prefixes, which take priority.
pub(super) fn router(state: &AppState) -> Router<AppState> {
    let target = v3_target(state);
    let r0 = service_fn(move |request: Request| {
        let target = target.clone();
        async move { Ok::<Response, Infallible>(alias(target, request).await) }
    });
    Router::new()
        .nest_service(R0_PREFIX, r0)
        .route("/_matrix", any(unrecognized))
        .route("/_matrix/{*rest}", any(unrecognized))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path with the `r0` prefix stripped gets the `v3` prefix, with its query.
    #[test]
    fn the_stripped_path_gets_the_v3_prefix() {
        let uri: Uri = "/rooms/!a:b/messages?dir=b&limit=3".parse().unwrap();
        assert_eq!(
            v3_uri(&uri).unwrap().to_string(),
            "/_matrix/client/v3/rooms/!a:b/messages?dir=b&limit=3",
            "the prefix is put in front, the rest kept"
        );
    }
}
