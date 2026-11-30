//! The glob patterns of push conditions, compiled to regular expressions.
//!
//! The spec's glob has `*` (any run of characters) and `?` (one character),
//! matched case-insensitively. Synapse compiles it the same way
//! (`rust/src/push/utils.rs`, `glob_to_regex`).

use regex::{Regex, RegexBuilder};

/// The largest compiled program, in bytes, a user's pattern may grow to.
const SIZE_LIMIT: usize = 100_000;

/// How a pattern is anchored in the text it is matched against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    /// The glob matches the whole text.
    Whole,
    /// The glob matches a part of the text that starts and ends at a word boundary.
    Words,
    /// As [`Mode::Words`], for a plain string that has no glob characters.
    Literal,
}

/// The regular expression for the glob `glob`, unanchored.
fn glob_body(glob: &str) -> String {
    let mut body = String::new();
    for next in glob.chars() {
        match next {
            '*' => body.push_str(".*"),
            '?' => body.push('.'),
            other => body.push_str(&regex::escape(&other.to_string())),
        }
    }
    body
}

/// The source of the regular expression that matches `pattern` in `mode`.
fn source(pattern: &str, mode: Mode) -> String {
    let body = match mode {
        Mode::Literal => regex::escape(pattern),
        Mode::Whole | Mode::Words => glob_body(pattern),
    };
    match mode {
        Mode::Whole => format!(r"\A{body}\z"),
        Mode::Words | Mode::Literal => format!(r"(?:^|\b|\W){body}(?:\b|\W|$)"),
    }
}

/// The case-insensitive regular expression for `pattern`, or `None` when it grows too large.
#[must_use]
pub fn compile(pattern: &str, mode: Mode) -> Option<Regex> {
    RegexBuilder::new(&source(pattern, mode))
        .case_insensitive(true)
        .dot_matches_new_line(true)
        .size_limit(SIZE_LIMIT)
        .build()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `pattern` matches `text` in `mode`.
    fn matches(pattern: &str, text: &str, mode: Mode) -> bool {
        compile(pattern, mode).is_some_and(|regex| regex.is_match(text))
    }

    /// A whole-value glob is case-insensitive, `*` takes zero or more characters, `?` one.
    #[test]
    fn whole_globs_match_the_entire_text() {
        assert!(matches("lunc?*", "Lunch plans", Mode::Whole), "prefix glob");
        assert!(matches("lunc?*", "LUNCH", Mode::Whole), "case-insensitive");
        assert!(!matches("lunc?*", "lunc", Mode::Whole), "? needs a char");
        assert!(!matches("lunc?*", " lunch", Mode::Whole), "leading space");
        assert!(
            matches("m.room.message", "m.room.message", Mode::Whole),
            "exact"
        );
        assert!(
            !matches("m.room.message", "mxroomxmessage", Mode::Whole),
            "dots are literal"
        );
    }

    /// A word glob matches a part of the text bounded by word boundaries.
    #[test]
    fn word_globs_match_at_word_boundaries() {
        assert!(
            matches("ex*ple", "An example event.", Mode::Words),
            "inside a body"
        );
        assert!(matches("ex*ple", "exple", Mode::Words), "whole body");
        assert!(
            matches("ex*ple", "An exciting triple-whammy", Mode::Words),
            "spans words"
        );
        assert!(matches("@room", "hello @room!", Mode::Words), "@room");
        assert!(matches("simple", "some simple.", Mode::Words), "a word");
        assert!(!matches("simple", "simples", Mode::Words), "not a prefix");
    }

    /// A literal has no glob characters: `*` and `?` stand for themselves.
    #[test]
    fn literals_are_not_globs() {
        assert!(
            matches("a*b", "hello a*b there", Mode::Literal),
            "the literal"
        );
        assert!(
            !matches("a*b", "hello aXb there", Mode::Literal),
            "no wildcard"
        );
    }
}
