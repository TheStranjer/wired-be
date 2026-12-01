//! The search term of a request as a PostgreSQL `tsquery`.
//!
//! Every word of the term must match, and a word matches any word that starts
//! with it, so a half-typed word finds its completions (Synapse's PostgreSQL
//! search does the same). Words are runs of letters and digits, so no
//! character of a term reaches the `tsquery` syntax.

/// The most words of a term that are searched for; later ones are ignored.
const MAX_WORDS: usize = 32;

/// A search term, ready for the database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Terms {
    /// The `to_tsquery` text: the words as prefixes, joined by `&`.
    pub(super) query: String,
    /// The words, lowercased, for the response's `highlights`.
    pub(super) words: Vec<String>,
}

/// The words of `term`, or `None` when it has none.
pub(super) fn parse(term: &str) -> Option<Terms> {
    let words: Vec<String> = term
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(MAX_WORDS)
        .map(str::to_lowercase)
        .collect();
    if words.is_empty() {
        return None;
    }
    let query = words
        .iter()
        .map(|word| format!("{word}:*"))
        .collect::<Vec<_>>()
        .join(" & ");
    Some(Terms { query, words })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_become_prefix_matches_joined_by_and() {
        let terms = parse("Message 4").expect("two words");

        assert_eq!(terms.query, "message:* & 4:*");
        assert_eq!(terms.words, ["message", "4"]);
    }

    #[test]
    fn punctuation_never_reaches_the_query() {
        let terms = parse("a:b | !c' (d) \\ 'e'").expect("words");

        assert_eq!(terms.words, ["a", "b", "c", "d", "e"]);
        assert_eq!(terms.query, "a:* & b:* & c:* & d:* & e:*");
    }

    #[test]
    fn a_term_without_words_is_none() {
        assert_eq!(parse(""), None, "empty");
        assert_eq!(parse("  ,.!? "), None, "only punctuation");
    }

    #[test]
    fn letters_beyond_ascii_are_words() {
        let terms = parse("Straße ÅNGSTRÖM").expect("words");

        assert_eq!(terms.words, ["straße", "ångström"]);
    }

    #[test]
    fn only_the_first_words_count() {
        let long = (0..40)
            .map(|n| format!("w{n}"))
            .collect::<Vec<_>>()
            .join(" ");

        let terms = parse(&long).expect("words");

        assert_eq!(terms.words.len(), MAX_WORDS, "capped");
    }
}
