//! The Matrix OAuth scopes (Matrix 1.15 client-server spec, "OAuth 2.0
//! API", "Scope").
//!
//! Two scope families, each in two spellings:
//!
//! - `urn:matrix:client:api:*`, full client-API access;
//! - `urn:matrix:client:device:<device_id>`, the device the token belongs to.
//!
//! Element still sends the unstable spellings
//! `urn:matrix:org.matrix.msc2967.client:api:*` and
//! `urn:matrix:org.matrix.msc2967.client:device:<device_id>`; they mean
//! exactly the same. These scopes live outside the Mastodon hierarchy of
//! [`super::scopes`]: they grant nothing there, and nothing there grants them.

/// The stable full client-API scope.
pub const API: &str = "urn:matrix:client:api:*";
/// The unstable (MSC2967) spelling of [`API`].
pub const API_UNSTABLE: &str = "urn:matrix:org.matrix.msc2967.client:api:*";
/// The stable prefix of a device scope; the device id follows.
pub const DEVICE_PREFIX: &str = "urn:matrix:client:device:";
/// The unstable (MSC2967) spelling of [`DEVICE_PREFIX`].
pub const DEVICE_PREFIX_UNSTABLE: &str = "urn:matrix:org.matrix.msc2967.client:device:";

/// What every Matrix scope starts with.
const NAMESPACE: &str = "urn:matrix:";

/// The longest device id a scope may carry.
const MAX_DEVICE_ID_LEN: usize = 255;

/// A parsed Matrix scope, in either spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatrixScope<'a> {
    /// Full client-API access.
    Api,
    /// The device a token belongs to, by id.
    Device(&'a str),
}

impl MatrixScope<'_> {
    /// Whether a granted scope `self` satisfies the required scope `required`.
    ///
    /// The API scope covers itself and every device scope; a device scope
    /// covers only its own device.
    #[must_use]
    pub fn grants(self, required: MatrixScope<'_>) -> bool {
        match (self, required) {
            (MatrixScope::Api, _) => true,
            (MatrixScope::Device(granted), MatrixScope::Device(wanted)) => granted == wanted,
            (MatrixScope::Device(_), MatrixScope::Api) => false,
        }
    }
}

/// Whether `scope` is in the Matrix namespace, well formed or not.
#[must_use]
pub fn is_matrix(scope: &str) -> bool {
    scope.starts_with(NAMESPACE)
}

/// Parses a well-formed Matrix scope of either spelling.
///
/// `None` for anything else, including a device scope whose id is empty,
/// longer than 255 characters or outside `[A-Za-z0-9._~-]`.
#[must_use]
pub fn parse(scope: &str) -> Option<MatrixScope<'_>> {
    if scope == API || scope == API_UNSTABLE {
        return Some(MatrixScope::Api);
    }
    let device_id = scope
        .strip_prefix(DEVICE_PREFIX)
        .or_else(|| scope.strip_prefix(DEVICE_PREFIX_UNSTABLE))?;
    is_valid_device_id(device_id).then_some(MatrixScope::Device(device_id))
}

/// Whether `device_id` fits a device scope: 1–255 characters of
/// `[A-Za-z0-9._~-]`.
#[must_use]
pub fn is_valid_device_id(device_id: &str) -> bool {
    !device_id.is_empty()
        && device_id.len() <= MAX_DEVICE_ID_LEN
        && device_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '-'))
}

/// Whether `scope` is the unstable spelling of a Matrix scope.
#[must_use]
pub fn is_unstable_spelling(scope: &str) -> bool {
    scope == API_UNSTABLE || scope.starts_with(DEVICE_PREFIX_UNSTABLE)
}

/// The device scope for `device_id` in the stable or unstable spelling.
#[must_use]
pub fn device_scope(device_id: &str, unstable: bool) -> String {
    let prefix = if unstable {
        DEVICE_PREFIX_UNSTABLE
    } else {
        DEVICE_PREFIX
    };
    format!("{prefix}{device_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_spellings_parse_alike() {
        assert_eq!(parse(API), Some(MatrixScope::Api), "stable api");
        assert_eq!(parse(API_UNSTABLE), Some(MatrixScope::Api), "unstable api");
        assert_eq!(
            parse("urn:matrix:client:device:ABC-1.x_y~z"),
            Some(MatrixScope::Device("ABC-1.x_y~z")),
            "stable device"
        );
        assert_eq!(
            parse("urn:matrix:org.matrix.msc2967.client:device:ABC"),
            Some(MatrixScope::Device("ABC")),
            "unstable device"
        );
    }

    #[test]
    fn malformed_scopes_do_not_parse() {
        let too_long = format!("{DEVICE_PREFIX}{}", "A".repeat(256));
        for bad in [
            "urn:matrix:client:device:",
            "urn:matrix:client:device:has space",
            "urn:matrix:client:device:semi;colon",
            "urn:matrix:client:device:a:b",
            "urn:matrix:client:api:read",
            "urn:matrix:client:api:",
            "urn:matrix:client",
            "urn:matrix:other:api:*",
            "read",
            too_long.as_str(),
        ] {
            assert_eq!(parse(bad), None, "{bad} is not a Matrix scope");
        }
        let longest = format!("{DEVICE_PREFIX}{}", "A".repeat(255));
        assert!(parse(&longest).is_some(), "255 characters fit");
    }

    #[test]
    fn device_ids_follow_the_grammar() {
        for good in ["A", "abc", "AZaz09._~-", "-"] {
            assert!(is_valid_device_id(good), "{good} is valid");
        }
        for bad in ["", "a b", "a/b", "a+b", "é", "a:b"] {
            assert!(!is_valid_device_id(bad), "{bad:?} is invalid");
        }
    }

    #[test]
    fn grants_follow_the_api_device_split() {
        assert!(MatrixScope::Api.grants(MatrixScope::Api), "api to api");
        assert!(
            MatrixScope::Api.grants(MatrixScope::Device("A")),
            "api to a device"
        );
        assert!(
            MatrixScope::Device("A").grants(MatrixScope::Device("A")),
            "same device"
        );
        assert!(
            !MatrixScope::Device("A").grants(MatrixScope::Device("B")),
            "other device"
        );
        assert!(
            !MatrixScope::Device("A").grants(MatrixScope::Api),
            "a device is not the api"
        );
    }

    #[test]
    fn device_scopes_render_in_either_spelling() {
        assert_eq!(device_scope("ABC", false), "urn:matrix:client:device:ABC");
        assert_eq!(
            device_scope("ABC", true),
            "urn:matrix:org.matrix.msc2967.client:device:ABC"
        );
        assert!(is_unstable_spelling(API_UNSTABLE), "unstable api");
        assert!(
            is_unstable_spelling(&device_scope("A", true)),
            "unstable device"
        );
        assert!(!is_unstable_spelling(API), "stable api");
        assert!(
            !is_unstable_spelling(&device_scope("A", false)),
            "stable device"
        );
        assert!(is_matrix(API) && is_matrix("urn:matrix:x"), "namespace");
        assert!(!is_matrix("read"), "mastodon scope");
    }
}
