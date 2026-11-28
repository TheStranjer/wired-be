//! `GET /favicon.ico`: the instance's icon.
//!
//! Pleroma and Akkoma take a peer's icon from the first `link[rel=icon]` of
//! `https://<host>/`; Misskey-family servers fall back to
//! `https://<host>/favicon.ico`. This route answers the latter, and the
//! installer's root page points the former at it with an absolute URL.
//!
//! The image is the file `FAVICON_PATH` names, read once at startup by
//! [`Favicon::load`] and served from memory, or the placeholder
//! [`crate::default_assets::favicon`] renders while the setting is unset. Its
//! `Content-Type` comes from the file's magic bytes, never from its name.

use std::{
    error::Error,
    fmt, io,
    path::{Path, PathBuf},
};

use axum::{
    Router,
    extract::State,
    http::{HeaderValue, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use bytes::Bytes;

use crate::{
    config::{Config, FAVICON_PATH_VAR},
    default_assets,
    error::{AppError, AppResult},
    state::AppState,
    util::headers::NOSNIFF,
};

/// `cache-control` of the icon: peers keep it for about a day.
const CACHE_CONTROL: &str = "public, max-age=86400";
/// The largest icon file accepted, in bytes.
const MAX_BYTES: usize = 1024 * 1024;
/// How much of a file is searched for an `<svg` element.
const SVG_PROBE_BYTES: usize = 1024;

/// `image/x-icon`, for ICO files.
const ICO: &str = "image/x-icon";
/// `image/png`, for PNG files.
const PNG: &str = "image/png";
/// `image/gif`, for GIF files.
const GIF: &str = "image/gif";
/// `image/jpeg`, for JPEG files.
const JPEG: &str = "image/jpeg";
/// `image/webp`, for WebP files.
const WEBP: &str = "image/webp";
/// `image/svg+xml`, for SVG files.
const SVG: &str = "image/svg+xml";

/// The icon the instance serves at `/favicon.ico`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Favicon {
    /// The `Content-Type` the bytes are served with.
    pub content_type: &'static str,
    /// The encoded image.
    pub bytes: Bytes,
}

/// `FAVICON_PATH` names a file the instance cannot serve.
#[derive(Debug)]
pub enum FaviconError {
    /// The file could not be read.
    Unreadable {
        /// The path `FAVICON_PATH` names.
        path: PathBuf,
        /// Why the read failed.
        source: io::Error,
    },
    /// The file is empty or not in a format browsers show as an icon.
    Unrecognised {
        /// The path `FAVICON_PATH` names.
        path: PathBuf,
    },
    /// The file is larger than 1 MiB.
    TooLarge {
        /// The path `FAVICON_PATH` names.
        path: PathBuf,
    },
}

impl fmt::Display for FaviconError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable { path, source } => write!(
                f,
                "{FAVICON_PATH_VAR} {} cannot be read: {source}",
                path.display()
            ),
            Self::Unrecognised { path } => write!(
                f,
                "{FAVICON_PATH_VAR} {} is not an ICO, PNG, GIF, JPEG, WebP or SVG image",
                path.display()
            ),
            Self::TooLarge { path } => write!(
                f,
                "{FAVICON_PATH_VAR} {} is larger than {MAX_BYTES} bytes",
                path.display()
            ),
        }
    }
}

impl Error for FaviconError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Unreadable { source, .. } => Some(source),
            Self::Unrecognised { .. } | Self::TooLarge { .. } => None,
        }
    }
}

impl Favicon {
    /// The placeholder icon, served while `FAVICON_PATH` is unset.
    ///
    /// Its body is empty (and the route answers 404) only if the placeholder
    /// failed to encode, which is logged where it is rendered.
    #[must_use]
    pub fn builtin() -> Self {
        Self {
            content_type: PNG,
            bytes: default_assets::favicon().unwrap_or_default(),
        }
    }

    /// The icon `config` asks for: the file `FAVICON_PATH` names, or the
    /// [`builtin`](Self::builtin) one when it is unset.
    ///
    /// # Errors
    ///
    /// [`FaviconError`], which names `FAVICON_PATH`, when the file cannot be
    /// read, is empty, is over 1 MiB or is not a recognised image format.
    pub async fn load(config: &Config) -> Result<Self, FaviconError> {
        let Some(path) = config.favicon_path.as_deref() else {
            return Ok(Self::builtin());
        };
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|source| FaviconError::Unreadable {
                path: path.to_path_buf(),
                source,
            })?;
        Self::from_bytes(path, bytes)
    }

    /// The icon made of `bytes`, which were read from `path`.
    fn from_bytes(path: &Path, bytes: Vec<u8>) -> Result<Self, FaviconError> {
        if bytes.len() > MAX_BYTES {
            return Err(FaviconError::TooLarge {
                path: path.to_path_buf(),
            });
        }
        let content_type = sniff(&bytes).ok_or_else(|| FaviconError::Unrecognised {
            path: path.to_path_buf(),
        })?;
        Ok(Self {
            content_type,
            bytes: Bytes::from(bytes),
        })
    }
}

/// The image type `bytes` start like, from their magic bytes; `None` for an
/// unknown format.
fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        Some(ICO)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(PNG)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(GIF)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(JPEG)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        Some(WEBP)
    } else if is_svg(bytes) {
        Some(SVG)
    } else {
        None
    }
}

/// Whether `bytes` are a markup document with an `<svg` element near its
/// start.
fn is_svg(bytes: &[u8]) -> bool {
    let head = bytes.get(..SVG_PROBE_BYTES).unwrap_or(bytes);
    let text = String::from_utf8_lossy(head);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    text.starts_with('<') && text.contains("<svg")
}

/// The `/favicon.ico` router, merged at the top level by [`crate::app`].
pub fn router() -> Router<AppState> {
    Router::new().route("/favicon.ico", get(serve_favicon))
}

/// `GET /favicon.ico` — the instance icon. No authentication.
///
/// # Errors
///
/// [`AppError::NotFound`] when there is no icon to serve (the placeholder
/// failed to encode).
async fn serve_favicon(State(state): State<AppState>) -> AppResult<Response> {
    let favicon = &state.favicon;
    if favicon.bytes.is_empty() {
        return Err(AppError::NotFound);
    }
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(favicon.content_type),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static(CACHE_CONTROL),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, NOSNIFF.clone()),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("sandbox"),
            ),
        ],
        favicon.bytes.clone(),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal ICO header: reserved, type 1, no images.
    const ICO_BYTES: &[u8] = &[0x00, 0x00, 0x01, 0x00, 0x00, 0x00];

    #[test]
    fn magic_bytes_pick_the_content_type() {
        let check = |bytes: &[u8], want: &str| {
            assert_eq!(
                sniff(bytes),
                Some(want),
                "{} is {want}",
                String::from_utf8_lossy(bytes)
            );
        };
        check(ICO_BYTES, ICO);
        check(b"\x89PNG\r\n\x1a\nrest", PNG);
        check(b"GIF89a....", GIF);
        check(b"GIF87a....", GIF);
        check(&[0xFF, 0xD8, 0xFF, 0xE0], JPEG);
        check(b"RIFF\x00\x00\x00\x00WEBPVP8 ", WEBP);
        check(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>", SVG);
        check(
            b"\xEF\xBB\xBF<?xml version=\"1.0\"?>\n<svg width=\"1\"/>",
            SVG,
        );
    }

    #[test]
    fn other_content_is_not_an_icon() {
        let cases: [&[u8]; 5] = [
            b"",
            b"hello",
            b"<html><body>no vector image</body></html>",
            b"RIFF\x00\x00\x00\x00WAVEfmt ",
            b"text before <svg/>",
        ];
        for bytes in cases {
            assert_eq!(
                sniff(bytes),
                None,
                "{} is not an image",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    #[tokio::test]
    async fn unset_path_loads_the_builtin_png() {
        let favicon = Favicon::load(&Config::for_tests())
            .await
            .expect("the builtin icon loads");
        assert_eq!(favicon.content_type, PNG, "the placeholder is a PNG");
        assert!(favicon.bytes.starts_with(b"\x89PNG"), "with PNG bytes");
    }

    #[tokio::test]
    async fn a_configured_file_is_read_with_its_type() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("icon.bin");
        std::fs::write(&path, ICO_BYTES).expect("the file is written");
        let mut config = Config::for_tests();
        config.favicon_path = Some(path);
        let favicon = Favicon::load(&config).await.expect("the icon loads");
        assert_eq!(favicon.content_type, ICO, "the type follows the bytes");
        assert_eq!(
            favicon.bytes.as_ref(),
            ICO_BYTES,
            "the bytes are the file's"
        );
    }

    #[tokio::test]
    async fn a_missing_file_is_an_error_naming_the_setting() {
        let mut config = Config::for_tests();
        config.favicon_path = Some(PathBuf::from("/nonexistent/wired-be/favicon.ico"));
        let error = Favicon::load(&config).await.expect_err("no such file");
        assert!(
            matches!(error, FaviconError::Unreadable { .. }),
            "an unreadable file"
        );
        assert!(
            error.to_string().contains(FAVICON_PATH_VAR),
            "the message names the setting: {error}"
        );
        assert!(error.source().is_some(), "the io error is the source");
    }

    #[tokio::test]
    async fn an_unrecognised_or_oversized_file_is_an_error_naming_the_setting() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let text = dir.path().join("icon.txt");
        std::fs::write(&text, b"not an image").expect("the file is written");
        let big = dir.path().join("big.ico");
        let mut big_bytes = ICO_BYTES.to_vec();
        big_bytes.resize(MAX_BYTES + 1, 0);
        std::fs::write(&big, big_bytes).expect("the file is written");
        for (path, expect_too_large) in [(text, false), (big, true)] {
            let mut config = Config::for_tests();
            config.favicon_path = Some(path);
            let error = Favicon::load(&config).await.expect_err("refused");
            assert_eq!(
                matches!(error, FaviconError::TooLarge { .. }),
                expect_too_large,
                "the refusal reason: {error}"
            );
            assert!(
                error.to_string().contains(FAVICON_PATH_VAR),
                "the message names the setting: {error}"
            );
            assert!(error.source().is_none(), "there is no underlying error");
        }
    }
}
