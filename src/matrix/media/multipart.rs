//! The `multipart/mixed` bodies of the federation media endpoints.
//!
//! The server-server spec answers a media request with two parts: a JSON
//! metadata object, then either the bytes (with their `Content-Type`) or an
//! empty part with a `Location` header. [`build`] writes such a body and
//! [`parse`] reads one; both follow RFC 2046 closely enough for that shape.

use rand::{
    distributions::{Alphanumeric, DistString as _},
    rngs::OsRng,
};

/// The line break of a multipart body.
const CRLF: &[u8] = b"\r\n";
/// The two dashes that start a delimiter and end the closing one.
const DASHES: &[u8] = b"--";
/// The characters in a generated boundary.
const BOUNDARY_LEN: usize = 32;
/// The most parts [`parse`] reads; the endpoints send two.
const MAX_PARTS: usize = 8;
/// The media type of the body.
pub const MULTIPART_MIXED: &str = "multipart/mixed";

/// One part of a multipart body, as read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part<'a> {
    /// The headers, with lowercase names.
    pub headers: Vec<(String, String)>,
    /// The bytes after the headers.
    pub body: &'a [u8],
}

impl Part<'_> {
    /// The value of header `name` (lowercase), if the part has it.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

/// One part of a multipart body, to write.
#[derive(Clone, Copy, Debug)]
pub struct PartSpec<'a> {
    /// The headers, as `(name, value)`.
    pub headers: &'a [(&'a str, &'a str)],
    /// The bytes after the headers.
    pub body: &'a [u8],
}

/// A fresh boundary: 32 random alphanumeric characters.
#[must_use]
pub fn new_boundary() -> String {
    Alphanumeric.sample_string(&mut OsRng, BOUNDARY_LEN)
}

/// The `Content-Type` of a body made with `boundary`.
#[must_use]
pub fn content_type(boundary: &str) -> String {
    format!("{MULTIPART_MIXED}; boundary={boundary}")
}

/// The boundary a `multipart/mixed` `Content-Type` names; `None` for any other type.
#[must_use]
pub fn boundary_of(content_type: &str) -> Option<String> {
    let mut pieces = content_type.split(';');
    let media_type = pieces.next()?.trim();
    if !media_type.eq_ignore_ascii_case(MULTIPART_MIXED) {
        return None;
    }
    pieces
        .find_map(|piece| {
            let (name, value) = piece.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("boundary")
                .then(|| value.trim().trim_matches('"').to_owned())
        })
        .filter(|boundary| !boundary.is_empty())
}

/// Writes `parts` as a multipart body delimited by `boundary`.
///
/// A header whose name or value holds a line break is left out, so a value
/// from outside can never start a header of its own.
#[must_use]
pub fn build(boundary: &str, parts: &[PartSpec<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(DASHES);
        out.extend_from_slice(boundary.as_bytes());
        out.extend_from_slice(CRLF);
        for (name, value) in part
            .headers
            .iter()
            .filter(|(name, value)| !name.contains(['\r', '\n']) && !value.contains(['\r', '\n']))
        {
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
            out.extend_from_slice(CRLF);
        }
        out.extend_from_slice(CRLF);
        out.extend_from_slice(part.body);
        out.extend_from_slice(CRLF);
    }
    out.extend_from_slice(DASHES);
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(DASHES);
    out.extend_from_slice(CRLF);
    out
}

/// The offset of the first `needle` in `haystack` at or after `from`.
fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| offset + from)
}

/// The headers in `block`, the text between the delimiter line and the blank line.
fn parse_headers(block: &[u8]) -> Vec<(String, String)> {
    String::from_utf8_lossy(block)
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect()
}

/// Splits one part's `content` into its headers and body.
fn split_part(content: &[u8]) -> Option<Part<'_>> {
    if let Some(body) = content.strip_prefix(CRLF) {
        return Some(Part {
            headers: Vec::new(),
            body,
        });
    }
    let blank = find(content, b"\r\n\r\n", 0)?;
    let (head, rest) = content.split_at_checked(blank)?;
    let body = rest.get(b"\r\n\r\n".len()..)?;
    Some(Part {
        headers: parse_headers(head),
        body,
    })
}

/// Reads the parts of a multipart `body` sent as `content_type`.
///
/// `None` when the type is not `multipart/mixed` with a boundary, the body
/// is not delimited by it, a part has no blank line after its headers, or
/// there are more than eight parts.
#[must_use]
pub fn parse<'a>(content_type: &str, body: &'a [u8]) -> Option<Vec<Part<'a>>> {
    let boundary = boundary_of(content_type)?;
    let delimiter = [DASHES, boundary.as_bytes()].concat();
    let next_delimiter = [CRLF, delimiter.as_slice()].concat();
    let mut parts = Vec::new();
    let mut cursor = find(body, &delimiter, 0)? + delimiter.len();
    loop {
        if body.get(cursor..)?.starts_with(DASHES) {
            return Some(parts);
        }
        let line_end = find(body, CRLF, cursor)?;
        let start = line_end + CRLF.len();
        let end = find(body, &next_delimiter, start)?;
        parts.push(split_part(body.get(start..end)?)?);
        if parts.len() > MAX_PARTS {
            return None;
        }
        cursor = end + next_delimiter.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The boundary of the hand-written bodies.
    const B: &str = "abc123";

    /// A body with a JSON part and a binary part.
    fn two_parts(payload: &[u8]) -> Vec<u8> {
        build(
            B,
            &[
                PartSpec {
                    headers: &[("Content-Type", "application/json")],
                    body: b"{}",
                },
                PartSpec {
                    headers: &[("Content-Type", "image/png")],
                    body: payload,
                },
            ],
        )
    }

    /// What `build` writes is what `parse` reads, binary bytes included.
    #[test]
    fn build_then_parse_round_trips() {
        let payload = b"\x89PNG\r\n\x1a\n\r\n--almost\r\n\0\xff";
        let body = two_parts(payload);

        let parts = parse(&content_type(B), &body).expect("a well-formed body");

        assert_eq!(parts.len(), 2, "two parts");
        assert_eq!(
            parts[0].header("content-type"),
            Some("application/json"),
            "metadata type"
        );
        assert_eq!(parts[0].body, b"{}", "the metadata");
        assert_eq!(
            parts[1].header("content-type"),
            Some("image/png"),
            "bytes type"
        );
        assert_eq!(parts[1].body, payload, "the bytes are untouched");
    }

    /// A part with headers and no bytes has an empty body.
    #[test]
    fn a_redirect_part_has_a_location_and_no_bytes() {
        let body = build(
            B,
            &[
                PartSpec {
                    headers: &[("Content-Type", "application/json")],
                    body: b"{}",
                },
                PartSpec {
                    headers: &[("Location", "https://cdn.example/file")],
                    body: b"",
                },
            ],
        );

        let parts = parse(&content_type(B), &body).expect("a well-formed body");

        assert_eq!(parts.len(), 2, "two parts");
        assert_eq!(
            parts[1].header("location"),
            Some("https://cdn.example/file"),
            "the redirect target"
        );
        assert!(parts[1].body.is_empty(), "no bytes");
    }

    /// A part with no headers at all is read, and a preamble before the first delimiter is skipped.
    #[test]
    fn a_part_without_headers_and_a_preamble_are_read() {
        let body = b"preamble\r\n--abc123\r\n\r\nhello\r\n--abc123--\r\n";

        let parts = parse(&format!("multipart/mixed; boundary=\"{B}\""), body).expect("parsed");

        assert_eq!(parts.len(), 1, "one part");
        assert!(parts[0].headers.is_empty(), "no headers");
        assert_eq!(parts[0].body, b"hello", "its body");
    }

    /// Anything that is not a delimited `multipart/mixed` body is refused.
    #[test]
    fn malformed_bodies_are_refused() {
        let good = two_parts(b"x");

        assert!(parse("application/json", &good).is_none(), "wrong type");
        assert!(parse("multipart/mixed", &good).is_none(), "no boundary");
        assert!(
            parse(&content_type("other"), &good).is_none(),
            "another boundary"
        );
        assert!(
            parse(&content_type(B), b"--abc123\r\nContent-Type: x").is_none(),
            "cut off in the headers"
        );
        assert!(
            parse(
                &content_type(B),
                b"--abc123\r\nContent-Type: x\r\n\r\nbytes"
            )
            .is_none(),
            "no closing delimiter"
        );
    }

    /// A header with a line break in it is dropped, not written.
    #[test]
    fn headers_with_line_breaks_are_dropped() {
        let body = build(
            B,
            &[PartSpec {
                headers: &[("Content-Type", "text/plain\r\nX-Evil: 1"), ("X-Ok", "1")],
                body: b"hi",
            }],
        );

        let parts = parse(&content_type(B), &body).expect("a well-formed body");

        assert_eq!(parts.len(), 1, "one part");
        assert_eq!(parts[0].headers.len(), 1, "only the clean header");
        assert_eq!(parts[0].header("x-ok"), Some("1"), "which is the clean one");
    }

    /// A boundary is 32 alphanumeric characters, a new one each time.
    #[test]
    fn boundaries_are_random_alphanumerics() {
        let first = new_boundary();

        assert_eq!(first.len(), 32, "length");
        assert!(first.chars().all(|c| c.is_ascii_alphanumeric()), "{first}");
        assert_ne!(first, new_boundary(), "not the same twice");
    }

    /// The boundary is read out of quoted and unquoted parameters, any case.
    #[test]
    fn boundary_of_reads_the_parameter() {
        assert_eq!(
            boundary_of("multipart/mixed; boundary=xyz").as_deref(),
            Some("xyz"),
            "unquoted"
        );
        assert_eq!(
            boundary_of("Multipart/Mixed;charset=x; Boundary=\"q q\"").as_deref(),
            Some("q q"),
            "quoted, any case"
        );
        assert_eq!(boundary_of("multipart/mixed; boundary="), None, "empty");
    }
}
