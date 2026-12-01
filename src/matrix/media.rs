//! The Matrix content repository, served under `/_matrix/media`.
//!
//! A file is addressed as `mxc://<server_name>/<media_id>`. This module holds
//! the upload endpoint, `POST /_matrix/media/v3/upload`, the asynchronous
//! upload of [`reserve`], `GET /_matrix/media/v3/config`, the deprecated
//! unauthenticated `GET /_matrix/media/v3/download/...` and
//! `/thumbnail/...` (local media only), the deprecated `preview_url` of
//! [`preview`], and the [`download`] the
//! authenticated `/_matrix/client/v1/media` routes share
//! ([`crate::matrix::client::media`]).
//!
//! The bytes are stored through the instance's uploader backend
//! (`AppState.uploader`, [`crate::uploads`]) under a key
//! [`uploads::media_key`] mints in the uploader's namespace; the
//! `matrix_media` row ([`crate::models::matrix_media`]) records the owner,
//! the content type, the file name and the key. An upload is capped by the
//! instance's `UPLOAD_LIMIT_BYTES` and answered 413 `M_TOO_LARGE` over it.
//! The content type is the one the client sent; when it sent none, or only
//! `application/octet-stream`, the bytes are sniffed with `infer`.
//!
//! What a download is served with is in [`headers`]. Another server's file is
//! fetched over federation and cached by [`remote`] when a client asks for it
//! on an authenticated route; the legacy unauthenticated path serves local
//! media only (the spec froze it), so another server's id is 404
//! `M_NOT_FOUND` there. An image upload queues the job that makes its
//! thumbnails, and [`thumbnails`] serves them. [`multipart`] writes and reads
//! the `multipart/mixed` bodies of the federation media endpoints
//! ([`crate::matrix::federation::media`]).

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, RawQuery, State},
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE},
    },
    response::{IntoResponse as _, Response},
    routing::{get, post, put},
};
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use rand::{
    distributions::{Alphanumeric, DistString as _},
    rngs::OsRng,
};
use serde_json::{Value, json};
use tracing::warn;
use url::form_urlencoded;
use uuid::Uuid;

use super::{
    auth::{MatrixUser, deny_if_suspended},
    error::MatrixError,
};
use crate::{
    error::AppResult,
    models::matrix_media::{self, MatrixMedia, NewMatrixMedia},
    state::AppState,
    uploads,
    util::media_type::essence,
};

pub mod headers;
pub mod multipart;
pub mod preview;
pub mod remote;
pub mod reserve;
pub mod thumbnails;

#[cfg(test)]
mod inbound_tests;
#[cfg(test)]
mod reserve_tests;
#[cfg(test)]
pub mod test_rig;
#[cfg(test)]
mod tests;

/// Characters in a generated media id.
const MEDIA_ID_LEN: usize = 24;
/// The query parameter that names the uploaded file.
const FILENAME_PARAM: &str = "filename";
/// What an upload without a usable `Content-Type` is stored as.
const OCTET_STREAM: &str = "application/octet-stream";
/// The message of the 404 for a file this server does not hold.
const NOT_FOUND_MESSAGE: &str = "Not found";
/// The message of the 400 for an upload with no bytes.
const EMPTY_BODY_MESSAGE: &str = "Upload request body is empty";
/// The message of the 413 for an upload over the limit.
const TOO_LARGE_MESSAGE: &str = "Upload request body is too large";
/// The message of the 400 for an upload whose body could not be read.
const UNREADABLE_BODY_MESSAGE: &str = "Could not read the upload request body";

/// The content repository's routes: upload and the legacy download.
///
/// `state` is handed to the routes that carry a rate limiter.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/v3/upload", post(upload))
        .route("/v3/preview_url", preview::route(state))
        .route("/v1/create", post(reserve::create))
        .route(
            "/v3/upload/{server_name}/{media_id}",
            put(reserve::upload_to),
        )
        .route("/v3/config", get(config))
        .route(
            "/v3/thumbnail/{server_name}/{media_id}",
            get(legacy_thumbnail),
        )
        .route(
            "/v3/download/{server_name}/{media_id}",
            get(legacy_download),
        )
        .route(
            "/v3/download/{server_name}/{media_id}/{file_name}",
            get(legacy_download_named),
        )
}

/// A fresh media id: [`MEDIA_ID_LEN`] random alphanumeric characters.
fn new_media_id() -> String {
    Alphanumeric.sample_string(&mut OsRng, MEDIA_ID_LEN)
}

/// The value of the `filename` query parameter, if the request has one.
fn filename_param(query: Option<&str>) -> Option<String> {
    form_urlencoded::parse(query?.as_bytes())
        .find(|(key, _)| *key == FILENAME_PARAM)
        .map(|(_, value)| value.into_owned())
        .filter(|name| !name.is_empty())
}

/// The content type to store an upload as.
///
/// The client's `Content-Type`; the sniffed type of `bytes` when the client
/// sent none or only `application/octet-stream` and `infer` can name them.
fn stored_content_type(request_headers: &HeaderMap, bytes: &[u8]) -> String {
    let declared = request_headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(essence)
        .filter(|media_type| !media_type.is_empty() && media_type != OCTET_STREAM);
    declared.unwrap_or_else(|| {
        infer::get(bytes).map_or_else(
            || OCTET_STREAM.to_owned(),
            |kind| kind.mime_type().to_owned(),
        )
    })
}

/// Reads the whole request body, at most `limit` bytes.
///
/// # Errors
///
/// 413 `M_TOO_LARGE` over the limit, 400 `M_UNKNOWN` when the body cannot be
/// read.
async fn read_limited(body: Body, limit: usize) -> Result<Bytes, MatrixError> {
    match Limited::new(body, limit).collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(err) if err.is::<LengthLimitError>() => Err(MatrixError::too_large(TOO_LARGE_MESSAGE)),
        Err(_) => Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            "M_UNKNOWN",
            UNREADABLE_BODY_MESSAGE,
        )),
    }
}

/// Reads an upload's body, refusing one over the instance's limit or empty.
///
/// # Errors
///
/// 413 `M_TOO_LARGE` over the limit (by `Content-Length` or by the bytes
/// read), 400 `M_MISSING_PARAM` for an empty body, 400 `M_UNKNOWN` when the
/// body cannot be read.
async fn read_upload_body(
    state: &AppState,
    request_headers: &HeaderMap,
    body: Body,
) -> Result<Bytes, MatrixError> {
    let limit = state.config.upload_limits.max_file_bytes;
    let declared_length = request_headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<usize>().ok());
    if declared_length.is_some_and(|length| length > limit) {
        return Err(MatrixError::too_large(TOO_LARGE_MESSAGE));
    }
    let bytes = read_limited(body, limit).await?;
    if bytes.is_empty() {
        return Err(MatrixError::missing_param(EMPTY_BODY_MESSAGE));
    }
    Ok(bytes)
}

/// `POST /_matrix/media/v3/upload`: stores the request body and answers its `mxc://` URI.
async fn upload(
    State(state): State<AppState>,
    caller: MatrixUser,
    RawQuery(query): RawQuery,
    request_headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    let bytes = read_upload_body(&state, &request_headers, body).await?;
    let filename = filename_param(query.as_deref());
    let content_type = stored_content_type(&request_headers, &bytes);
    let content_uri = store_upload(
        &state,
        &NewUpload {
            owner: caller.user.id,
            uploader: caller.user_id.as_ref(),
            filename: filename.as_deref(),
            content_type: &content_type,
        },
        bytes,
    )
    .await?;
    Ok(Json(json!({ "content_uri": content_uri })))
}

/// Who uploads a file, and what it is called and typed.
#[derive(Debug, Clone, Copy)]
pub struct NewUpload<'a> {
    /// The account whose uploads namespace the bytes are stored under.
    pub owner: Uuid,
    /// The Matrix user ID recorded as the uploader.
    pub uploader: &'a str,
    /// The name the uploader gives the file, if any.
    pub filename: Option<&'a str>,
    /// The content type the file is stored and served as.
    pub content_type: &'a str,
}

/// Stores `bytes` in the content repository and returns the new file's `mxc://` URI.
///
/// The bytes go through the uploader backend and a `matrix_media` row records
/// them; a row that cannot be written takes the stored bytes back out. This is
/// what `POST /_matrix/media/v3/upload` does after it has read and checked the
/// body, and what the server itself calls to put a file in the repository.
///
/// # Errors
///
/// The uploader's failure to store the bytes, or the database's to record them.
pub async fn store_upload(
    state: &AppState,
    upload: &NewUpload<'_>,
    bytes: Bytes,
) -> AppResult<String> {
    let key = uploads::media_key(upload.owner, upload.filename, upload.content_type);
    let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    state.uploader.put(&key, bytes, upload.content_type).await?;

    let media_id = new_media_id();
    let server_name = &state.config.matrix.server_name;
    let recorded = matrix_media::insert(
        &state.db,
        &NewMatrixMedia {
            server_name,
            media_id: &media_id,
            uploader: upload.uploader,
            content_type: upload.content_type,
            filename: upload.filename,
            size,
            storage_key: &key,
        },
    )
    .await;
    if let Err(err) = recorded {
        if let Err(cleanup) = state.uploader.delete(&key).await {
            warn!(%key, error = %cleanup, "could not remove the file of a failed upload");
        }
        return Err(err);
    }
    if thumbnails::is_thumbnailable(upload.content_type) {
        thumbnails::schedule(state, server_name, &media_id).await;
    }
    Ok(format!("mxc://{server_name}/{media_id}"))
}

/// The recorded file `mxc://{server_name}/{media_id}`, if this server holds it.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` for another server's file or an unknown id, 504
/// `M_NOT_YET_UPLOADED` for an id reserved and not uploaded yet.
pub async fn local_file(
    state: &AppState,
    server_name: &str,
    media_id: &str,
) -> Result<MatrixMedia, MatrixError> {
    if !is_local(state, server_name) {
        return Err(MatrixError::not_found(NOT_FOUND_MESSAGE));
    }
    match matrix_media::get(&state.db, server_name, media_id).await? {
        Some(row) => Ok(row),
        None => Err(reserve::missing(state, server_name, media_id).await),
    }
}

/// Whether `server_name` is this server's own name.
fn is_local(state: &AppState, server_name: &str) -> bool {
    server_name == state.config.matrix.server_name
}

/// Serves the file `mxc://{server_name}/{media_id}`, this server's or another's.
///
/// Another server's file is fetched and cached on first use, see [`remote`].
/// `file_name` is the name a client asked for in the path; it wins over the
/// name the uploader gave.
///
/// # Errors
///
/// As [`download_local`] for this server's files, as [`remote::download`] for
/// another's.
pub async fn download(
    state: &AppState,
    server_name: &str,
    media_id: &str,
    file_name: Option<&str>,
) -> Result<Response, MatrixError> {
    if is_local(state, server_name) {
        download_local(state, server_name, media_id, file_name).await
    } else {
        remote::download(state, server_name, media_id, file_name).await
    }
}

/// Serves the local file `mxc://{server_name}/{media_id}`.
///
/// `file_name` is the name a client asked for in the path; it wins over the
/// name the uploader gave.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` for another server's file, an unknown id, or bytes the
/// uploader backend no longer holds.
pub async fn download_local(
    state: &AppState,
    server_name: &str,
    media_id: &str,
    file_name: Option<&str>,
) -> Result<Response, MatrixError> {
    let row = local_file(state, server_name, media_id).await?;
    let bytes = state.uploader.read(&row.storage_key).await?;
    let response_headers =
        headers::download_headers(&row.content_type, file_name.or(row.filename.as_deref()));
    Ok((response_headers, bytes).into_response())
}

/// `GET /_matrix/media/v3/download/{serverName}/{mediaId}`: the deprecated, unauthenticated download.
async fn legacy_download(
    State(state): State<AppState>,
    Path((server_name, media_id)): Path<(String, String)>,
) -> Result<Response, MatrixError> {
    download_local(&state, &server_name, &media_id, None).await
}

/// `GET /_matrix/media/v3/thumbnail/{serverName}/{mediaId}`: the deprecated, unauthenticated thumbnail.
///
/// This server's files only, like [`legacy_download`].
async fn legacy_thumbnail(
    State(state): State<AppState>,
    Path((server_name, media_id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Result<Response, MatrixError> {
    if !is_local(&state, &server_name) {
        return Err(MatrixError::not_found(NOT_FOUND_MESSAGE));
    }
    let wanted = thumbnails::parse_query(query.as_deref())?;
    let served = thumbnails::local_served(&state, &media_id, &wanted).await?;
    Ok(served.into_download())
}

/// `GET /_matrix/media/v3/config` and `/_matrix/client/v1/media/config`: the largest upload this server takes.
pub async fn config(State(state): State<AppState>, _: MatrixUser) -> Json<Value> {
    Json(json!({ "m.upload.size": state.config.upload_limits.max_file_bytes }))
}

/// `GET /_matrix/media/v3/download/{serverName}/{mediaId}/{fileName}`.
async fn legacy_download_named(
    State(state): State<AppState>,
    Path((server_name, media_id, file_name)): Path<(String, String, String)>,
) -> Result<Response, MatrixError> {
    download_local(&state, &server_name, &media_id, Some(&file_name)).await
}
