//! The thumbnail endpoint's request and answer.
//!
//! A request is parsed by [`parse_query`]; [`thumbnail`] answers it from the
//! stored thumbnails, making the requested size once when none is big enough,
//! and serves the original when it is no larger than the request.

use axum::{
    body::Bytes,
    response::{IntoResponse as _, Response},
};
use url::form_urlencoded;

use super::{best_match, is_thumbnailable, resize_blocking, store};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        media::{NOT_FOUND_MESSAGE, headers, is_local, local_file, remote},
    },
    models::{
        matrix_media::MatrixMedia,
        matrix_media_thumbnail::{self, MatrixMediaThumbnail},
    },
    services::media_processing::{IMAGE_TOO_LARGE, ResizeMethod, ResizeRequest},
    state::AppState,
    util::media_type::essence,
};

/// The type of file an animated thumbnail is asked of.
const GIF: &str = "image/gif";
/// The message of the 413 for an image too large to thumbnail.
const TOO_LARGE_MESSAGE: &str = "The image is too large to thumbnail";
/// The message of the 404 for an image no decoder reads.
const UNREADABLE_MESSAGE: &str = "Cannot generate a thumbnail of this file";

/// What a thumbnail request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThumbnailQuery {
    /// The size and method.
    pub request: ResizeRequest,
    /// Whether the client prefers an animated thumbnail.
    pub animated: bool,
}

/// The value of query parameter `name`, if the request has it.
fn param<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// The positive pixel count of query parameter `name`.
fn dimension(pairs: &[(String, String)], name: &str) -> Result<u32, MatrixError> {
    let text = param(pairs, name)
        .ok_or_else(|| MatrixError::missing_param(&format!("Missing query parameter {name}")))?;
    text.parse::<u32>()
        .ok()
        .filter(|pixels| *pixels > 0)
        .ok_or_else(|| MatrixError::invalid_param(&format!("{name} must be a positive integer")))
}

/// The thumbnail request a query string makes: `width` and `height`, and
/// optionally `method` (`scale` unless it says `crop`) and `animated`.
///
/// # Errors
///
/// 400 `M_MISSING_PARAM` when `width` or `height` is absent, 400
/// `M_INVALID_PARAM` when a parameter has a value it cannot take.
pub fn parse_query(query: Option<&str>) -> Result<ThumbnailQuery, MatrixError> {
    let pairs: Vec<(String, String)> = form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .into_owned()
        .collect();
    let width = dimension(&pairs, "width")?;
    let height = dimension(&pairs, "height")?;
    let method = match param(&pairs, "method") {
        None => ResizeMethod::Scale,
        Some(name) => ResizeMethod::parse(name)
            .ok_or_else(|| MatrixError::invalid_param("method must be crop or scale"))?,
    };
    let animated = match param(&pairs, "animated") {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return Err(MatrixError::invalid_param("animated must be true or false")),
    };
    Ok(ThumbnailQuery {
        request: ResizeRequest {
            width,
            height,
            method,
        },
        animated,
    })
}

/// How a failed resize is answered.
fn refused(err: AppError) -> MatrixError {
    if let AppError::Unprocessable(detail) = &err {
        if detail == IMAGE_TOO_LARGE {
            return MatrixError::too_large(TOO_LARGE_MESSAGE);
        }
        return MatrixError::not_found(UNREADABLE_MESSAGE);
    }
    err.into()
}

/// Makes and stores the thumbnail `request` asks of `original`.
///
/// `None` when the image is no larger than the request, so there is no
/// thumbnail to make.
///
/// # Errors
///
/// 413 `M_TOO_LARGE` for an image over the pixel limit, 404 `M_NOT_FOUND` for
/// one no decoder reads.
async fn make_on_demand(
    state: &AppState,
    original: &MatrixMedia,
    request: ResizeRequest,
) -> Result<Option<MatrixMediaThumbnail>, MatrixError> {
    let bytes = state.uploader.read(&original.storage_key).await?;
    let mut made = resize_blocking(state, bytes, vec![request])
        .await
        .map_err(refused)?;
    let Some(fresh) = made.pop().flatten() else {
        return Ok(None);
    };
    let kept = store(state, original, request.method, fresh).await?;
    Ok(Some(kept))
}

/// Whether an animated GIF `original` is better served as it is than as a still thumbnail.
///
/// That is when it is smaller than the largest thumbnail there is.
fn original_beats_stills(
    original: &MatrixMedia,
    stored: &[MatrixMediaThumbnail],
    query: &ThumbnailQuery,
) -> bool {
    query.animated
        && essence(&original.content_type) == GIF
        && stored
            .iter()
            .map(|found| found.size)
            .max()
            .is_some_and(|largest| original.size < largest)
}

/// A thumbnail, or an original served in its place, ready to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Served {
    /// The content type of the bytes.
    pub content_type: String,
    /// The file's name, if it has one worth sending.
    pub filename: Option<String>,
    /// The bytes.
    pub bytes: Bytes,
}

impl Served {
    /// The response a client download of this file gets, with the safety headers.
    #[must_use]
    pub fn into_download(self) -> Response {
        let response_headers =
            headers::download_headers(&self.content_type, self.filename.as_deref());
        (response_headers, self.bytes).into_response()
    }
}

/// Serves the thumbnail of `mxc://{server_name}/{media_id}` that `query` asks for.
///
/// For this server's own file, see [`local_served`]; for another server's,
/// the thumbnail is made here from the cached original, which is fetched
/// first if need be. The headers are a download's.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` for an unknown id, a file that is not an image, or an
/// image no decoder reads; 413 `M_TOO_LARGE` for an image over the pixel
/// limit; for another server's file also what [`remote::cached`] answers.
pub async fn thumbnail(
    state: &AppState,
    server_name: &str,
    media_id: &str,
    query: &ThumbnailQuery,
) -> Result<Response, MatrixError> {
    let served = if is_local(state, server_name) {
        local_served(state, media_id, query).await?
    } else {
        remote_served(state, server_name, media_id, query).await?
    };
    Ok(served.into_download())
}

/// The thumbnail of this server's file `media_id` that `query` asks for.
///
/// The smallest stored thumbnail that is big enough answers; when none is, the
/// size asked for is made once and stored. The original is served when it is
/// no larger than the request, and for `animated=true` on a GIF smaller than
/// the largest thumbnail.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` for an unknown id, a file that is not an image, or an
/// image no decoder reads; 413 `M_TOO_LARGE` for an image over the pixel
/// limit.
pub async fn local_served(
    state: &AppState,
    media_id: &str,
    query: &ThumbnailQuery,
) -> Result<Served, MatrixError> {
    let server_name = &state.config.matrix.server_name;
    let original = local_file(state, server_name, media_id).await?;
    if !is_thumbnailable(&original.content_type) {
        return Err(MatrixError::not_found(NOT_FOUND_MESSAGE));
    }
    let mut stored = matrix_media_thumbnail::list(&state.db, server_name, media_id).await?;
    let mut chosen = best_match(&stored, query.request).cloned();
    if chosen.is_none() {
        chosen = make_on_demand(state, &original, query.request).await?;
        stored.extend(chosen.clone());
    }
    match chosen {
        Some(found) if !original_beats_stills(&original, &stored, query) => {
            let bytes = state.uploader.read(&found.storage_key).await?;
            Ok(Served {
                content_type: found.content_type,
                filename: None,
                bytes,
            })
        }
        Some(_) | None => {
            let bytes = state.uploader.read(&original.storage_key).await?;
            Ok(Served {
                content_type: original.content_type,
                filename: original.filename,
                bytes,
            })
        }
    }
}

/// The thumbnail `query` asks for of another server's file, made from the cached original.
///
/// Nothing is stored but the original, so each request makes its thumbnail
/// afresh. The original is served when it is no larger than the request, and
/// for `animated=true` on a GIF smaller than the thumbnail.
///
/// # Errors
///
/// As [`thumbnail`].
async fn remote_served(
    state: &AppState,
    server_name: &str,
    media_id: &str,
    query: &ThumbnailQuery,
) -> Result<Served, MatrixError> {
    let row = remote::cached(state, server_name, media_id).await?;
    if !is_thumbnailable(&row.content_type) {
        return Err(MatrixError::not_found(NOT_FOUND_MESSAGE));
    }
    let bytes = remote::read(state, &row).await?;
    let mut made = resize_blocking(state, bytes.clone(), vec![query.request])
        .await
        .map_err(refused)?;
    let original = Served {
        content_type: row.content_type.clone(),
        filename: row.filename.clone(),
        bytes,
    };
    let Some(fresh) = made.pop().flatten() else {
        return Ok(original);
    };
    let fresh_size = i64::try_from(fresh.bytes.len()).unwrap_or(i64::MAX);
    if query.animated && essence(&row.content_type) == GIF && row.size < fresh_size {
        return Ok(original);
    }
    Ok(Served {
        content_type: fresh.content_type.to_owned(),
        filename: None,
        bytes: Bytes::from(fresh.bytes),
    })
}
