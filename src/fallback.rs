//! The liveness probe and the router-level fallback [`app`](crate::app)
//! mounts.
//!
//! A JSON 404 for every unmatched path (decision 8), marked with the
//! `x-wired-fallback` header the route-inventory conformance test reads,
//! answering Pleroma's `api_not_implemented` below `/api` and the plain
//! "Not found" everywhere else.
//!
//! Before answering, the fallback re-dispatches an unmatched request once
//! through the same routes with two internal rewrites: trailing slashes are
//! stripped (`/api/v1/lists/` is `/api/v1/lists`, as in Rails and Phoenix),
//! and `/api/pleroma/` becomes `/api/v1/pleroma/`.
//!
//! A path that has routes but none for the request's method gets the
//! method-not-allowed fallback (`patch_as_put`): a `PATCH` is served by the
//! path's `PUT` handler, as Rails does for `update` actions, and every other
//! mismatch stays axum's default 405.

use std::net::SocketAddr;

use axum::{
    Router,
    extract::{ConnectInfo, OriginalUri, Request},
    http::{
        Extensions, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, uri::PathAndQuery,
    },
    response::{IntoResponse as _, Response},
};
use tower::ServiceExt as _;

use crate::error::AppError;

/// The path prefix Pleroma's `LegacyPleromaApiRerouterPlug` rewrites.
const LEGACY_PLEROMA_PREFIX: &str = "/api/pleroma/";

/// What an unmatched `/api/pleroma/<rest>` is re-dispatched as.
const V1_PLEROMA_PREFIX: &str = "/api/v1/pleroma/";

/// Liveness probe.
pub(crate) async fn health() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// The header every [`not_found`] answer carries, naming the router-level
/// fallback as the responder: the route-inventory conformance test
/// (`tests/api/route_inventory.rs`) sends one credential-less request per
/// row of
/// [`api::route_inventory::routes`](crate::api::route_inventory::routes)
/// and reads this header off the
/// answer to tell "no route matched" apart from a real handler that
/// answered with its own 404.
const FALLBACK_HEADER: HeaderName = HeaderName::from_static("x-wired-fallback");

/// [`FALLBACK_HEADER`]'s value: the header is a flag, so it only says "yes".
const FALLBACK_HEADER_VALUE: &str = "1";

/// The header map [`not_found`] hands its [`AppError`]: just the marker.
fn fallback_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.extend([(
        FALLBACK_HEADER,
        HeaderValue::from_static(FALLBACK_HEADER_VALUE),
    )]);
    headers
}

/// Fallback handler for every unmatched path, answered as a JSON 404
/// (decision 8). Pleroma's router-level fallback distinguishes unknown
/// endpoints under `/api` — 404 "Not implemented"
/// (`lib/pleroma/web/fallback/redirect_controller.ex`, `api_not_implemented`)
/// — from every other unknown path, 404 "Not found"; both are produced here
/// as [`AppError`]s, and both carry [`FALLBACK_HEADER`]. Known paths called
/// with the wrong method never reach this handler, so they keep axum's
/// default 405.
pub(crate) async fn not_found(uri: Uri) -> (HeaderMap, AppError) {
    let error = error_for_unmatched(uri.path());
    (fallback_headers(), error)
}

/// The path an unmatched `path` is re-dispatched as, or `None` when neither
/// rewrite applies.
///
/// Trailing slashes are stripped first (`/` alone is left), then a leading
/// `/api/pleroma/` is swapped for `/api/v1/pleroma/`.
fn rewritten_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    let base = if trimmed.is_empty() { path } else { trimmed };
    let stripped = base.len() != path.len();
    base.strip_prefix(LEGACY_PLEROMA_PREFIX).map_or_else(
        || stripped.then(|| base.to_owned()),
        |rest| Some(format!("{V1_PLEROMA_PREFIX}{rest}")),
    )
}

/// `uri` with its path rewritten by [`rewritten_path`], the query kept; `None`
/// when no rewrite applies or the result is not a valid URI.
fn rewritten_target(uri: &Uri) -> Option<Uri> {
    let path = rewritten_path(uri.path())?;
    let rewritten = uri
        .query()
        .map_or_else(|| path.clone(), |query| format!("{path}?{query}"));
    let path_and_query = rewritten.parse::<PathAndQuery>().ok()?;
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(path_and_query);
    Uri::from_parts(parts).ok()
}

/// The app-wide fallback: the trailing-slash and legacy-Pleroma rewrites, then [`not_found`].
///
/// An unmatched request whose path ends in `/` (other than `/` itself) is
/// handed, with its method, headers, body and query, to `routes` (the whole
/// router, whose own fallback is [`not_found`]) as the same request without
/// the slashes, the way Rails and Phoenix split a path into segments. An
/// unmatched `/api/pleroma/<rest>` is re-dispatched the same way as
/// `/api/v1/pleroma/<rest>` (Pleroma's `LegacyPleromaApiRerouterPlug`), after
/// the slash strip. The re-dispatch is an internal rewrite, never a redirect,
/// and happens at most once. Everything else gets [`not_found`] directly.
pub(crate) async fn reroute_unmatched(routes: Router, mut request: Request) -> Response {
    let Some(target) = rewritten_target(request.uri()) else {
        return not_found(request.uri().clone()).await.into_response();
    };
    *request.uri_mut() = target;
    routes
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {})
}

/// The app-wide method-not-allowed fallback: `PATCH` is served by the path's `PUT` handler.
///
/// Mastodon's Rails routes declare updates as `resources … only: [:update]`,
/// and Rails maps `update` to both `PUT` and `PATCH`, so clients written
/// against Mastodon (Soapbox edits a filter with `PATCH /api/v1/filters/:id`)
/// may use either verb. Pleroma only accepts `PUT`, and so did `WiredBE`. This
/// runs only for a path that has routes but none for the request's method, so
/// a path that defines its own `PATCH` never gets here.
///
/// A `PATCH` is handed, with its headers, body and query, to `routes` (the
/// router as it was before this fallback was set, so it cannot recurse) as a
/// `PUT`. When that misses too, `routes` answers its default 405 with the
/// path's `Allow` header, exactly as before. Every other method gets that same
/// bare 405 here. `PUT` is never mapped onto a `PATCH`-only route, as in
/// Mastodon.
///
/// The re-dispatched request starts with fresh extensions: the router has
/// already stored the path parameters of the first match in them, and a second
/// match would append its own, so a `Path` extractor would see them twice.
/// Only the socket peer ([`ConnectInfo`]) and the [`OriginalUri`] travel on.
pub(crate) async fn patch_as_put(routes: Router, request: Request) -> Response {
    if request.method() != Method::PATCH {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let (mut parts, body) = request.into_parts();
    parts.method = Method::PUT;
    let mut extensions = Extensions::new();
    carry_extension::<ConnectInfo<SocketAddr>>(&parts.extensions, &mut extensions);
    carry_extension::<OriginalUri>(&parts.extensions, &mut extensions);
    parts.extensions = extensions;
    routes
        .oneshot(Request::from_parts(parts, body))
        .await
        .unwrap_or_else(|never| match never {})
}

/// Copies the `T` in `from`, if any, into `to`, which must not hold one yet.
fn carry_extension<T: Clone + Send + Sync + 'static>(from: &Extensions, to: &mut Extensions) {
    if let Some(value) = from.get::<T>() {
        let previous = to.insert(value.clone());
        debug_assert!(previous.is_none(), "the fresh extensions start empty");
    }
}

/// Which 404 an unmatched `path` answers with: Pleroma's
/// `api_not_implemented` below `/api`, the plain "Not found" everywhere else.
fn error_for_unmatched(path: &str) -> AppError {
    if path == "/api" || path.starts_with("/api/") {
        AppError::NotImplemented
    } else {
        AppError::RouteNotFound
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, http::Request};
    use http_body_util::BodyExt as _;

    use crate::{app, config::Config, state::AppState};

    /// A config with only the required variables set, for tests that don't
    /// exercise config.
    fn test_config() -> Config {
        Config::for_tests()
    }

    /// Router backed by a pool that never connects, for routes that don't touch the DB.
    fn test_app() -> Router {
        app(AppState::lazy_for_tests(test_config()))
    }

    #[tokio::test]
    async fn health_returns_no_content() {
        let response = test_app()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "health status");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(body.is_empty(), "health body should be empty");
    }

    /// A matched route is not the fallback: `/health` answers without the
    /// `x-wired-fallback` marker the inventory test reads.
    #[tokio::test]
    async fn matched_route_carries_no_fallback_marker() {
        let response = test_app()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.headers().get(FALLBACK_HEADER),
            None,
            "a route the router matched is not the fallback"
        );
    }

    /// The two 404s of the fallback are chosen by the path alone: below
    /// `/api` Pleroma's `api_not_implemented`, everywhere else "Not found",
    /// and a prefix that only looks like `/api` is not below it.
    #[test]
    fn unmatched_paths_choose_their_error() {
        assert!(
            matches!(
                error_for_unmatched("/api/v1/nothing"),
                AppError::NotImplemented
            ),
            "a path below /api is api_not_implemented"
        );
        assert!(
            matches!(error_for_unmatched("/api"), AppError::NotImplemented),
            "the bare /api prefix is api_not_implemented too"
        );
        assert!(
            matches!(error_for_unmatched("/nope"), AppError::RouteNotFound),
            "a path outside /api is the plain 404"
        );
        assert!(
            matches!(error_for_unmatched("/apibot"), AppError::RouteNotFound),
            "an /api lookalike is not below /api/"
        );
    }

    /// Trailing slashes are stripped, `/` alone is left, and the query survives.
    #[test]
    fn trailing_slashes_are_stripped() {
        let target = |text: &str| rewritten_target(&text.parse::<Uri>().unwrap());
        assert_eq!(
            target("/api/v1/lists/").map(|uri| uri.to_string()),
            Some("/api/v1/lists".to_owned()),
            "one slash goes"
        );
        assert_eq!(
            target("/api/v1/lists///").map(|uri| uri.to_string()),
            Some("/api/v1/lists".to_owned()),
            "every trailing slash goes"
        );
        assert_eq!(
            target("/api/v1/mutes/?with_relationships=true").map(|uri| uri.to_string()),
            Some("/api/v1/mutes?with_relationships=true".to_owned()),
            "the query is kept"
        );
        assert_eq!(target("/"), None, "the root is left");
        assert_eq!(target("/api/v1/lists"), None, "no slash, nothing to do");
    }

    /// The slash strip comes first, so the legacy prefix still applies.
    #[test]
    fn slash_strip_combines_with_the_legacy_prefix() {
        let target = |text: &str| rewritten_target(&text.parse::<Uri>().unwrap());
        assert_eq!(
            target("/api/pleroma/x/?a=1").map(|uri| uri.to_string()),
            Some("/api/v1/pleroma/x?a=1".to_owned()),
            "stripped, then rewritten"
        );
        assert_eq!(
            target("/api/pleroma/").map(|uri| uri.to_string()),
            Some("/api/pleroma".to_owned()),
            "the bare prefix loses its slash only"
        );
    }

    /// Only a path below `/api/pleroma/` is rewritten, and its query survives.
    #[test]
    fn legacy_pleroma_paths_are_rewritten_to_v1() {
        let target = |text: &str| rewritten_target(&text.parse::<Uri>().unwrap());
        assert_eq!(
            target("/api/pleroma/captcha").map(|uri| uri.to_string()),
            Some("/api/v1/pleroma/captcha".to_owned()),
            "the prefix is swapped"
        );
        assert_eq!(
            target("/api/pleroma/a/b?x=1&y=2").map(|uri| uri.to_string()),
            Some("/api/v1/pleroma/a/b?x=1&y=2".to_owned()),
            "deeper segments and the query are kept"
        );
        assert_eq!(target("/api/pleroma"), None, "the bare prefix is left");
        assert_eq!(target("/api/pleromax/a"), None, "a lookalike is left");
        assert_eq!(target("/api/v1/pleroma/a"), None, "v1 is left");
    }

    #[tokio::test]
    async fn unknown_route_returns_not_found() {
        let response = test_app()
            .oneshot(Request::get("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "unknown route status"
        );
        assert_eq!(
            response.headers().get(FALLBACK_HEADER),
            Some(&HeaderValue::from_static(FALLBACK_HEADER_VALUE)),
            "the fallback marks its own answer"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            r#"{"error":"Not found"}"#,
            "unknown non-API route body is the router-level 404"
        );
    }

    #[tokio::test]
    async fn unknown_api_route_returns_not_implemented() {
        let response = test_app()
            .oneshot(Request::get("/api/v1/nothing").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "unrouted API path status"
        );
        assert_eq!(
            response.headers().get(FALLBACK_HEADER),
            Some(&HeaderValue::from_static(FALLBACK_HEADER_VALUE)),
            "the /api fallback marks its own answer too"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            r#"{"error":"Not implemented"}"#,
            "unrouted path under /api is Pleroma's api_not_implemented"
        );
    }
}
