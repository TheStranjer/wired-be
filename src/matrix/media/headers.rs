//! The headers a downloaded file is served with.
//!
//! The client-server spec's "Content repository" module asks a server to
//! serve a file inline only when its type is safe to render, to sandbox
//! everything with a restrictive `Content-Security-Policy`, and to allow
//! other origins to embed it. Anything not on the safe inline list (HTML and
//! SVG above all) is served as an opaque attachment, so it can never run in
//! this server's origin.

use axum::http::{
    HeaderMap, HeaderName, HeaderValue,
    header::{CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE},
};

use crate::util::media_type::essence;

/// What a file of an unsafe or unknown type is served as.
const OCTET_STREAM: &str = "application/octet-stream";

/// The spec's recommended `Content-Security-Policy` for a served file.
const CONTENT_SECURITY_POLICY_VALUE: &str = "sandbox; default-src 'none'; script-src 'none'; \
     plugin-types application/pdf; style-src 'unsafe-inline'; media-src 'self'; \
     object-src 'self';";

/// The name of the `Cross-Origin-Resource-Policy` header.
const CROSS_ORIGIN_RESOURCE_POLICY: &str = "cross-origin-resource-policy";
/// The name of the `X-Content-Type-Options` header.
const CONTENT_TYPE_OPTIONS: &str = "x-content-type-options";

/// Image, video and audio types safe to render inline, lowercase.
///
/// `image/svg+xml` is absent on purpose: an SVG can carry script.
const SAFE_INLINE_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/bmp",
    "video/mp4",
    "video/webm",
    "video/ogg",
    "video/quicktime",
    "audio/mpeg",
    "audio/mp3",
    "audio/mp4",
    "audio/aac",
    "audio/ogg",
    "audio/opus",
    "audio/wav",
    "audio/x-wav",
    "audio/webm",
    "audio/flac",
    "audio/x-flac",
];

/// Types a browser renders as a page or runs as script, never served under their own name.
const ACTIVE_TYPES: &[&str] = &[
    "text/html",
    "application/xhtml+xml",
    "image/svg+xml",
    "text/xml",
    "application/xml",
    "text/javascript",
    "application/javascript",
    "application/ecmascript",
];

/// Whether `content_type` is a safe image, video or audio type to serve inline.
#[must_use]
pub fn is_safe_inline(content_type: &str) -> bool {
    SAFE_INLINE_TYPES.contains(&essence(content_type).as_str())
}

/// Whether `c` may stay as it is inside a quoted `filename=` value.
const fn is_plain_filename_char(c: char) -> bool {
    (c.is_ascii_graphic() || c == ' ') && c != '"' && c != '\\'
}

/// Whether `byte` may stay as it is in an RFC 5987 `filename*=` value.
const fn is_attr_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

/// RFC 5987 percent-encoding of `text`'s UTF-8 bytes.
fn encode_ext_value(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if is_attr_char(byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// The `Content-Disposition` value: `inline` or `attachment`, with the file name.
///
/// A name of printable ASCII is sent as `filename="…"`; any other name goes in
/// `filename*=utf-8''…` (RFC 6266), so it can never carry a quote or a line break.
#[must_use]
pub fn content_disposition(inline: bool, filename: Option<&str>) -> String {
    let disposition = if inline { "inline" } else { "attachment" };
    match filename.filter(|name| !name.is_empty()) {
        None => disposition.to_owned(),
        Some(name) if name.chars().all(is_plain_filename_char) => {
            format!("{disposition}; filename=\"{name}\"")
        }
        Some(name) => format!("{disposition}; filename*=utf-8''{}", encode_ext_value(name)),
    }
}

/// The `Content-Type` a file stored as `content_type` is served with.
///
/// The uploader's own type, so `text/plain` and even `img/png` come back as
/// they went in; an empty type, or one a browser would run as a page or script
/// ([`ACTIVE_TYPES`]), is opaque.
fn served_content_type(content_type: &str) -> String {
    let media_type = essence(content_type);
    if media_type.is_empty() || ACTIVE_TYPES.contains(&media_type.as_str()) {
        OCTET_STREAM.to_owned()
    } else {
        media_type
    }
}

/// The headers of a download of a `content_type` file named `filename`.
///
/// A value that cannot be a header value is left out; none can be, as the
/// file name is always percent-encoded when it is not plain ASCII.
#[must_use]
pub fn download_headers(content_type: &str, filename: Option<&str>) -> HeaderMap {
    let safe = is_safe_inline(content_type);
    let served_type = served_content_type(content_type);
    let mut headers = HeaderMap::new();
    let pairs = [
        (CONTENT_TYPE, served_type),
        (CONTENT_DISPOSITION, content_disposition(safe, filename)),
        (
            CONTENT_SECURITY_POLICY,
            CONTENT_SECURITY_POLICY_VALUE.to_owned(),
        ),
        (
            HeaderName::from_static(CROSS_ORIGIN_RESOURCE_POLICY),
            "cross-origin".to_owned(),
        ),
        (
            HeaderName::from_static(CONTENT_TYPE_OPTIONS),
            "nosniff".to_owned(),
        ),
    ];
    for (name, text) in pairs {
        if let Ok(value) = HeaderValue::from_str(&text) {
            drop(headers.insert(name, value));
        }
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_types_are_images_video_and_audio_only() {
        for safe in ["image/png", "IMAGE/JPEG; q=1", "video/mp4", "audio/ogg"] {
            assert!(is_safe_inline(safe), "{safe} is inline-safe");
        }
        for unsafe_type in [
            "text/html",
            "image/svg+xml",
            "application/pdf",
            "application/octet-stream",
            "",
        ] {
            assert!(!is_safe_inline(unsafe_type), "{unsafe_type} is not");
        }
    }

    #[test]
    fn disposition_quotes_plain_names_and_encodes_the_rest() {
        assert_eq!(
            content_disposition(true, Some("cat.png")),
            "inline; filename=\"cat.png\"",
            "plain name"
        );
        assert_eq!(
            content_disposition(false, Some("a\"b.txt")),
            "attachment; filename*=utf-8''a%22b.txt",
            "a quote forces the extended form"
        );
        assert_eq!(
            content_disposition(false, Some("na\r\nme é")),
            "attachment; filename*=utf-8''na%0D%0Ame%20%C3%A9",
            "controls and non-ASCII are percent-encoded"
        );
        assert_eq!(content_disposition(true, None), "inline", "no name");
        assert_eq!(content_disposition(false, Some("")), "attachment", "empty");
    }

    #[test]
    fn download_headers_for_a_safe_type() {
        let headers = download_headers("image/png", Some("cat.png"));

        assert_eq!(headers[CONTENT_TYPE], "image/png", "type as stored");
        assert_eq!(
            headers[CONTENT_DISPOSITION], "inline; filename=\"cat.png\"",
            "inline"
        );
        assert_eq!(
            headers[CONTENT_SECURITY_POLICY], CONTENT_SECURITY_POLICY_VALUE,
            "csp"
        );
        assert_eq!(
            headers[CROSS_ORIGIN_RESOURCE_POLICY], "cross-origin",
            "corp"
        );
    }

    #[test]
    fn download_headers_keep_a_declared_type_that_is_not_active() {
        let headers = download_headers("text/plain; charset=utf-8", None);

        assert_eq!(headers[CONTENT_TYPE], "text/plain", "type as declared");
        assert_eq!(headers[CONTENT_DISPOSITION], "attachment", "attachment");
        assert_eq!(
            download_headers("img/png", None)[CONTENT_TYPE],
            "img/png",
            "even an odd type"
        );
        assert_eq!(
            download_headers("", None)[CONTENT_TYPE],
            OCTET_STREAM,
            "an empty type is opaque"
        );
    }

    #[test]
    fn download_headers_for_an_unsafe_type() {
        let headers = download_headers("text/html", Some("page.html"));

        assert_eq!(headers[CONTENT_TYPE], OCTET_STREAM, "opaque type");
        assert_eq!(
            headers[CONTENT_DISPOSITION], "attachment; filename=\"page.html\"",
            "attachment"
        );
    }
}
