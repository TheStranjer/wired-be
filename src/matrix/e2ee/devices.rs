//! Removing a Matrix device with everything that hangs off it.
//!
//! [`delete_device_fully`] is the one cleanup behind `DELETE /devices/{id}`,
//! `POST /delete_devices`, `POST /logout` and `POST /logout/all`.

use sqlx::PgConnection;
use uuid::Uuid;

use super::device_list::record_device_update;
use crate::{
    error::AppResult,
    models::{
        matrix_device::{self, DeleteOutcome},
        oauth_token,
    },
};

/// Deletes the device `device_id` of the account `owner`, and everything it owned.
///
/// The device's access token is revoked. Its device keys, one-time keys and
/// fallback keys, its to-device inbox and transaction ids, and its pushers
/// go with the row, because their foreign keys to `matrix_devices` cascade.
/// The deletion is recorded as a device-list change of `matrix_user_id`.
///
/// Everything runs on `tx`, so the caller's commit makes it all land together;
/// the caller then calls
/// [`notify_device_list_change`](super::device_list::notify_device_list_change).
/// Returns whether the account had the device; when it did not, nothing changes.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete_device_fully(
    tx: &mut PgConnection,
    owner: Uuid,
    matrix_user_id: &str,
    device_id: &str,
) -> AppResult<bool> {
    let outcome = matrix_device::delete(&mut *tx, owner, device_id).await?;
    let DeleteOutcome::Deleted { token_id } = outcome else {
        return Ok(false);
    };
    if let Some(token_id) = token_id {
        oauth_token::delete_for_user(&mut *tx, owner, token_id)
            .await
            .map(drop)?;
    }
    record_device_update(&mut *tx, matrix_user_id, device_id, true).await?;
    Ok(true)
}
