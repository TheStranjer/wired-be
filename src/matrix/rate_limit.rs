//! Rate limiting for `/_matrix` routes, answered in Matrix's shape.
//!
//! [`matrix_rate_limit`] is the Matrix twin of [`crate::rate_limit::rate_limit`]:
//! the same limiter, the same bucket table and the same counters, but a
//! refused request gets the client-server spec's 429
//! `{"errcode":"M_LIMIT_EXCEEDED","error":...,"retry_after_ms":N}` with a
//! `Retry-After` header ("Rate limiting" in the spec) instead of Mastodon's
//! `{"error":"Throttled"}`.
//!
//! The bucket names are the constants re-exported below
//! ([`MATRIX_MESSAGE`], [`MATRIX_JOIN`], [`MATRIX_REGISTRATION`],
//! [`MATRIX_LOGIN`], [`MATRIX_MEDIA_UPLOAD`], [`MATRIX_REPORT`] and
//! [`MATRIX_PREVIEW_URL`]); a route attaches the layer
//! by constant name, `.layer(matrix_rate_limit(&state, MATRIX_MESSAGE))`.
//! Registration and login are counted per client address, every other
//! bucket per user (the user behind a valid bearer token, else the client
//! address). Allowed responses carry no extra headers.
//!
//! A request with the `as_token` of an application service registered
//! `rate_limited: false` is not counted in the per-user buckets.

use std::{future::Future, pin::Pin};

use axum::{
    extract::{Request, State},
    middleware::{self, FromFnLayer, Next},
    response::{IntoResponse as _, Response},
};

use super::error::MatrixError;
pub use crate::rate_limit::{
    MATRIX_JOIN, MATRIX_LOGIN, MATRIX_MEDIA_UPLOAD, MATRIX_MESSAGE, MATRIX_PREVIEW_URL,
    MATRIX_REGISTRATION, MATRIX_REPORT,
};
use crate::{
    rate_limit::{Keying, Verdict, Who, count},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The `error` text of a refusal, Synapse's wording.
const LIMIT_MESSAGE: &str = "Too Many Requests";

/// The state baked into the layer: the application state, the bucket and how it keys.
#[derive(Clone, Debug)]
pub struct MatrixLimited {
    /// Shared state: the limiter, the config, and the pool that resolves tokens.
    app: AppState,
    /// The bucket name the route counts into.
    bucket: &'static str,
    /// Whether the bucket counts per user or per client address.
    keying: Keying,
}

/// The boxed future the middleware function hands back.
type LimiterFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// The middleware function as a nameable pointer type.
type LimiterFn = fn(State<MatrixLimited>, Request, Next) -> LimiterFuture;

/// The layer [`matrix_rate_limit`] answers with.
pub type MatrixRateLimitLayer =
    FromFnLayer<LimiterFn, MatrixLimited, (State<MatrixLimited>, Request)>;

/// How `bucket` counts: the registration and login buckets per client
/// address, every other bucket per user.
fn keying_of(bucket: &str) -> Keying {
    match bucket {
        MATRIX_REGISTRATION | MATRIX_LOGIN => Keying::Client,
        _ => Keying::Subject,
    }
}

/// The rate-limit layer of `bucket` for a Matrix route, refusing in Matrix's shape.
///
/// A bucket missing from the limiter's table and a disabled limiter are
/// plain pass-throughs.
pub fn matrix_rate_limit(app: &AppState, bucket: &'static str) -> MatrixRateLimitLayer {
    let limited = MatrixLimited {
        app: app.clone(),
        bucket,
        keying: keying_of(bucket),
    };
    let middleware_fn: LimiterFn = limiter;
    middleware::from_fn_with_state(limited, middleware_fn)
}

/// The middleware function, spelled as a plain `fn` so its type is nameable.
fn limiter(ctx: State<MatrixLimited>, request: Request, next: Next) -> LimiterFuture {
    Box::pin(throttle(ctx.0, request, next))
}

/// Whether `bearer` is the `as_token` of a service that is not rate limited.
fn is_unlimited_service(app: &AppState, bearer: Option<&str>) -> bool {
    app.matrix
        .as_deref()
        .zip(bearer)
        .and_then(|(matrix, token)| matrix.app_services.by_as_token(token))
        .is_some_and(|service| !service.rate_limited.get())
}

/// Counts one request: run it when it fits or nothing limits it, else refuse it.
async fn throttle(ctx: MatrixLimited, request: Request, next: Next) -> Response {
    let who = Who::of(&ctx.app, &request);
    if ctx.keying == Keying::Subject && is_unlimited_service(&ctx.app, who.bearer()) {
        return next.run(request).await;
    }
    match count(&ctx.app, ctx.bucket, ctx.keying, who).await {
        Verdict::Refused(decision) => {
            MatrixError::limit_exceeded(LIMIT_MESSAGE, decision.reset_secs.saturating_mul(1000))
                .into_response()
        }
        Verdict::Unlimited | Verdict::Allowed(_) => next.run(request).await,
    }
}
