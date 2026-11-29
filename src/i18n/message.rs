//! Placeholder parsing and substitution for catalog messages.
//!
//! A placeholder is `{name}` where `name` is `lower_snake`. Any other brace is
//! literal text.

use std::collections::BTreeSet;

/// One piece of a message: literal text or a named placeholder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Piece<'a> {
    /// Text copied through unchanged.
    Text(&'a str),
    /// The name inside a well-formed `{name}`.
    Slot(&'a str),
}

/// Whether `name` is a well-formed placeholder name: `lower_snake`.
fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Splits `message` into literal text and placeholders, in order.
pub(super) fn pieces(message: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    let mut rest = message;
    while let Some((before, after)) = rest.split_once('{') {
        if !before.is_empty() {
            out.push(Piece::Text(before));
        }
        match after.split_once('}') {
            Some((name, tail)) if is_name(name) => {
                out.push(Piece::Slot(name));
                rest = tail;
            }
            _ => {
                out.push(Piece::Text("{"));
                rest = after;
            }
        }
    }
    if !rest.is_empty() {
        out.push(Piece::Text(rest));
    }
    out
}

/// The set of placeholder names `message` holds.
pub(super) fn placeholder_names(message: &str) -> BTreeSet<&str> {
    pieces(message)
        .into_iter()
        .filter_map(|piece| match piece {
            Piece::Slot(name) => Some(name),
            Piece::Text(_) => None,
        })
        .collect()
}

/// Appends the argument named `name`, or the placeholder as written when none matches.
fn push_slot(out: &mut String, name: &str, args: &[(&str, &str)]) {
    if let Some(&(_, value)) = args.iter().find(|&&(arg_name, _)| arg_name == name) {
        out.push_str(value);
        return;
    }
    out.push('{');
    out.push_str(name);
    out.push('}');
}

/// Substitutes `args` into `message` in one pass.
///
/// Substituted text is never scanned again, so an argument holding `{name}`
/// comes out verbatim.
pub(super) fn render(message: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(message.len());
    for piece in pieces(message) {
        match piece {
            Piece::Text(text) => out.push_str(text),
            Piece::Slot(name) => push_slot(&mut out, name, args),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_split_text_and_slots() {
        assert_eq!(
            pieces("Hi {name}, open {link}."),
            vec![
                Piece::Text("Hi "),
                Piece::Slot("name"),
                Piece::Text(", open "),
                Piece::Slot("link"),
                Piece::Text("."),
            ],
            "text and slots alternate in order"
        );
    }

    #[test]
    fn malformed_braces_stay_literal() {
        let message = "a {} b {Name} c {two words} d { e {x";
        assert!(
            placeholder_names(message).is_empty(),
            "no brace group here is a placeholder"
        );
        assert_eq!(
            render(message, &[("name", "x")]),
            message,
            "literal braces survive unchanged"
        );
    }

    #[test]
    fn nested_open_brace_still_finds_the_slot() {
        assert_eq!(
            render("{{x}", &[("x", "1")]),
            "{1",
            "the first brace is literal, the second opens the slot"
        );
    }

    #[test]
    fn names_are_a_set() {
        let names = placeholder_names("{b} {a} {b}");
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            vec!["a", "b"],
            "repeats collapse and order is sorted"
        );
    }

    #[test]
    fn digits_and_underscores_are_names() {
        assert_eq!(
            render("{a_1}", &[("a_1", "ok")]),
            "ok",
            "digits and underscores are allowed after the first letter"
        );
        assert!(
            placeholder_names("{1a} {_a}").is_empty(),
            "a name starts with a lowercase letter"
        );
    }

    #[test]
    fn render_substitutes_several_and_repeated() {
        assert_eq!(
            render("{a}-{b}-{a}", &[("a", "1"), ("b", "2")]),
            "1-2-1",
            "every occurrence is replaced"
        );
    }

    #[test]
    fn render_does_not_rescan_arguments() {
        assert_eq!(
            render("{a} {b}", &[("a", "{b}"), ("b", "2")]),
            "{b} 2",
            "an argument holding a placeholder is not expanded"
        );
    }

    #[test]
    fn render_keeps_unknown_and_ignores_unused() {
        assert_eq!(
            render("x {missing} y", &[("unused", "z")]),
            "x {missing} y",
            "an unmatched placeholder stays as written"
        );
    }
}
