//! The caller's Connected feed weights (`/wired/timelines/connected/weights`).

use axum::{Json, extract::State};

use crate::{
    auth::AuthUser,
    error::{AppError, AppResult},
    extract::ApiBody,
    models::connected_weights::{self, Weights, WeightsPatch},
    oauth::scopes::{READ_ACCOUNTS, WRITE_ACCOUNTS},
    state::AppState,
};

/// `GET /api/v1/wired/timelines/connected/weights` — the caller's weights.
pub(super) async fn get_weights(
    State(state): State<AppState>,
    auth: AuthUser,
) -> AppResult<Json<Weights>> {
    auth.require(READ_ACCOUNTS)?;
    Ok(Json(connected_weights::get(&state.db, auth.0.id).await?))
}

/// `PUT /api/v1/wired/timelines/connected/weights` — changes any subset, answers the full set.
pub(super) async fn put_weights(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiBody(patch): ApiBody<WeightsPatch>,
) -> AppResult<Json<Weights>> {
    auth.require(WRITE_ACCOUNTS)?;
    let current = connected_weights::get(&state.db, auth.0.id).await?;
    let patched =
        connected_weights::apply_patch(current, &patch).map_err(AppError::Unprocessable)?;
    Ok(Json(
        connected_weights::put(&state.db, auth.0.id, &patched).await?,
    ))
}
