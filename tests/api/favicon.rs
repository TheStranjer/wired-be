//! `GET /favicon.ico` (`src/favicon.rs`): the generated default icon, a
//! configured ICO or PNG served byte for byte with its own type, and the
//! startup error for a `FAVICON_PATH` that cannot be served.

#![cfg(test)]

use std::{path::Path, sync::Arc};

use axum::{Router, http::StatusCode};
use sqlx::PgPool;
use wired_be::{
    config::FAVICON_PATH_VAR,
    favicon::{Favicon, FaviconError},
    state::AppState,
};

use crate::common;

/// The PNG signature, which opens every PNG file.
const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
/// An ICO header (reserved, type 1, one image) followed by filler.
const ICO_BYTES: &[u8] = &[0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0xAA, 0xBB, 0xCC];
/// A PNG signature followed by filler: enough for the type sniffing.
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nnot-a-real-image";

/// The application serving the icon in `path`, loaded the way startup loads
/// it.
async fn app_serving(pool: PgPool, path: &Path) -> Router {
    let mut config = common::test_config();
    config.favicon_path = Some(path.to_path_buf());
    let favicon = Favicon::load(&config)
        .await
        .expect("the icon file is servable");
    wired_be::app(AppState {
        favicon: Arc::new(favicon),
        ..common::test_app_state(pool, config)
    })
}

/// Asserts the caching and sniffing headers every icon response carries.
fn assert_icon_headers(response: &common::TestResponse) {
    assert_eq!(
        response.header("cache-control"),
        Some("public, max-age=86400"),
        "the icon is cached for a day"
    );
    assert_eq!(
        response.header("x-content-type-options"),
        Some("nosniff"),
        "browsers must not sniff another type"
    );
}

/// With no `FAVICON_PATH`, the generated PNG answers.
#[tokio::test]
async fn the_default_icon_is_a_png() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());
    let response = common::TestRequest::get("/favicon.ico").send(&app).await;
    assert_eq!(response.status, StatusCode::OK, "the icon is served");
    assert_eq!(
        response.header("content-type"),
        Some("image/png"),
        "the default is a PNG"
    );
    assert!(!response.body.is_empty(), "the icon has a body");
    assert!(
        response.body.starts_with(PNG_MAGIC),
        "the body is a PNG file"
    );
    assert_icon_headers(&response);
}

/// A configured ICO comes back unchanged with the ICO type.
#[tokio::test]
async fn a_configured_ico_is_served_byte_for_byte() {
    let db = common::test_db().await;
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("favicon.ico");
    std::fs::write(&path, ICO_BYTES).expect("the icon is written");
    let app = app_serving(db.pool().clone(), &path).await;
    let response = common::TestRequest::get("/favicon.ico").send(&app).await;
    assert_eq!(response.status, StatusCode::OK, "the icon is served");
    assert_eq!(
        response.header("content-type"),
        Some("image/x-icon"),
        "ICO magic bytes mean image/x-icon"
    );
    assert_eq!(response.body.as_ref(), ICO_BYTES, "the file's exact bytes");
    assert_icon_headers(&response);
}

/// A configured PNG comes back unchanged with the PNG type, whatever its
/// file name says.
#[tokio::test]
async fn a_configured_png_is_served_byte_for_byte() {
    let db = common::test_db().await;
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("favicon.ico");
    std::fs::write(&path, PNG_BYTES).expect("the icon is written");
    let app = app_serving(db.pool().clone(), &path).await;
    let response = common::TestRequest::get("/favicon.ico").send(&app).await;
    assert_eq!(response.status, StatusCode::OK, "the icon is served");
    assert_eq!(
        response.header("content-type"),
        Some("image/png"),
        "the type follows the bytes, not the .ico name"
    );
    assert_eq!(response.body.as_ref(), PNG_BYTES, "the file's exact bytes");
    assert_icon_headers(&response);
}

/// An unreadable `FAVICON_PATH` fails startup with an error naming it.
#[tokio::test]
async fn an_unreadable_path_fails_startup_naming_the_setting() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let mut config = common::test_config();
    config.favicon_path = Some(dir.path().join("missing.ico"));
    let error = Favicon::load(&config)
        .await
        .expect_err("a missing file cannot be served");
    assert!(
        matches!(error, FaviconError::Unreadable { .. }),
        "the file is unreadable"
    );
    assert!(
        error.to_string().contains(FAVICON_PATH_VAR),
        "the error names FAVICON_PATH: {error}"
    );
}

/// A file in no known image format fails startup with an error naming
/// `FAVICON_PATH` too.
#[tokio::test]
async fn an_unrecognised_file_fails_startup_naming_the_setting() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("favicon.ico");
    std::fs::write(&path, b"<html>not an icon</html>").expect("the file is written");
    let mut config = common::test_config();
    config.favicon_path = Some(path);
    let error = Favicon::load(&config)
        .await
        .expect_err("an HTML file is not an icon");
    assert!(
        matches!(error, FaviconError::Unrecognised { .. }),
        "the format is not recognised"
    );
    assert!(
        error.to_string().contains(FAVICON_PATH_VAR),
        "the error names FAVICON_PATH: {error}"
    );
}
