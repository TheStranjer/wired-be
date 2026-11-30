//! Federation media endpoints: other servers fetch this server's media.
//!
//! `GET /_matrix/federation/v1/media/download/{mediaId}` and
//! `GET /_matrix/federation/v1/media/thumbnail/{mediaId}?width=&height=&method=`
//! answer a verified `X-Matrix` request ([`FederationOrigin`]) for a file
//! this server holds; another server's media is 404 `M_NOT_FOUND`, as is
//! an unknown id. The answer is `multipart/mixed` (spec: "Content
//! Repository"): a JSON metadata part, `{}`, then the bytes, whose part
//! carries the stored `Content-Type` and, when the file has a name, a
//! `Content-Disposition`. Redirecting to a CDN with a `Location` part is not
//! done: the bytes are always sent. The client side is
//! [`crate::matrix::media::remote`]; the tests of these endpoints are in
//! `crate::matrix::media`, which holds the media fixtures.

use axum::{
    Router,
    extract::{Path, RawQuery, State},
    http::header::CONTENT_TYPE,
    response::{IntoResponse as _, Response},
    routing::get,
};

use super::auth::FederationOrigin;
use crate::{
    matrix::{
        error::MatrixError,
        media::{
            self, headers,
            multipart::{self, PartSpec},
            thumbnails::{self, Served},
        },
    },
    state::AppState,
};

/// The metadata part of every answer: no fields are defined yet.
const METADATA: &[u8] = b"{}";

/// The media area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/media/download/{media_id}", get(download))
        .route("/v1/media/thumbnail/{media_id}", get(thumbnail))
}

/// The `multipart/mixed` answer carrying `served`.
fn multipart_answer(served: &Served) -> Response {
    let boundary = multipart::new_boundary();
    let disposition = served.filename.as_deref().map(|name| {
        headers::content_disposition(headers::is_safe_inline(&served.content_type), Some(name))
    });
    let mut file_headers = vec![("Content-Type", served.content_type.as_str())];
    if let Some(value) = &disposition {
        file_headers.push(("Content-Disposition", value.as_str()));
    }
    let body = multipart::build(
        &boundary,
        &[
            PartSpec {
                headers: &[("Content-Type", "application/json")],
                body: METADATA,
            },
            PartSpec {
                headers: &file_headers,
                body: &served.bytes,
            },
        ],
    );
    ([(CONTENT_TYPE, multipart::content_type(&boundary))], body).into_response()
}

/// `GET /v1/media/download/{mediaId}`: this server's file, as it was stored.
async fn download(
    State(state): State<AppState>,
    Path(media_id): Path<String>,
    _: FederationOrigin,
) -> Result<Response, MatrixError> {
    let row = media::local_file(&state, &state.config.matrix.server_name, &media_id).await?;
    let bytes = state.uploader.read(&row.storage_key).await?;
    Ok(multipart_answer(&Served {
        content_type: row.content_type,
        filename: row.filename,
        bytes,
    }))
}

/// `GET /v1/media/thumbnail/{mediaId}?width=&height=&method=`: a thumbnail of this server's image.
async fn thumbnail(
    State(state): State<AppState>,
    Path(media_id): Path<String>,
    RawQuery(query): RawQuery,
    _: FederationOrigin,
) -> Result<Response, MatrixError> {
    let wanted = thumbnails::parse_query(query.as_deref())?;
    let served = thumbnails::local_served(&state, &media_id, &wanted).await?;
    Ok(multipart_answer(&served))
}
