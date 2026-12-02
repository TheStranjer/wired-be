//! Checking a requested localpart and choosing the nickname behind it.
//!
//! The Matrix rules alone decide whether a localpart is acceptable. The
//! account's nickname is a separate name under the stricter nickname rules:
//! the localpart itself when that is a valid free nickname, otherwise one
//! derived from it.

use super::USERNAME_TAKEN;
use crate::{
    matrix::error::MatrixError,
    models::{
        matrix_account,
        user::{
            nickname_taken,
            register::{NICKNAME_MAX_LEN, validated_nickname},
        },
    },
    protocols::{adapter::ProtocolAdapter as _, matrix::Matrix},
    state::AppState,
};

/// What a client is told about a name an application service claims.
const EXCLUSIVE_USERNAME: &str = "This user ID is reserved by an application service";

/// The highest `_N` suffix tried before the nickname is given up as unavailable.
const MAX_SUFFIX: u32 = 1000;

/// A localpart that may be registered and the nickname its account gets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Username {
    /// The Matrix localpart, as the Matrix rules normalize it.
    pub localpart: String,
    /// The `WiredBE` nickname: the localpart when that is a valid free nickname.
    pub nickname: String,
}

/// The localpart `raw` asks for, once it is acceptable and free, with the nickname to give it.
///
/// Only the Matrix adapter's rules judge the localpart, and nobody may hold it in
/// `matrix_accounts`. The nickname is then the localpart when that is a valid free
/// nickname, else the first free one of the localpart's derived nickname and its `_2`, `_3`, …
/// suffixed forms.
///
/// # Errors
///
/// 400 `M_INVALID_USERNAME` for a name the Matrix rules refuse, 400
/// `M_EXCLUSIVE` for one an application service claims exclusively and 400
/// `M_USER_IN_USE` for a localpart that is taken or for which no nickname is free.
pub async fn check_username(state: &AppState, raw: &str) -> Result<Username, MatrixError> {
    let localpart = Matrix
        .validate_identifier(raw, &state.config)
        .map_err(|messages| MatrixError::invalid_username(&messages.join(", ")))?;
    let user_id = format!("@{localpart}:{}", state.config.matrix.server_name);
    if state
        .matrix
        .as_deref()
        .is_some_and(|matrix| matrix.app_services.reserves_user(&user_id, None))
    {
        return Err(MatrixError::exclusive(EXCLUSIVE_USERNAME));
    }
    if matrix_account::get_by_localpart(&state.db, &localpart)
        .await?
        .is_some()
    {
        return Err(MatrixError::user_in_use(USERNAME_TAKEN));
    }
    let nickname = free_nickname(state, &localpart)
        .await?
        .ok_or_else(|| MatrixError::user_in_use(USERNAME_TAKEN))?;
    Ok(Username {
        localpart,
        nickname,
    })
}

/// The nickname for `localpart`: itself when valid and free, else a free derived one.
///
/// `None` when every candidate up to the suffix limit is taken.
async fn free_nickname(state: &AppState, localpart: &str) -> Result<Option<String>, MatrixError> {
    if usable(state, localpart).await? {
        return Ok(Some(localpart.to_owned()));
    }
    let base = derived_base(localpart);
    let suffixed = (2..=MAX_SUFFIX).map(|attempt| with_suffix(&base, attempt));
    for candidate in std::iter::once(base.clone()).chain(suffixed) {
        if usable(state, &candidate).await? {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

/// Whether `candidate` passes the nickname rules and nobody holds it.
async fn usable(state: &AppState, candidate: &str) -> Result<bool, MatrixError> {
    if validated_nickname(candidate).is_err() {
        return Ok(false);
    }
    Ok(!nickname_taken(&state.db, candidate).await?)
}

/// `localpart` with every character outside `[a-zA-Z0-9_-]` as `_`, cut to the nickname length.
fn derived_base(localpart: &str) -> String {
    localpart
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(NICKNAME_MAX_LEN)
        .collect()
}

/// `base` with the suffix `_<attempt>`, cut so the whole stays within the nickname length.
fn with_suffix(base: &str, attempt: u32) -> String {
    let suffix = format!("_{attempt}");
    let room = NICKNAME_MAX_LEN.saturating_sub(suffix.len());
    let mut nickname: String = base.chars().take(room).collect();
    nickname.push_str(&suffix);
    nickname
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Disallowed characters become `_`, allowed ones stay.
    #[test]
    fn the_base_maps_disallowed_characters_to_underscores() {
        assert_eq!(derived_base("q3._=-/+x"), "q3___-__x");
    }

    /// A long localpart is cut to the nickname length.
    #[test]
    fn the_base_is_cut_to_the_nickname_length() {
        assert_eq!(derived_base(&"a".repeat(80)).len(), NICKNAME_MAX_LEN);
    }

    /// A suffix is appended and the base gives way so the nickname still fits.
    #[test]
    fn a_suffix_fits_within_the_nickname_length() {
        assert_eq!(with_suffix("name", 2), "name_2");
        let long = "a".repeat(NICKNAME_MAX_LEN);
        let cut = with_suffix(&long, 10);
        assert_eq!(cut.len(), NICKNAME_MAX_LEN);
        assert!(cut.ends_with("_10"), "{cut}");
    }
}
