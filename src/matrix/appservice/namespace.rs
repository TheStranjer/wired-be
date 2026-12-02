//! The namespaces of an application service: regexes over whole identifiers.

use regex::Regex;

/// One namespace entry: a regex and whether the claim is exclusive.
#[derive(Clone, Debug)]
pub struct Namespace {
    /// Whether nobody else may use what the regex matches.
    exclusive: bool,
    /// The regex, anchored to match whole identifiers only.
    regex: Regex,
}

impl Namespace {
    /// Compiles `pattern` so that it matches only a whole identifier.
    ///
    /// # Errors
    ///
    /// The regex error of an invalid `pattern`.
    pub fn new(pattern: &str, exclusive: bool) -> Result<Self, regex::Error> {
        // On its own first: `a)|(b` is invalid, yet would balance inside the
        // anchoring group and escape the anchors.
        Regex::new(pattern).map(drop)?;
        Ok(Self {
            exclusive,
            regex: Regex::new(&format!(r"\A(?:{pattern})\z"))?,
        })
    }

    /// Whether nobody else may use what the regex matches.
    #[must_use]
    pub const fn is_exclusive(&self) -> bool {
        self.exclusive
    }

    /// Whether the whole of `identifier` matches.
    #[must_use]
    pub fn matches(&self, identifier: &str) -> bool {
        self.regex.is_match(identifier)
    }
}

/// The namespaces of one application service.
#[derive(Clone, Debug, Default)]
pub struct Namespaces {
    /// Over user IDs.
    pub users: Vec<Namespace>,
    /// Over room aliases.
    pub aliases: Vec<Namespace>,
    /// Over room IDs.
    pub rooms: Vec<Namespace>,
}

/// The first of `namespaces` that matches `identifier`.
pub(super) fn first_match<'a>(
    namespaces: &'a [Namespace],
    identifier: &str,
) -> Option<&'a Namespace> {
    namespaces
        .iter()
        .find(|namespace| namespace.matches(identifier))
}

/// Whether the first of `namespaces` to match `identifier` is exclusive, as in Synapse.
pub(super) fn is_exclusive(namespaces: &[Namespace], identifier: &str) -> bool {
    first_match(namespaces, identifier).is_some_and(Namespace::is_exclusive)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_matches_only_whole_identifiers() {
        let namespace = Namespace::new("a|bc", true).unwrap();
        assert!(namespace.matches("a"));
        assert!(namespace.matches("bc"));
        for other in ["ab", "xa", "abc", "bcd", ""] {
            assert!(!namespace.matches(other), "{other}");
        }
    }

    #[test]
    fn a_pattern_with_its_own_anchors_still_works() {
        let namespace = Namespace::new(r"^@_x_.*:example\.org$", false).unwrap();
        assert!(namespace.matches("@_x_a:example.org"));
        assert!(!namespace.matches("@_y_a:example.org"));
        assert!(!namespace.is_exclusive());
    }

    #[test]
    fn invalid_patterns_are_refused() {
        for bad in ["(", "[a-", "a)|(b", "*"] {
            assert!(Namespace::new(bad, true).is_err(), "{bad}");
        }
    }
}
