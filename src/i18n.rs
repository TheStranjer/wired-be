//! Translated text: picking a supported interface language and wording a message in it.
//!
//! Server text that reaches a person with no client in between (email letters
//! and Web Push titles) comes from the JSON catalogs in `src/i18n/locales/`.
//! English (`en.json`) is the source and the fallback; the other five are
//! written by Prism and lag the source. Code words a message with
//! `crate::i18n::t(locale, "area.key", &[("name", value)])`.

mod accept;
mod catalog;
mod message;
#[cfg(test)]
mod testing;
mod wire;

use std::sync::LazyLock;

#[cfg(test)]
pub use self::testing::{TestCatalogGuard, install_test_catalog};
pub use self::{accept::from_accept_language, catalog::Catalog};

/// An interface language the server can word messages in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Locale {
    /// English, the source and the fallback.
    #[default]
    En,
    /// Spanish.
    Es,
    /// Russian.
    Ru,
    /// Japanese.
    Ja,
    /// Simplified Chinese; every Chinese tag maps here.
    ZhHans,
    /// German.
    De,
}

impl Locale {
    /// Every supported locale.
    pub const ALL: [Self; 6] = [
        Self::En,
        Self::Es,
        Self::Ru,
        Self::Ja,
        Self::ZhHans,
        Self::De,
    ];

    /// The code stored with an account and used as the catalog's file name.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Es => "es",
            Self::Ru => "ru",
            Self::Ja => "ja",
            Self::ZhHans => "zh-Hans",
            Self::De => "de",
        }
    }

    /// The locale for a BCP 47 tag, by its language subtag.
    ///
    /// The subtag is the text before the first `-` or `_`, matched
    /// case-insensitively with surrounding whitespace trimmed. Every Chinese
    /// tag is [`Locale::ZhHans`]. An unsupported or empty tag is `None`.
    #[must_use]
    pub fn from_tag(tag: &str) -> Option<Self> {
        let language = tag.trim().split(['-', '_']).next().unwrap_or_default();
        match language.to_ascii_lowercase().as_str() {
            "en" => Some(Self::En),
            "es" => Some(Self::Es),
            "ru" => Some(Self::Ru),
            "ja" => Some(Self::Ja),
            "zh" => Some(Self::ZhHans),
            "de" => Some(Self::De),
            _ => None,
        }
    }

    /// Reads a stored [`code`](Self::code); anything else is English.
    #[must_use]
    pub fn from_code_or_default(code: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|locale| locale.code() == code)
            .unwrap_or_default()
    }
}

/// The embedded catalog files, one per locale.
const EMBEDDED: [(Locale, &str); 6] = [
    (Locale::En, include_str!("i18n/locales/en.json")),
    (Locale::Es, include_str!("i18n/locales/es.json")),
    (Locale::Ru, include_str!("i18n/locales/ru.json")),
    (Locale::Ja, include_str!("i18n/locales/ja.json")),
    (Locale::ZhHans, include_str!("i18n/locales/zh-Hans.json")),
    (Locale::De, include_str!("i18n/locales/de.json")),
];

/// The embedded catalogs, parsed once.
static CATALOG: LazyLock<Catalog> = LazyLock::new(|| Catalog::new(&EMBEDDED));

/// Words the message `key` in `locale`, substituting each `{name}` from `args`.
///
/// Falls back to English when the locale's message is missing or holds a
/// different set of placeholder names, and returns `key` itself when English
/// has none either. Substitution is one pass: an argument's text is never
/// scanned again, a placeholder with no argument stays as written, and an
/// unused argument is ignored.
#[must_use]
pub fn t(locale: Locale, key: &str, args: &[(&str, &str)]) -> String {
    #[cfg(test)]
    {
        if let Some(catalog) = testing::current() {
            return catalog.translate(locale, key, args);
        }
    }
    CATALOG.translate(locale, key, args)
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    /// Appends the dot-joined path of every leaf under `value`, or says why it is malformed.
    fn leaf_paths(prefix: &str, value: &Value, out: &mut Vec<(String, String)>) -> bool {
        match value {
            Value::Object(map) => map.iter().all(|(key, child)| {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                leaf_paths(&path, child, out)
            }),
            Value::String(message) => {
                out.push((prefix.to_owned(), message.clone()));
                true
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) => false,
        }
    }

    #[test]
    fn from_tag_matches_the_language_subtag() {
        assert_eq!(Locale::from_tag("de-AT"), Some(Locale::De), "de-AT");
        assert_eq!(Locale::from_tag("zh-TW"), Some(Locale::ZhHans), "zh-TW");
        assert_eq!(Locale::from_tag("zh-Hant"), Some(Locale::ZhHans), "zh-Hant");
        assert_eq!(
            Locale::from_tag("zh-Hans-CN"),
            Some(Locale::ZhHans),
            "zh-Hans-CN"
        );
        assert_eq!(Locale::from_tag("zh"), Some(Locale::ZhHans), "zh");
        assert_eq!(Locale::from_tag("EN-us"), Some(Locale::En), "EN-us");
        assert_eq!(
            Locale::from_tag("pt_BR"),
            None,
            "underscore separator, unsupported"
        );
        assert_eq!(
            Locale::from_tag("es_MX"),
            Some(Locale::Es),
            "underscore separator"
        );
        assert_eq!(
            Locale::from_tag("  ja  "),
            Some(Locale::Ja),
            "whitespace is trimmed"
        );
        assert_eq!(Locale::from_tag("fr"), None, "unsupported language");
        assert_eq!(Locale::from_tag(""), None, "empty tag");
        assert_eq!(Locale::from_tag("english"), None, "only the subtag counts");
        assert_eq!(Locale::from_tag("-de"), None, "empty language subtag");
    }

    #[test]
    fn code_round_trips() {
        for locale in Locale::ALL {
            assert_eq!(
                Locale::from_code_or_default(locale.code()),
                locale,
                "{} maps back",
                locale.code()
            );
        }
        let codes: Vec<&str> = Locale::ALL.into_iter().map(Locale::code).collect();
        assert_eq!(
            codes,
            ["en", "es", "ru", "ja", "zh-Hans", "de"],
            "the six codes in order"
        );
    }

    #[test]
    fn from_code_or_default_is_exact() {
        for code in ["", "fr", "EN", "zh", "zh-hans", " de", "de-AT"] {
            assert_eq!(
                Locale::from_code_or_default(code),
                Locale::En,
                "\"{code}\" is not a stored code"
            );
        }
    }

    #[test]
    fn default_locale_is_english() {
        assert_eq!(Locale::default(), Locale::En, "English is the default");
    }

    #[test]
    fn embedded_english_is_well_formed() {
        let value: Value = serde_json::from_str(EMBEDDED[0].1).expect("en.json parses");
        assert!(value.is_object(), "the root is an object");
        let mut leaves = Vec::new();
        assert!(
            leaf_paths("", &value, &mut leaves),
            "every leaf of en.json is a string"
        );
        for (path, message) in &leaves {
            assert_eq!(
                CATALOG.message(Locale::En, path),
                Some(message.as_str()),
                "{path} is in the parsed catalog"
            );
            let slots = message::pieces(message)
                .into_iter()
                .filter(|piece| matches!(piece, message::Piece::Slot(_)))
                .count();
            assert_eq!(
                message.matches('{').count(),
                slots,
                "{path}: every `{{` opens a lower_snake placeholder"
            );
            assert_eq!(
                message.matches('}').count(),
                slots,
                "{path}: every `}}` closes a lower_snake placeholder"
            );
        }
    }

    #[test]
    fn embedded_catalog_returns_the_key_when_unknown() {
        assert_eq!(
            t(Locale::De, "no.such.key", &[("x", "y")]),
            "no.such.key",
            "a key in no catalog comes back as itself"
        );
    }

    #[test]
    fn test_catalog_guard_overrides_then_restores() {
        assert_eq!(
            t(Locale::De, "demo.hello", &[]),
            "demo.hello",
            "before the guard"
        );
        {
            let _guard = install_test_catalog(&[
                (Locale::En, r#"{"demo":{"hello":"Hello {name}"}}"#),
                (Locale::De, r#"{"demo":{"hello":"Hallo {name}"}}"#),
            ]);
            assert_eq!(
                t(Locale::De, "demo.hello", &[("name", "Ada")]),
                "Hallo Ada",
                "the guard's catalog is read"
            );
            assert_eq!(
                t(Locale::Es, "demo.hello", &[("name", "Ada")]),
                "Hello Ada",
                "a locale without a file falls back to English"
            );
        }
        assert_eq!(
            t(Locale::De, "demo.hello", &[]),
            "demo.hello",
            "after the guard"
        );
    }

    #[test]
    fn test_catalog_guards_nest() {
        let _outer = install_test_catalog(&[(Locale::En, r#"{"k":"outer"}"#)]);
        {
            let _inner = install_test_catalog(&[(Locale::En, r#"{"k":"inner"}"#)]);
            assert_eq!(t(Locale::En, "k", &[]), "inner", "the inner guard wins");
        }
        assert_eq!(t(Locale::En, "k", &[]), "outer", "the outer guard is back");
    }
}
