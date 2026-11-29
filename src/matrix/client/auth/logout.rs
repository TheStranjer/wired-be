//! `POST /v3/logout` and `POST /v3/logout/all`.
//!
//! Logging out revokes the access token for good and deletes the device it
//! belonged to. Both endpoints answer `{}`, and neither reads its body.

use axum::{Json, extract::State};
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{auth::MatrixUser, error::MatrixError},
    models::{matrix_device, oauth_token},
    state::AppState,
};

/// A database failure of this module's own, in Matrix's shape.
fn database(err: sqlx::Error) -> MatrixError {
    MatrixError::from(AppError::from(err))
}

/// `POST /v3/logout`: revokes the caller's token and deletes its device.
pub(super) async fn logout(
    State(state): State<AppState>,
    caller: MatrixUser,
) -> Result<Json<Value>, MatrixError> {
    matrix_device::delete(&state.db, caller.user.id, caller.device_id.as_str())
        .await
        .map(drop)?;
    oauth_token::delete_for_user(&state.db, caller.user.id, caller.token.id)
        .await
        .map(drop)?;
    Ok(Json(json!({})))
}

/// `POST /v3/logout/all`: revokes every Matrix token of the caller and deletes every device.
///
/// The caller's tokens without the Matrix API scope are left alone.
pub(super) async fn logout_all(
    State(state): State<AppState>,
    caller: MatrixUser,
) -> Result<Json<Value>, MatrixError> {
    let mut tx = state.db.begin().await.map_err(database)?;
    oauth_token::delete_matrix_for_user(&mut *tx, caller.user.id)
        .await
        .map(drop)?;
    matrix_device::delete_all_for_user(&mut *tx, caller.user.id)
        .await
        .map(drop)?;
    tx.commit().await.map_err(database)?;
    Ok(Json(json!({})))
}
