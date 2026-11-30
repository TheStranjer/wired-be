//! The inventory's Wired extension section.
//!
//! Wired's own routes under `/api/v1/wired` (`docs/ARCHITECTURE.md` decision
//! 17). Pleroma has none of them; they are listed so the same conformance
//! test routes and gates them.

use super::{AuthClass, RouteSpec};

/// The section's rows, in the table's order.
pub(super) const ROWS: &[RouteSpec] = &[
    // ── Wired extensions ─────────────────────────────────────────────────
    RouteSpec {
        method: "GET",
        path: "/api/v1/wired/protocols",
        auth: AuthClass::User,
    },
    RouteSpec {
        method: "POST",
        path: "/api/v1/wired/protocols/:protocol/claim",
        auth: AuthClass::User,
    },
];

/// The Wired routes only an instance running `matrix` mounts.
///
/// They are kept apart from [`ROWS`] because the conformance test sends
/// [`ROWS`] to an app without Matrix, where these answer the fallback's 404;
/// it sends these to an app with Matrix.
pub(super) const MATRIX_ROWS: &[RouteSpec] = &[RouteSpec {
    method: "POST",
    path: "/api/v1/wired/matrix/cross_signing_reset",
    auth: AuthClass::User,
}];
