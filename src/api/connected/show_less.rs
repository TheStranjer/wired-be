//! Asking for less of a post in the Connected feed
//! (`/wired/timelines/connected/show_less`).

use axum::{Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    auth::AuthUser,
    error::{AppError, AppResult},
    extract::ApiBody,
    models::{connected_show_less, status, status_visibility},
    oauth::scopes::WRITE_ACCOUNTS,
    state::AppState,
    util::id::parse_id,
};

/// The body: `{"status_id": "<id>"}`.
#[derive(Debug, Deserialize)]
pub(super) struct ShowLessParams {
    /// The post to see less of.
    status_id: String,
}

/// `POST /api/v1/wired/timelines/connected/show_less` — answers `{}`.
pub(super) async fn show_less(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiBody(params): ApiBody<ShowLessParams>,
) -> AppResult<Json<Value>> {
    auth.require(WRITE_ACCOUNTS)?;
    let id = parse_id(&params.status_id).ok_or(AppError::NotFound)?;
    let row = status::get_by_id(&state.db, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let row = status_visibility::require_visible(&state.db, row, Some(&auth.0)).await?;
    connected_show_less::record(&state.db, auth.0.id, &row).await?;
    Ok(Json(json!({})))
}
