//! Other servers' media, fetched over federation and cached.
//!
//! A client's download or thumbnail of `mxc://other/id` ends up in [`cached`].
//! When no copy is stored, the file is fetched from `other` with
//! `GET /_matrix/federation/v1/media/download/{mediaId}`, whose answer is
//! `multipart/mixed`: a JSON metadata part, then the bytes or an empty part
//! with a `Location` header. A `Location` is followed with the instance's
//! plain [`HttpClient`](crate::http_client::HttpClient), so its SSRF guard
//! applies. The bytes are stored through the uploader backend under a key of
//! their own ([`uploads::remote_media_key`]) and recorded in
//! `matrix_remote_media` ([`crate::models::matrix_remote_media`]).
//!
//! Requests for one file that arrive together share one fetch
//! ([`Flights`](crate::matrix::federation::client::flight::Flights)). A file
//! over the upload limit is not stored: the client gets 502 `M_TOO_LARGE`. A
//! server that cannot be reached is 504 `M_UNKNOWN`. A copy is kept for good;
//! nothing here evicts one.

use std::fmt::Display;

use axum::{
    body::Bytes,
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse as _, Response},
};
use serde_json::Value;
use tracing::warn;

use super::{NOT_FOUND_MESSAGE, headers, multipart};
use crate::{
    http_client::{HttpError, HttpResponse},
    matrix::{
        error::MatrixError,
        federation::client::{CallOptions, FederationError},
    },
    models::matrix_remote_media::{self, NewRemoteMedia, RemoteMedia},
    state::AppState,
    uploads,
    util::media_type::essence,
};

mod disposition;
#[cfg(test)]
mod tests;

use self::disposition::filename_of;

/// What a fetch of one file came to; the same value goes to every waiting request.
pub type FetchOutcome = Result<RemoteMedia, FetchFailure>;

/// Room the `multipart/mixed` framing and the metadata part need on top of the file.
const MULTIPART_OVERHEAD: usize = 64 * 1024;
/// What a file with no usable `Content-Type` is cached as.
const OCTET_STREAM: &str = "application/octet-stream";
/// The longest media id a request may carry.
const MAX_ID_LEN: usize = 255;

/// Why a file of another server could not be had.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchFailure {
    /// The server has no such file, or this server does not ask others for files.
    NotFound,
    /// The file is larger than the upload limit.
    TooLarge,
    /// The server cannot be reached, or did not answer in time.
    Unreachable,
    /// The server answered with something unusable; what.
    BadGateway(String),
    /// This server failed to store or record the file; what.
    Internal(String),
}

impl From<FetchFailure> for MatrixError {
    fn from(failure: FetchFailure) -> Self {
        match failure {
            FetchFailure::NotFound => Self::not_found(NOT_FOUND_MESSAGE),
            FetchFailure::TooLarge => Self::new(
                StatusCode::BAD_GATEWAY,
                "M_TOO_LARGE",
                "The remote media is larger than this server accepts",
            ),
            FetchFailure::Unreachable => Self::new(
                StatusCode::GATEWAY_TIMEOUT,
                "M_UNKNOWN",
                "The remote server could not be reached",
            ),
            FetchFailure::BadGateway(detail) => {
                warn!(%detail, "a remote media fetch got an unusable answer");
                Self::new(
                    StatusCode::BAD_GATEWAY,
                    "M_UNKNOWN",
                    "The remote server gave an unusable answer",
                )
            }
            FetchFailure::Internal(detail) => {
                warn!(%detail, "caching remote media failed");
                Self::unknown("Internal server error")
            }
        }
    }
}

impl From<FederationError> for FetchFailure {
    fn from(err: FederationError) -> Self {
        match err {
            FederationError::Disabled
            | FederationError::OwnServer
            | FederationError::InvalidDestination(_)
            | FederationError::Remote { status: 404, .. } => Self::NotFound,
            FederationError::TooLarge => Self::TooLarge,
            FederationError::Timeout
            | FederationError::Dns(_)
            | FederationError::Tls(_)
            | FederationError::Network(_) => Self::Unreachable,
            FederationError::InvalidRequest(_)
            | FederationError::Blocked(_)
            | FederationError::Remote { .. }
            | FederationError::InvalidResponse(_)
            | FederationError::Signing(_)
            | FederationError::Interrupted => Self::BadGateway(err.to_string()),
        }
    }
}

impl From<HttpError> for FetchFailure {
    fn from(err: HttpError) -> Self {
        match err {
            HttpError::TooLarge => Self::TooLarge,
            HttpError::Timeout | HttpError::Connect(_) => Self::Unreachable,
            HttpError::Blocked(_) | HttpError::InvalidUrl | HttpError::Status(_) => {
                Self::BadGateway(err.to_string())
            }
        }
    }
}

/// A file as the remote server sent it.
struct Fetched {
    /// The type the file is cached as.
    content_type: String,
    /// The name the server gave it, if any.
    filename: Option<String>,
    /// The bytes.
    bytes: Bytes,
}

/// A failure of this server's own, as [`FetchFailure::Internal`].
fn internal<E: Display>(err: &E) -> FetchFailure {
    FetchFailure::Internal(err.to_string())
}

/// Whether `media_id` can go into a federation path as it is.
fn is_plain_id(media_id: &str) -> bool {
    !media_id.is_empty()
        && media_id.len() <= MAX_ID_LEN
        && media_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The copy of `mxc://{server_name}/{media_id}` this server holds, fetched first if it has none.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` when the server has no such file or federation is off;
/// 502 `M_TOO_LARGE` for a file over the upload limit; 504 `M_UNKNOWN` for a
/// server that cannot be reached; 502 `M_UNKNOWN` for an unusable answer.
pub async fn cached(
    state: &AppState,
    server_name: &str,
    media_id: &str,
) -> Result<RemoteMedia, MatrixError> {
    if !is_plain_id(media_id) {
        return Err(MatrixError::not_found(NOT_FOUND_MESSAGE));
    }
    if let Some(row) = matrix_remote_media::get(&state.db, server_name, media_id).await? {
        return Ok(row);
    }
    let matrix = state
        .matrix
        .as_ref()
        .ok_or_else(|| MatrixError::not_found(NOT_FOUND_MESSAGE))?;
    let key = format!("{server_name}/{media_id}");
    let work = fetch_and_store(state, server_name, media_id);
    let outcome = matrix.federation.media_flights().share(&key, work).await;
    outcome.map_err(MatrixError::from)
}

/// The cached bytes of `row`.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` when the uploader backend no longer holds them.
pub async fn read(state: &AppState, row: &RemoteMedia) -> Result<Bytes, MatrixError> {
    state
        .uploader
        .read(&row.storage_key)
        .await
        .map_err(MatrixError::from)
}

/// Serves the cached copy of `mxc://{server_name}/{media_id}`, fetching it first if need be.
///
/// `file_name` is the name a client asked for in the path; it wins over the
/// name the remote server gave.
///
/// # Errors
///
/// As [`cached`].
pub async fn download(
    state: &AppState,
    server_name: &str,
    media_id: &str,
    file_name: Option<&str>,
) -> Result<Response, MatrixError> {
    let row = cached(state, server_name, media_id).await?;
    let bytes = read(state, &row).await?;
    let response_headers =
        headers::download_headers(&row.content_type, file_name.or(row.filename.as_deref()));
    Ok((response_headers, bytes).into_response())
}

/// The job of one flight: fetches the file and stores it, unless a copy appeared meanwhile.
async fn fetch_and_store(state: &AppState, server_name: &str, media_id: &str) -> FetchOutcome {
    if let Some(row) = matrix_remote_media::get(&state.db, server_name, media_id)
        .await
        .map_err(|err| internal(&err))?
    {
        return Ok(row);
    }
    let file = fetch(state, server_name, media_id).await?;
    store(state, server_name, media_id, file).await
}

/// Asks `server_name` for the file and reads the answer.
async fn fetch(
    state: &AppState,
    server_name: &str,
    media_id: &str,
) -> Result<Fetched, FetchFailure> {
    let matrix = state.matrix.as_ref().ok_or(FetchFailure::NotFound)?;
    let limit = state.config.upload_limits.max_file_bytes;
    let path = format!("/_matrix/federation/v1/media/download/{media_id}");
    let options = CallOptions::default().with_max_bytes(limit.saturating_add(MULTIPART_OVERHEAD));
    let response = matrix
        .federation
        .get_media(server_name, &path, &options)
        .await?;
    let file = read_answer(state, &response, limit).await?;
    if file.bytes.len() > limit {
        return Err(FetchFailure::TooLarge);
    }
    Ok(file)
}

/// The file in a federation media `response`: its second part, or what its `Location` serves.
async fn read_answer(
    state: &AppState,
    response: &HttpResponse,
    limit: usize,
) -> Result<Fetched, FetchFailure> {
    let bad = |detail: &str| FetchFailure::BadGateway(detail.to_owned());
    let content_type = response
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let parts = multipart::parse(content_type, &response.body)
        .ok_or_else(|| bad("the answer is not multipart/mixed"))?;
    let (Some(metadata), Some(content)) = (parts.first(), parts.get(1)) else {
        return Err(bad("the answer has fewer than two parts"));
    };
    if serde_json::from_slice::<Value>(metadata.body).is_err() {
        return Err(bad("the metadata part is not JSON"));
    }
    if let Some(location) = content.header("location") {
        return follow(state, location, limit).await;
    }
    Ok(Fetched {
        content_type: stored_type(content.header("content-type")),
        filename: content.header("content-disposition").and_then(filename_of),
        bytes: Bytes::copy_from_slice(content.body),
    })
}

/// Fetches the file a `Location` part points at, with the plain HTTP client.
async fn follow(state: &AppState, location: &str, limit: usize) -> Result<Fetched, FetchFailure> {
    let answer = state.http_client.get_limited(location, &[], limit).await?;
    if answer.status == 404 {
        return Err(FetchFailure::NotFound);
    }
    if !(200..300).contains(&answer.status) {
        return Err(FetchFailure::BadGateway(format!(
            "the redirect target answered {}",
            answer.status
        )));
    }
    let header = |name: &str| {
        answer
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    Ok(Fetched {
        content_type: stored_type(header("content-type")),
        filename: header("content-disposition").and_then(filename_of),
        bytes: answer.body,
    })
}

/// The type to cache a file as, given the `Content-Type` it came with.
fn stored_type(declared: Option<&str>) -> String {
    declared
        .map(essence)
        .filter(|media_type| !media_type.is_empty())
        .unwrap_or_else(|| OCTET_STREAM.to_owned())
}

/// Stores `file` through the uploader and records it; the winner's row if another request got there first.
async fn store(state: &AppState, server_name: &str, media_id: &str, file: Fetched) -> FetchOutcome {
    let key = uploads::remote_media_key(file.filename.as_deref(), &file.content_type);
    let size = i64::try_from(file.bytes.len()).unwrap_or(i64::MAX);
    state
        .uploader
        .put(&key, file.bytes, &file.content_type)
        .await
        .map_err(|err| internal(&err))?;
    let recorded = matrix_remote_media::insert(
        &state.db,
        &NewRemoteMedia {
            server_name,
            media_id,
            content_type: &file.content_type,
            filename: file.filename.as_deref(),
            size,
            storage_key: &key,
        },
    )
    .await;
    if let Ok(Some(row)) = recorded {
        return Ok(row);
    }
    if let Err(cleanup) = state.uploader.delete(&key).await {
        warn!(%key, error = %cleanup, "could not remove the file of a failed media cache");
    }
    match recorded {
        Ok(_other_copy_won) => matrix_remote_media::get(&state.db, server_name, media_id)
            .await
            .map_err(|err| internal(&err))?
            .ok_or_else(|| FetchFailure::Internal("the cached copy vanished".to_owned())),
        Err(err) => Err(internal(&err)),
    }
}
