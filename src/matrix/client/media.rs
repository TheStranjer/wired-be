//! Client API media endpoints, under `/_matrix/client/v1/media`.
//!
//! The authenticated `config`, `download` and `thumbnail` endpoints of the
//! client-server spec's "Content repository" module; the storage, the upload
//! and the deprecated unauthenticated download are in [`crate::matrix::media`],
//! the thumbnails in [`crate::matrix::media::thumbnails`] and the URL previews
//! (`preview_url`) in [`crate::matrix::media::preview`]. The tests of all
//! these areas are in `crate::matrix::media`, which drives them through the
//! whole Matrix router.

use axum::{
    Router,
    extract::{Path, RawQuery, State},
    response::Response,
    routing::get,
};

use crate::{
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        media::{self, preview, thumbnails},
    },
    state::AppState,
};

/// The media area's routes.
///
/// `state` is handed to the routes that carry a rate limiter.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/v1/media/config", get(media::config))
        .route("/v1/media/preview_url", preview::route(state))
        .route("/v1/media/download/{server_name}/{media_id}", get(download))
        .route(
            "/v1/media/download/{server_name}/{media_id}/{file_name}",
            get(download_named),
        )
        .route(
            "/v1/media/thumbnail/{server_name}/{media_id}",
            get(thumbnail),
        )
}

/// `GET /_matrix/client/v1/media/download/{serverName}/{mediaId}`.
async fn download(
    State(state): State<AppState>,
    _: MatrixUser,
    Path((server_name, media_id)): Path<(String, String)>,
) -> Result<Response, MatrixError> {
    media::download(&state, &server_name, &media_id, None).await
}

/// `GET /_matrix/client/v1/media/thumbnail/{serverName}/{mediaId}`.
async fn thumbnail(
    State(state): State<AppState>,
    _: MatrixUser,
    Path((server_name, media_id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Result<Response, MatrixError> {
    let wanted = thumbnails::parse_query(query.as_deref())?;
    thumbnails::thumbnail(&state, &server_name, &media_id, &wanted).await
}

/// `GET /_matrix/client/v1/media/download/{serverName}/{mediaId}/{fileName}`.
async fn download_named(
    State(state): State<AppState>,
    _: MatrixUser,
    Path((server_name, media_id, file_name)): Path<(String, String, String)>,
) -> Result<Response, MatrixError> {
    media::download(&state, &server_name, &media_id, Some(&file_name)).await
}
