//! Keeps a signed-in user's stored interface locale in step with the
//! `Accept-Language` header of their authenticated requests.

use axum::http::{HeaderMap, HeaderValue, header::ACCEPT_LANGUAGE};

use crate::{
    i18n::{Locale, from_accept_language},
    models::user::{self, User},
    state::AppState,
};

/// The locale to store for a user whose stored code is `stored`, given the
/// request's `Accept-Language` value.
///
/// `None` leaves the stored locale alone: the header is absent or not
/// visible ASCII, it names no language, or its pick is already stored.
#[must_use]
pub(super) fn locale_to_store(stored: &str, header: Option<&HeaderValue>) -> Option<Locale> {
    let text = header?.to_str().ok()?;
    let picked = from_accept_language(text)?;
    (picked.code() != stored).then_some(picked)
}

/// Stores the locale the request's `Accept-Language` asks for on `user`.
///
/// The row and the in-memory `user.locale` both change, so the handler sees
/// the new value. Nothing is written when [`locale_to_store`] says to leave
/// it, and a failed write is logged and otherwise ignored: it never fails
/// the request.
pub(super) async fn sync_locale(state: &AppState, headers: &HeaderMap, user: &mut User) {
    let Some(locale) = locale_to_store(&user.locale, headers.get(ACCEPT_LANGUAGE)) else {
        return;
    };
    match user::set_locale(&state.db, user.id, locale).await {
        Ok(()) => locale.code().clone_into(&mut user.locale),
        Err(error) => {
            tracing::warn!(user_id = %user.id, %error, "could not store the user's locale");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The decision for `stored` and a header `value`.
    fn decide(stored: &str, value: &str) -> Option<Locale> {
        locale_to_store(stored, Some(&HeaderValue::from_str(value).unwrap()))
    }

    #[test]
    fn a_new_language_is_stored() {
        assert_eq!(decide("en", "ja"), Some(Locale::Ja), "ja over en");
    }

    #[test]
    fn the_stored_language_is_left_alone() {
        assert_eq!(decide("ja", "ja"), None, "already ja");
    }

    #[test]
    fn a_header_naming_no_language_is_left_alone() {
        assert_eq!(locale_to_store("en", None), None, "absent header");
        assert_eq!(decide("ja", "*"), None, "wildcard only");
        assert_eq!(decide("ja", ""), None, "empty header");
    }

    #[test]
    fn unsupported_languages_store_english() {
        assert_eq!(decide("de", "fr"), Some(Locale::En), "fr over de");
    }

    #[test]
    fn the_best_supported_language_wins() {
        assert_eq!(
            decide("en", "de;q=0.4, es"),
            Some(Locale::Es),
            "es beats de"
        );
    }

    #[test]
    fn a_non_ascii_header_is_left_alone() {
        let header = HeaderValue::from_bytes(b"\xe6\x97\xa5\xe6\x9c\xac").unwrap();
        assert_eq!(
            locale_to_store("en", Some(&header)),
            None,
            "not visible ASCII"
        );
    }
}
