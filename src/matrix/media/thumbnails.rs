//! Thumbnails of local Matrix images.
//!
//! An image upload queues one [`KIND_GENERATE`] job on `matrix_background`
//! ([`schedule`]); [`handle_generate`] makes the five sizes the client-server
//! spec's "Thumbnails" section asks a server for ([`PRESETS`]) and stores them
//! through the uploader backend, one `matrix_media_thumbnails` row each
//! ([`crate::models::matrix_media_thumbnail`]). A thumbnail is never an upscale,
//! so an image smaller than a size gets no thumbnail of it and is served as it
//! is.
//!
//! [`thumbnail`] answers `GET /_matrix/client/v1/media/thumbnail/...`: it picks
//! the smallest stored thumbnail that is big enough ([`best_match`]) and, when
//! there is none, makes the requested size once, stores it and serves it. The resizing
//! itself is [`crate::services::media_processing::resize_images`].

use axum::body::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    error::{AppError, AppResult},
    jobs::{
        AttemptInfo, HandlerFuture, JobError, QUEUE_MATRIX_BACKGROUND, enqueue_keyed, parse_args,
        retry,
    },
    models::{
        job::NewJob,
        matrix_media::{self, MatrixMedia},
        matrix_media_thumbnail::{self, MatrixMediaThumbnail},
    },
    services::media_processing::{self, ResizeMethod, ResizeRequest, Thumbnail, resize_images},
    state::AppState,
    util::media_type::essence,
};

mod select;
mod serve;
#[cfg(test)]
mod tests;

pub use select::best_match;
pub use serve::{Served, ThumbnailQuery, local_served, parse_query, thumbnail};

/// The job kind of the thumbnail pass of one upload, handled by [`handle_generate`].
pub const KIND_GENERATE: &str = "matrix.media.thumbnails";

/// The name of the job in the text of a failure.
const JOB_NAME: &str = "Matrix thumbnail generation";

/// The sizes the spec asks a server to make of every image.
pub const PRESETS: [ResizeRequest; 5] = [
    ResizeRequest {
        width: 32,
        height: 32,
        method: ResizeMethod::Crop,
    },
    ResizeRequest {
        width: 96,
        height: 96,
        method: ResizeMethod::Crop,
    },
    ResizeRequest {
        width: 320,
        height: 240,
        method: ResizeMethod::Scale,
    },
    ResizeRequest {
        width: 640,
        height: 480,
        method: ResizeMethod::Scale,
    },
    ResizeRequest {
        width: 800,
        height: 600,
        method: ResizeMethod::Scale,
    },
];

/// The image types a thumbnail can be made of: what `image` decodes here.
const THUMBNAILABLE_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/gif",
    "image/webp",
];

/// The `{server_name, media_id}` arguments of the job.
#[derive(Debug, Deserialize)]
struct GenerateArgs {
    /// The server of the file's `mxc://` URI.
    server_name: String,
    /// The file's id on that server.
    media_id: String,
}

/// Whether thumbnails can be made of a file of `content_type`.
#[must_use]
pub fn is_thumbnailable(content_type: &str) -> bool {
    THUMBNAILABLE_TYPES.contains(&essence(content_type).as_str())
}

/// Queues the thumbnail pass of `mxc://{server_name}/{media_id}` on `matrix_background`.
///
/// The job is keyed by the file, so a file is queued once at a time. A failed
/// enqueue is logged, not returned: the file is stored, and a thumbnail is
/// made on demand when a client asks for one before the job has run.
pub async fn schedule(state: &AppState, server_name: &str, media_id: &str) {
    let key = format!("matrix_media_thumbnails:{server_name}/{media_id}");
    let request = NewJob {
        queue: QUEUE_MATRIX_BACKGROUND,
        kind: KIND_GENERATE,
        args: json!({ "server_name": server_name, "media_id": media_id }),
        run_at: None,
        max_attempts: None,
        unique_key: Some(&key),
    };
    drop(enqueue_keyed(&state.db, request, "Matrix thumbnail generation").await);
}

/// The [`JobRegistry`](crate::jobs::JobRegistry) handler for [`KIND_GENERATE`].
///
/// Makes every size of [`PRESETS`] the image is larger than. A file that is gone
/// or an image no decoder reads is [`JobError::Discard`]; a failed read, write
/// or database call is [`JobError::Retry`], and a retry makes the same
/// thumbnails again (a size already stored is kept).
pub fn handle_generate(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        let args = parse_args::<GenerateArgs>(&args, JOB_NAME)?;
        generate_presets(&state, &args.server_name, &args.media_id).await
    })
}

/// The job's body: makes and stores the [`PRESETS`] of one file.
///
/// # Errors
///
/// As [`handle_generate`].
async fn generate_presets(
    state: &AppState,
    server_name: &str,
    media_id: &str,
) -> Result<(), JobError> {
    let found = matrix_media::get(&state.db, server_name, media_id)
        .await
        .map_err(|err| retry(JOB_NAME, &err))?;
    let Some(original) = found else {
        return Err(JobError::Discard(format!(
            "{JOB_NAME} names mxc://{server_name}/{media_id}, which is not stored"
        )));
    };
    if !is_thumbnailable(&original.content_type) {
        return Ok(());
    }
    let bytes = state
        .uploader
        .read(&original.storage_key)
        .await
        .map_err(|err| retry(JOB_NAME, &err))?;
    let made = resize_blocking(state, bytes, PRESETS.to_vec())
        .await
        .map_err(|err| resize_failure(&err))?;
    for (request, fresh) in PRESETS.iter().zip(made) {
        if let Some(fresh_thumbnail) = fresh {
            let _row = store(state, &original, request.method, fresh_thumbnail)
                .await
                .map_err(|err| retry(JOB_NAME, &err))?;
        }
    }
    Ok(())
}

/// How the job treats a failed resize: an image no decoder reads or one over the
/// pixel limit is discarded, anything else retried.
fn resize_failure(err: &AppError) -> JobError {
    if let AppError::Unprocessable(detail) = err {
        JobError::Discard(format!("{JOB_NAME}: {detail}"))
    } else {
        retry(JOB_NAME, err)
    }
}

/// Resizes `bytes` to each of `requests` on the blocking pool.
///
/// The pass starts once it holds a permit from
/// [`media_processing::decode_semaphore`], which bounds the decodes running at
/// once process-wide, and keeps it until the pass returns.
///
/// # Errors
///
/// As [`resize_images`]; [`AppError::Internal`] when the decode gate or the
/// blocking task is gone.
async fn resize_blocking(
    state: &AppState,
    bytes: Bytes,
    requests: Vec<ResizeRequest>,
) -> AppResult<Vec<Option<Thumbnail>>> {
    let permit =
        media_processing::acquire_decode_permit(media_processing::decode_semaphore()).await?;
    let max_pixels = u64::try_from(state.config.max_image_pixels).unwrap_or(u64::MAX);
    tokio::task::spawn_blocking(move || {
        let resized = resize_images(&bytes, max_pixels, &requests);
        drop(permit);
        resized
    })
    .await
    .map_err(|err| AppError::Internal(format!("thumbnail task did not finish: {err}")))?
}

/// The storage key of a thumbnail of the file stored under `original`.
fn thumbnail_key(original: &str, thumbnail: &Thumbnail, method: ResizeMethod) -> String {
    let stem = original
        .rsplit_once('.')
        .map_or(original, |(stem, _extension)| stem);
    format!(
        "{stem}_{}x{}_{}.{}",
        thumbnail.width,
        thumbnail.height,
        method.as_str(),
        thumbnail.extension()
    )
}

/// Stores `thumbnail` of `original` and records it.
///
/// A thumbnail of the same size and method that is already recorded stays as it
/// is; the bytes written are the same.
///
/// # Errors
///
/// A failed write or database call.
async fn store(
    state: &AppState,
    original: &MatrixMedia,
    method: ResizeMethod,
    thumbnail: Thumbnail,
) -> AppResult<MatrixMediaThumbnail> {
    let key = thumbnail_key(&original.storage_key, &thumbnail, method);
    let row = MatrixMediaThumbnail {
        server_name: original.server_name.clone(),
        media_id: original.media_id.clone(),
        width: i32::try_from(thumbnail.width).unwrap_or(i32::MAX),
        height: i32::try_from(thumbnail.height).unwrap_or(i32::MAX),
        method: method.as_str().to_owned(),
        content_type: thumbnail.content_type.to_owned(),
        storage_key: key.clone(),
        size: i64::try_from(thumbnail.bytes.len()).unwrap_or(i64::MAX),
    };
    state
        .uploader
        .put(&key, Bytes::from(thumbnail.bytes), thumbnail.content_type)
        .await?;
    let _new = matrix_media_thumbnail::insert(&state.db, &row).await?;
    Ok(row)
}
