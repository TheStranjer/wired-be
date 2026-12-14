//! The Wired Connected feed's routes, under `/api/v1/wired/timelines/connected`,
//! and its admin status at `/api/v1/wired/admin/connected`
//! (`docs/ARCHITECTURE.md` decision 17).

mod admin_status;
mod candidates;
mod impressions;
mod preferences;
mod show_less;
mod timeline;
mod weights;

use axum::{
    Router,
    routing::{get, post},
};

use crate::state::AppState;

/// The Connected feed's routes, mounted with the `ActivityPub`-backed ones.
///
/// Paths are relative to `/api/v1`.
pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/wired/timelines/connected",
            get(timeline::connected_timeline),
        )
        .route(
            "/wired/timelines/connected/candidates",
            get(candidates::connected_candidates),
        )
        .route(
            "/wired/timelines/connected/weights",
            get(weights::get_weights).put(weights::put_weights),
        )
        .route(
            "/wired/timelines/connected/preferences",
            get(preferences::show).put(preferences::update),
        )
        .route(
            "/wired/timelines/connected/show_less",
            post(show_less::show_less),
        )
        .route(
            "/wired/timelines/connected/impressions",
            post(impressions::report),
        )
        .route("/wired/admin/connected", get(admin_status::show))
}
