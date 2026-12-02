//! `POST /v3/logout` and `POST /v3/logout/all`.
//!
//! Logging out revokes the access token for good and deletes the device it
//! belonged to, with everything the device owned, through
//! [`delete_device_fully`]. Both endpoints answer `{}`, and neither reads its
//! body. A deleted device is a device-list change, recorded with the deletion.
//! Both are the one client endpoint a locked account may still call (see
//! [`MatrixUserEvenIfLocked`]).

use axum::{Json, extract::State};
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUserEvenIfLocked,
        e2ee::{device_list::notify_device_list_change, devices::delete_device_fully},
        error::MatrixError,
    },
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
    MatrixUserEvenIfLocked(caller): MatrixUserEvenIfLocked,
) -> Result<Json<Value>, MatrixError> {
    let mut tx = state.db.begin().await.map_err(database)?;
    let deleted = match &caller.device_id {
        Some(device_id) => {
            delete_device_fully(
                &mut tx,
                caller.user.id,
                caller.user_id.as_str(),
                device_id.as_str(),
            )
            .await?
        }
        None => false,
    };
    // An application service's `as_token` is not a token that can be revoked.
    if let Some(token) = &caller.token {
        oauth_token::delete_for_user(&mut *tx, caller.user.id, token.id)
            .await
            .map(drop)?;
    }
    tx.commit().await.map_err(database)?;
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
    MatrixUserEvenIfLocked(caller): MatrixUserEvenIfLocked,
) -> Result<Json<Value>, MatrixError> {
    let mut tx = state.db.begin().await.map_err(database)?;
    let devices = matrix_device::list_for_user(&mut *tx, caller.user.id).await?;
    let mut removed = false;
    for device in &devices {
        removed |= delete_device_fully(
            &mut tx,
            caller.user.id,
            caller.user_id.as_str(),
            device.device_id.as_str(),
        )
        .await?;
    }
    oauth_token::delete_matrix_for_user(&mut *tx, caller.user.id)
        .await
        .map(drop)?;
    tx.commit().await.map_err(database)?;
    if removed {
        notify_device_list_change(&state, caller.user_id.as_str()).await;
    }
    Ok(Json(json!({})))
}
