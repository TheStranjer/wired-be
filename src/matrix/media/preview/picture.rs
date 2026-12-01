//! The image of a preview: downloaded through the guarded client into the content repository.

use std::time::Duration;

use axum::body::Bytes;
use tracing::{debug, warn};

use crate::{
    matrix::{
        auth::MatrixUser,
        media::{NewUpload, store_upload},
    },
    services::media_processing::analyze_image,
    state::AppState,
    util::media_type::essence,
};

/// The most bytes of an `og:image` the server downloads: 10 MiB, Synapse's `max_spider_size`.
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// The budget of one image download.
const IMAGE_TIMEOUT: Duration = Duration::from_secs(10);
/// The `Accept` header the image is asked for with.
const IMAGE_ACCEPT: &str = "image/*";

/// An `og:image` stored in the content repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PreviewImage {
    /// The `mxc://` URI of the stored copy.
    pub(super) mxc: String,
    /// The content type it is stored and served as.
    pub(super) content_type: String,
    /// The size of the file in bytes.
    pub(super) size: usize,
    /// Its `(width, height)` in pixels, when the bytes name a readable image.
    pub(super) dimensions: Option<(u32, u32)>,
}

/// Downloads the image at `url` and stores it for `caller`; `None` when it cannot be used.
///
/// A refused address, a failed or slow download, an answer over the size cap
/// and a file that is not an image all leave the preview without an image
/// rather than failing it.
pub(super) async fn fetch(
    state: &AppState,
    caller: &MatrixUser,
    url: &str,
) -> Option<PreviewImage> {
    let cap = state
        .config
        .upload_limits
        .max_file_bytes
        .min(MAX_IMAGE_BYTES);
    let request = state
        .http_client
        .get_limited(url, &[("accept", IMAGE_ACCEPT)], cap);
    let response = match tokio::time::timeout(IMAGE_TIMEOUT, request).await {
        Ok(Ok(response)) if response.status < 400 => response,
        Ok(Ok(response)) => {
            debug!(
                status = response.status,
                "the preview image answered an error"
            );
            return None;
        }
        Ok(Err(err)) => {
            debug!(error = %err, "the preview image could not be fetched");
            return None;
        }
        Err(_elapsed) => {
            debug!("the preview image took too long");
            return None;
        }
    };
    let declared = response
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(essence);
    let content_type = image_type(declared.as_deref(), &response.body)?;
    store(state, caller, content_type, response.body).await
}

/// The image type of a download: the declared one when it is `image/*`, else the sniffed one.
fn image_type(declared: Option<&str>, bytes: &[u8]) -> Option<String> {
    declared
        .filter(|media_type| media_type.starts_with("image/"))
        .map(str::to_owned)
        .or_else(|| {
            infer::get(bytes)
                .map(|kind| kind.mime_type())
                .filter(|media_type| media_type.starts_with("image/"))
                .map(str::to_owned)
        })
}

/// Stores `bytes` as `content_type` for `caller` and describes the stored image.
async fn store(
    state: &AppState,
    caller: &MatrixUser,
    content_type: String,
    bytes: Bytes,
) -> Option<PreviewImage> {
    let size = bytes.len();
    let max_pixels = u64::try_from(state.config.max_image_pixels).unwrap_or(u64::MAX);
    let dimensions = analyze_image(&bytes, max_pixels)
        .ok()
        .map(|info| (info.width, info.height));
    let upload = NewUpload {
        owner: caller.user.id,
        uploader: caller.user_id.as_ref(),
        filename: None,
        content_type: &content_type,
    };
    match store_upload(state, &upload, bytes).await {
        Ok(mxc) => Some(PreviewImage {
            mxc,
            content_type,
            size,
            dimensions,
        }),
        Err(err) => {
            warn!(error = %err, "could not store the preview image");
            None
        }
    }
}
