//! The Matrix homeserver core, compiled by the `matrix` Cargo feature.
//!
//! The adapter façade in [`crate::protocols::matrix`] delegates here. This file
//! declares the submodules and composes their routers into the one
//! [`router`] the adapter mounts; the module map is in `docs/MATRIX.md`.
//!
//! The router also carries the conventions of every `/_matrix` route: Matrix
//! errors ([`error::MatrixError`]), the body extractor ([`json::MatrixJson`]),
//! CORS ([`cors`]), rate limiting ([`rate_limit::matrix_rate_limit`]), and the `M_UNRECOGNIZED` fallbacks for an unknown path
//! (404, under any `/_matrix/` path) and a wrong method (405); `r0` client
//! paths are aliases of `v3` ([`aliases`]). The `/_synapse` family holds the
//! shared-secret registration only while a secret is configured. A request
//! that changes state runs to completion even when its client goes away or it
//! times out ([`detach`]).

pub mod account_events;
pub mod aliases;
pub mod appservice;
pub mod auth;
pub mod avatar_sync;
pub mod client;
pub mod cors;
pub mod cross_signing_reset;
pub mod detach;
pub mod e2ee;
pub mod ephemeral;
pub mod error;
pub mod events;
pub mod federation;
pub mod filter;
pub mod ignored_users;
pub mod json;
pub mod keys_server;
pub mod media;
pub mod oauth_register;
pub mod push;
pub mod rate_limit;
pub mod room_version;
pub mod server_notices;
pub mod signing;
pub mod signing_key;
pub mod state;
pub mod state_handle;
pub mod synapse_admin;
pub mod sync;
pub mod telemetry;
pub mod timestamp_query;
pub mod uia;
pub mod well_known;

use axum::{Router, middleware::from_fn};

use self::error::MatrixError;
use crate::state::AppState;

/// The path prefix of the client-server API.
const CLIENT_PREFIX: &str = "/_matrix/client";
/// The path prefix of the server-server (federation) API.
const FEDERATION_PREFIX: &str = "/_matrix/federation";
/// The path prefix of this server's signing key endpoints.
const KEY_PREFIX: &str = "/_matrix/key";
/// The path prefix of the content repository.
const MEDIA_PREFIX: &str = "/_matrix/media";
/// The path prefix of the Synapse-compatible admin endpoints.
const SYNAPSE_PREFIX: &str = "/_synapse";

/// The message of an `M_UNRECOGNIZED` answer, Synapse's wording.
const UNRECOGNIZED_MESSAGE: &str = "Unrecognized request";

/// The spec's answer to a path no Matrix endpoint serves: 404 `M_UNRECOGNIZED`.
async fn unrecognized() -> MatrixError {
    MatrixError::unrecognized(UNRECOGNIZED_MESSAGE)
}

/// The spec's answer to a method an endpoint does not serve: 405 `M_UNRECOGNIZED`.
async fn unrecognized_method() -> MatrixError {
    MatrixError::unrecognized_method(UNRECOGNIZED_MESSAGE)
}

/// One `/_matrix` family's router, answering an unknown path under it with 404 `M_UNRECOGNIZED`.
fn family<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.fallback(unrecognized)
}

/// Gives every route of `router` the Matrix conventions.
///
/// A wrong method is 405 `M_UNRECOGNIZED`, and every response, errors and
/// fallbacks included, carries the CORS headers; an `OPTIONS` preflight is
/// answered 204 before it reaches a handler. A request other than `GET`,
/// `HEAD` or `OPTIONS` runs in its own task ([`detach::run_to_completion`]),
/// inside the application's request timeout.
fn with_conventions<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router
        .method_not_allowed_fallback(unrecognized_method)
        .layer(from_fn(detach::run_to_completion))
        .layer(cors::layer())
        .layer(from_fn(cors::preflight_answer))
}

/// Every Matrix route, each family under its `/_matrix/...` prefix.
///
/// `/_matrix/client/r0/...` is served as an alias of `v3`. A path under
/// `/_matrix` that no endpoint serves, in a known family or not, answers 404
/// `M_UNRECOGNIZED` from the Matrix router, not the application fallback, and
/// a wrong method 405 `M_UNRECOGNIZED`. The CORS layer wraps the whole tree.
///
/// `state` is handed to the routes that carry a rate limiter.
pub fn router(state: &AppState) -> Router<AppState> {
    with_conventions(
        Router::new()
            .nest(CLIENT_PREFIX, family(client::router(state)))
            .nest(FEDERATION_PREFIX, family(federation::router()))
            .nest(KEY_PREFIX, family(keys_server::router()))
            .nest(MEDIA_PREFIX, family(media::router(state)))
            .nest(SYNAPSE_PREFIX, family(synapse_admin::router(state)))
            .merge(aliases::router(state)),
    )
}

#[cfg(test)]
mod tests;
