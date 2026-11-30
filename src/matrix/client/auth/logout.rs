//! `POST /v3/logout` and `POST /v3/logout/all`.
//!
//! Logging out revokes the access token for good and deletes the device it
//! belonged to. Both endpoints answer `{}`, and neither reads its body. A
//! deleted device is a device-list change, recorded with the deletion.

use axum::{Json, extract::State};
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser,
        e2ee::device_list::{notify_device_list_change, record_device_list_change},
        error::MatrixError,
    },
    models::{
        matrix_device::{self, DeleteOutcome},
        oauth_token,
    },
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
    let mut tx = state.db.begin().await.map_err(database)?;
    let outcome =
        matrix_device::delete(&mut *tx, caller.user.id, caller.device_id.as_str()).await?;
    let deleted = matches!(outcome, DeleteOutcome::Deleted { .. });
    if deleted {
        record_device_list_change(&mut *tx, caller.user_id.as_str()).await?;
    }
    tx.commit().await.map_err(database)?;
    oauth_token::delete_for_user(&state.db, caller.user.id, caller.token.id)
        .await
        .map(drop)?;
    if deleted {
        notify_device_list_change(&state, caller.user_id.as_str()).await;
    }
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
    let removed = matrix_device::delete_all_for_user(&mut *tx, caller.user.id).await?;
    if removed > 0 {
        record_device_list_change(&mut *tx, caller.user_id.as_str()).await?;
    }
    tx.commit().await.map_err(database)?;
    if removed > 0 {
        notify_device_list_change(&state, caller.user_id.as_str()).await;
    }
    Ok(Json(json!({})))
}
