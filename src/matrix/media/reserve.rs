//! Asynchronous uploads: reserve a media id, upload to it later.
//!
//! `POST /_matrix/media/v1/create` ([`create`]) reserves an `mxc://` URI for
//! the caller in `matrix_media_pending` ([`crate::models::matrix_media_pending`])
//! and `PUT /_matrix/media/v3/upload/{serverName}/{mediaId}` ([`upload_to`])
//! stores the bytes under it, once and only for the reserving user. A
//! reservation lapses [`UNUSED_EXPIRATION_HOURS`] hours after it was made;
//! every [`create`] deletes the lapsed ones first, and one that has lapsed is
//! already refused by [`upload_to`] and a download of it is 404. A user holds
//! at most [`MAX_PENDING`] unexpired reservations at a time. A download of a
//! live reservation that has no bytes yet is 504 `M_NOT_YET_UPLOADED`; the
//! download does not wait for the upload, so the spec's `timeout_ms` is
//! accepted and ignored.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, RawQuery, Request, State},
    http::StatusCode,
};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use tracing::warn;

use super::{
    NOT_FOUND_MESSAGE, NewUpload, filename_param, is_local, new_media_id, read_upload_body,
    stored_content_type, thumbnails,
};
use crate::{
    error::AppResult,
    matrix::{
        auth::{MatrixUser, deny_if_suspended},
        error::MatrixError,
    },
    models::{
        matrix_media::{self, NewMatrixMedia},
        matrix_media_pending,
    },
    state::AppState,
    uploads,
};

/// How many unexpired reservations one user may hold.
pub const MAX_PENDING: i64 = 5;
/// How long a reservation lasts when nothing is uploaded to it.
pub const UNUSED_EXPIRATION_HOURS: i64 = 24;
/// What a client that was refused a reservation is told to wait, in milliseconds.
const RETRY_AFTER_MS: u64 = 60_000;
/// The message of the 429 for a user who holds too many reservations.
const TOO_MANY_MESSAGE: &str = "Too many pending media uploads";
/// The message of the 403 for an id somebody else reserved or uploaded.
const NOT_YOURS_MESSAGE: &str = "Only the user that reserved the media ID can upload to it";
/// The message of the 409 for an id that already has its bytes.
const OVERWRITE_MESSAGE: &str = "Media ID already has content";
/// The message of the 504 for an id that is reserved and not uploaded yet.
const NOT_YET_MESSAGE: &str = "Media has not been uploaded yet";

/// `POST /_matrix/media/v1/create`: reserves a media id for the caller.
///
/// # Errors
///
/// 429 `M_LIMIT_EXCEEDED` when the caller holds [`MAX_PENDING`] reservations.
pub async fn create(
    State(state): State<AppState>,
    caller: MatrixUser,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    let uploader: &str = caller.user_id.as_ref();
    let _purged = matrix_media_pending::purge_expired(&state.db).await?;
    if matrix_media_pending::count_live(&state.db, uploader).await? >= MAX_PENDING {
        return Err(MatrixError::limit_exceeded(
            TOO_MANY_MESSAGE,
            RETRY_AFTER_MS,
        ));
    }
    let server_name = &state.config.matrix.server_name;
    let media_id = new_media_id();
    let expires_at = Utc::now() + Duration::hours(UNUSED_EXPIRATION_HOURS);
    matrix_media_pending::reserve(&state.db, server_name, &media_id, uploader, expires_at).await?;
    Ok(Json(json!({
        "content_uri": format!("mxc://{server_name}/{media_id}"),
        "unused_expires_at": expires_at.timestamp_millis(),
    })))
}

/// `PUT /_matrix/media/v3/upload/{serverName}/{mediaId}`: uploads to a reserved id.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` for another server's id or an id nobody reserved (or
/// whose reservation lapsed), 403 `M_FORBIDDEN` for an id another user
/// reserved or uploaded, 409 `M_CANNOT_OVERWRITE_MEDIA` for one that already
/// has its bytes, and what `POST /_matrix/media/v3/upload` answers for the body.
pub async fn upload_to(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((server_name, media_id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    request: Request,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    if !is_local(&state, &server_name) {
        return Err(MatrixError::not_found(NOT_FOUND_MESSAGE));
    }
    let uploader: &str = caller.user_id.as_ref();
    if let Some(existing) = matrix_media::get(&state.db, &server_name, &media_id).await? {
        return Err(if existing.uploader == uploader {
            cannot_overwrite()
        } else {
            MatrixError::forbidden(NOT_YOURS_MESSAGE)
        });
    }
    let reservation = matrix_media_pending::get_live(&state.db, &server_name, &media_id)
        .await?
        .ok_or_else(|| MatrixError::not_found(NOT_FOUND_MESSAGE))?;
    if reservation.uploader != uploader {
        return Err(MatrixError::forbidden(NOT_YOURS_MESSAGE));
    }
    let (parts, body) = request.into_parts();
    let bytes = read_upload_body(&state, &parts.headers, body).await?;
    let filename = filename_param(query.as_deref());
    let content_type = stored_content_type(&parts.headers, &bytes);
    store_reserved(
        &state,
        &NewUpload {
            owner: caller.user.id,
            uploader,
            filename: filename.as_deref(),
            content_type: &content_type,
        },
        &media_id,
        bytes,
    )
    .await?;
    Ok(Json(json!({})))
}

/// Stores `bytes` under the reserved `media_id` and records the file.
///
/// The reservation is taken in the transaction that records the file, so two
/// uploads racing for one id store one file; the loser's bytes are removed and
/// it is answered 409.
///
/// # Errors
///
/// 409 `M_CANNOT_OVERWRITE_MEDIA` when the reservation was taken meanwhile,
/// else the uploader's or the database's failure.
async fn store_reserved(
    state: &AppState,
    upload: &NewUpload<'_>,
    media_id: &str,
    bytes: Bytes,
) -> Result<(), MatrixError> {
    let key = uploads::media_key(upload.owner, upload.filename, upload.content_type);
    let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    state.uploader.put(&key, bytes, upload.content_type).await?;
    let recorded = record(state, upload, media_id, size, &key).await;
    if !matches!(recorded, Ok(true)) {
        discard(state, &key).await;
    }
    if !recorded? {
        return Err(cannot_overwrite());
    }
    if thumbnails::is_thumbnailable(upload.content_type) {
        thumbnails::schedule(state, &state.config.matrix.server_name, media_id).await;
    }
    Ok(())
}

/// 409 `M_CANNOT_OVERWRITE_MEDIA`: the id already has its bytes.
fn cannot_overwrite() -> MatrixError {
    MatrixError::new(
        StatusCode::CONFLICT,
        "M_CANNOT_OVERWRITE_MEDIA",
        OVERWRITE_MESSAGE,
    )
}

/// Removes the stored bytes of an upload that was not recorded; a failure is logged.
async fn discard(state: &AppState, key: &str) {
    if let Err(cleanup) = state.uploader.delete(key).await {
        warn!(%key, error = %cleanup, "could not remove the file of a failed upload");
    }
}

/// Takes the reservation of `media_id` and records the file stored under `key`; whether it was taken.
///
/// # Errors
///
/// Any database failure.
async fn record(
    state: &AppState,
    upload: &NewUpload<'_>,
    media_id: &str,
    size: i64,
    key: &str,
) -> AppResult<bool> {
    let server_name = &state.config.matrix.server_name;
    let mut tx = state.db.begin().await?;
    if !matrix_media_pending::claim(&mut *tx, server_name, media_id).await? {
        return Ok(false);
    }
    let _row = matrix_media::insert(
        &mut *tx,
        &NewMatrixMedia {
            server_name,
            media_id,
            uploader: upload.uploader,
            content_type: upload.content_type,
            filename: upload.filename,
            size,
            storage_key: key,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// The answer for a local file that has no `matrix_media` row.
///
/// 504 `M_NOT_YET_UPLOADED` when the id is reserved and not uploaded yet, else
/// 404 `M_NOT_FOUND`.
pub(super) async fn missing(state: &AppState, server_name: &str, media_id: &str) -> MatrixError {
    match matrix_media_pending::get_live(&state.db, server_name, media_id).await {
        Ok(Some(_)) => MatrixError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "M_NOT_YET_UPLOADED",
            NOT_YET_MESSAGE,
        ),
        Ok(None) => MatrixError::not_found(NOT_FOUND_MESSAGE),
        Err(err) => err.into(),
    }
}
