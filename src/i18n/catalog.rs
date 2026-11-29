//! The parsed message catalogs and the lookup rules over them.

use std::collections::HashMap;

use serde_json::{Map, Value};

use super::{
    Locale,
    message::{placeholder_names, render},
};

/// Messages for every locale, as flat maps from dot-joined key to message.
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    /// Flat messages per locale; a locale whose file failed to parse is absent.
    messages: HashMap<Locale, HashMap<String, String>>,
}

impl Catalog {
    /// Parses one JSON source per locale.
    ///
    /// A source that does not parse as a JSON object is treated as missing and
    /// a leaf that is not a string is skipped; both are logged, never fatal.
    #[must_use]
    pub fn new(sources: &[(Locale, &str)]) -> Self {
        let mut messages = HashMap::new();
        for &(locale, source) in sources {
            if let Some(flat) = parse(locale, source) {
                let _previous = messages.insert(locale, flat);
            }
        }
        Self { messages }
    }

    /// The message for `key` in `locale`, if that catalog holds one.
    #[must_use]
    pub fn message(&self, locale: Locale, key: &str) -> Option<&str> {
        self.messages
            .get(&locale)
            .and_then(|flat| flat.get(key))
            .map(String::as_str)
    }

    /// Words `key` in `locale` with `args` substituted.
    ///
    /// The locale's message is used unless it is missing or holds a different
    /// set of placeholder names than English's (a stale translation); then
    /// English's is used. A key neither holds comes back as itself.
    #[must_use]
    pub fn translate(&self, locale: Locale, key: &str, args: &[(&str, &str)]) -> String {
        let chosen = match (self.message(locale, key), self.message(Locale::En, key)) {
            (Some(own), Some(english)) if placeholder_names(own) == placeholder_names(english) => {
                own
            }
            (_, Some(english)) | (Some(english), None) => english,
            (None, None) => {
                tracing::debug!(key, "i18n key is missing from every catalog");
                return key.to_owned();
            }
        };
        render(chosen, args)
    }
}

/// Parses one source into a flat map, or `None` when it is not a JSON object.
fn parse(locale: Locale, source: &str) -> Option<HashMap<String, String>> {
    let root = serde_json::from_str::<Map<String, Value>>(source)
        .map_err(|error| {
            tracing::warn!(
                locale = locale.code(),
                %error,
                "i18n catalog is not a JSON object; ignoring the file"
            );
        })
        .ok()?;
    let mut flat = HashMap::new();
    flatten(locale, "", root, &mut flat);
    Some(flat)
}

/// Flattens `node` into `out`, joining nested keys with dots.
fn flatten(
    locale: Locale,
    prefix: &str,
    node: Map<String, Value>,
    out: &mut HashMap<String, String>,
) {
    for (key, value) in node {
        let path = if prefix.is_empty() {
            key
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            Value::Object(child) => flatten(locale, &path, child, out),
            Value::String(message) => {
                let _previous = out.insert(path, message);
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) => {
                tracing::warn!(
                    locale = locale.code(),
                    key = path.as_str(),
                    "i18n catalog leaf is not a string; ignoring it"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a catalog from English and German sources.
    fn catalog(en: &str, de: &str) -> Catalog {
        Catalog::new(&[(Locale::En, en), (Locale::De, de)])
    }

    #[test]
    fn nested_keys_flatten() {
        let catalog = catalog(
            r#"{"mail":{"password_reset":{"subject":"Reset","body":"Hi"}},"top":"T"}"#,
            "{}",
        );
        assert_eq!(
            catalog.message(Locale::En, "mail.password_reset.subject"),
            Some("Reset"),
            "nested keys are dot-joined"
        );
        assert_eq!(
            catalog.message(Locale::En, "mail.password_reset.body"),
            Some("Hi"),
            "siblings flatten too"
        );
        assert_eq!(
            catalog.message(Locale::En, "top"),
            Some("T"),
            "a top-level leaf keeps its key"
        );
        assert_eq!(
            catalog.message(Locale::En, "mail"),
            None,
            "an object is not a message"
        );
    }

    #[test]
    fn non_string_leaves_are_ignored() {
        let catalog = catalog(
            r#"{"a":1,"b":null,"c":true,"d":["x"],"e":{"f":2,"g":"ok"},"h":"h"}"#,
            "{}",
        );
        for key in ["a", "b", "c", "d", "e.f"] {
            assert_eq!(
                catalog.message(Locale::En, key),
                None,
                "{key} is not a string leaf"
            );
        }
        assert_eq!(
            catalog.message(Locale::En, "e.g"),
            Some("ok"),
            "string siblings of a bad leaf survive"
        );
        assert_eq!(
            catalog.message(Locale::En, "h"),
            Some("h"),
            "later keys survive"
        );
    }

    #[test]
    fn unparsable_target_falls_back_to_english() {
        for broken in ["not json", "[]", "\"s\"", ""] {
            let catalog = catalog(r#"{"k":"English"}"#, broken);
            assert_eq!(
                catalog.translate(Locale::De, "k", &[]),
                "English",
                "\"{broken}\" gives the English message"
            );
        }
    }

    #[test]
    fn locale_message_is_used_when_present() {
        let catalog = catalog(r#"{"k":"English {n}"}"#, r#"{"k":"Deutsch {n}"}"#);
        assert_eq!(
            catalog.translate(Locale::De, "k", &[("n", "1")]),
            "Deutsch 1",
            "a matching translation wins"
        );
        assert_eq!(
            catalog.translate(Locale::En, "k", &[("n", "1")]),
            "English 1",
            "English reads its own message"
        );
    }

    #[test]
    fn missing_key_falls_back_to_english() {
        let catalog = catalog(r#"{"k":"English"}"#, "{}");
        assert_eq!(
            catalog.translate(Locale::De, "k", &[]),
            "English",
            "a key the target lacks reads English"
        );
        assert_eq!(
            catalog.translate(Locale::Ja, "k", &[]),
            "English",
            "a locale with no catalog reads English"
        );
    }

    #[test]
    fn mismatched_placeholders_fall_back_to_english() {
        let catalog = catalog(
            r#"{"k":"Hi {name}","m":"A {x} {y}"}"#,
            r#"{"k":"Hallo {nom}","m":"A {x}"}"#,
        );
        assert_eq!(
            catalog.translate(Locale::De, "k", &[("name", "N"), ("nom", "M")]),
            "Hi N",
            "a renamed placeholder is stale"
        );
        assert_eq!(
            catalog.translate(Locale::De, "m", &[("x", "1"), ("y", "2")]),
            "A 1 2",
            "a dropped placeholder is stale"
        );
    }

    #[test]
    fn placeholder_order_and_repeats_do_not_count_as_mismatch() {
        let catalog = catalog(r#"{"k":"{a} {b}"}"#, r#"{"k":"{b} {b} {a}"}"#);
        assert_eq!(
            catalog.translate(Locale::De, "k", &[("a", "1"), ("b", "2")]),
            "2 2 1",
            "only the set of names matters"
        );
    }

    #[test]
    fn key_missing_everywhere_returns_the_key() {
        let catalog = catalog("{}", "{}");
        assert_eq!(
            catalog.translate(Locale::De, "no.such.key", &[]),
            "no.such.key",
            "the key itself is the last resort"
        );
    }

    #[test]
    fn target_message_without_english_is_used() {
        let catalog = catalog("{}", r#"{"k":"Nur Deutsch"}"#);
        assert_eq!(
            catalog.translate(Locale::De, "k", &[]),
            "Nur Deutsch",
            "English has nothing to compare with or fall back to"
        );
    }

    #[test]
    fn substitution_rules_hold_through_translate() {
        let catalog = catalog(r#"{"k":"{a}/{b}/{a}/{gone}"}"#, "{}");
        assert_eq!(
            catalog.translate(Locale::En, "k", &[("a", "{b}"), ("b", "2"), ("extra", "z")]),
            "{b}/2/{b}/{gone}",
            "single pass, unknown stays literal, extra ignored"
        );
    }
}
