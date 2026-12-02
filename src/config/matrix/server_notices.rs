//! Reads the `MATRIX_SERVER_NOTICES_*` settings into [`ServerNoticesConfig`].
//!
//! Server notices are off while `MATRIX_SERVER_NOTICES_LOCALPART` is unset,
//! as Synapse's `server_notices` block is off while it is absent.

use crate::config::{
    error::ConfigError,
    parse::trimmed,
    vars::{
        MATRIX_SERVER_NOTICES_DISPLAY_NAME_VAR, MATRIX_SERVER_NOTICES_LOCALPART_VAR,
        MATRIX_SERVER_NOTICES_ROOM_NAME_VAR,
    },
};

/// The display name of the notices account when the environment names none.
const DEFAULT_SERVER_NOTICES_DISPLAY_NAME: &str = "Server Notices";
/// The name of a notices room when the environment names none.
const DEFAULT_SERVER_NOTICES_ROOM_NAME: &str = "Server Notices";

/// The longest localpart a Matrix user ID may have, in bytes: the whole ID is
/// at most 255, and `@` and `:` take two.
const MAX_LOCALPART: usize = 200;

/// The settings of the server-notices account and rooms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerNoticesConfig {
    /// The localpart of the account the notices come from, from
    /// `MATRIX_SERVER_NOTICES_LOCALPART`.
    pub localpart: String,
    /// The account's display name, from `MATRIX_SERVER_NOTICES_DISPLAY_NAME`.
    pub display_name: String,
    /// The name of each user's notices room, from `MATRIX_SERVER_NOTICES_ROOM_NAME`.
    pub room_name: String,
}

/// Whether `localpart` is one the Matrix grammar allows for a user ID.
///
/// Lowercase letters, digits and `._=-/+`, at least one and at most [`MAX_LOCALPART`].
fn localpart_is_valid(localpart: &str) -> bool {
    !localpart.is_empty()
        && localpart.len() <= MAX_LOCALPART
        && localpart.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'.' | b'_' | b'=' | b'-' | b'/' | b'+')
        })
}

/// Reads the server-notices settings; `None` while the localpart is unset or blank.
///
/// # Errors
///
/// [`ConfigError::InvalidMatrixSetting`] for a localpart that cannot be one.
pub(super) fn read<F>(lookup: &F) -> Result<Option<ServerNoticesConfig>, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(localpart) = trimmed(lookup, MATRIX_SERVER_NOTICES_LOCALPART_VAR) else {
        return Ok(None);
    };
    if !localpart_is_valid(&localpart) {
        return Err(ConfigError::InvalidMatrixSetting {
            var: MATRIX_SERVER_NOTICES_LOCALPART_VAR,
            reason: "expected lowercase letters, digits and . _ = - / + only".to_owned(),
        });
    }
    Ok(Some(ServerNoticesConfig {
        localpart,
        display_name: trimmed(lookup, MATRIX_SERVER_NOTICES_DISPLAY_NAME_VAR)
            .unwrap_or_else(|| DEFAULT_SERVER_NOTICES_DISPLAY_NAME.to_owned()),
        room_name: trimmed(lookup, MATRIX_SERVER_NOTICES_ROOM_NAME_VAR)
            .unwrap_or_else(|| DEFAULT_SERVER_NOTICES_ROOM_NAME.to_owned()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::lookup_from;

    #[test]
    fn unset_or_blank_turns_notices_off() {
        assert_eq!(read(&lookup_from(&[])).unwrap(), None);
        let blank = [(MATRIX_SERVER_NOTICES_LOCALPART_VAR, "  ")];
        assert_eq!(read(&lookup_from(&blank)).unwrap(), None);
    }

    #[test]
    fn the_names_default_when_only_the_localpart_is_set() {
        let vars = [(MATRIX_SERVER_NOTICES_LOCALPART_VAR, " _server ")];
        let config = read(&lookup_from(&vars)).unwrap().expect("notices are on");
        assert_eq!(config.localpart, "_server");
        assert_eq!(config.display_name, "Server Notices");
        assert_eq!(config.room_name, "Server Notices");
    }

    #[test]
    fn the_names_are_read_trimmed() {
        let vars = [
            (MATRIX_SERVER_NOTICES_LOCALPART_VAR, "notices"),
            (MATRIX_SERVER_NOTICES_DISPLAY_NAME_VAR, " The Admins "),
            (MATRIX_SERVER_NOTICES_ROOM_NAME_VAR, " Notices for you "),
        ];
        let config = read(&lookup_from(&vars)).unwrap().expect("notices are on");
        assert_eq!(config.display_name, "The Admins");
        assert_eq!(config.room_name, "Notices for you");
    }

    #[test]
    fn blank_names_fall_back_to_the_defaults() {
        let vars = [
            (MATRIX_SERVER_NOTICES_LOCALPART_VAR, "notices"),
            (MATRIX_SERVER_NOTICES_DISPLAY_NAME_VAR, " "),
            (MATRIX_SERVER_NOTICES_ROOM_NAME_VAR, ""),
        ];
        let config = read(&lookup_from(&vars)).unwrap().expect("notices are on");
        assert_eq!(config.display_name, DEFAULT_SERVER_NOTICES_DISPLAY_NAME);
        assert_eq!(config.room_name, DEFAULT_SERVER_NOTICES_ROOM_NAME);
    }

    #[test]
    fn a_localpart_that_is_no_localpart_is_refused() {
        for bad in ["Notices", "a b", "a:b", "@notices", "n\u{e4}me"] {
            let vars = [(MATRIX_SERVER_NOTICES_LOCALPART_VAR, bad)];
            let err = read(&lookup_from(&vars)).unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::InvalidMatrixSetting {
                        var: MATRIX_SERVER_NOTICES_LOCALPART_VAR,
                        ..
                    }
                ),
                "value {bad:?} gave {err}"
            );
        }
    }

    #[test]
    fn a_localpart_too_long_for_a_user_id_is_refused() {
        let long = "a".repeat(MAX_LOCALPART + 1);
        let too_long = [(MATRIX_SERVER_NOTICES_LOCALPART_VAR, long.as_str())];
        let refusal = read(&lookup_from(&too_long)).unwrap_err();
        assert!(
            matches!(refusal, ConfigError::InvalidMatrixSetting { .. }),
            "refused: {refusal}"
        );
        let fits = "a".repeat(MAX_LOCALPART);
        let just_fits = [(MATRIX_SERVER_NOTICES_LOCALPART_VAR, fits.as_str())];
        assert!(read(&lookup_from(&just_fits)).unwrap().is_some());
    }
}
