//! `Accept-Language` parsing (RFC 9110 section 12.5.4).

use std::{cmp::Reverse, str::Split};

use super::Locale;

/// Weight of a range with no `q` parameter, in thousandths.
const FULL_WEIGHT: u16 = 1000;

/// Picks the interface language an `Accept-Language` value asks for.
///
/// `None` means the header names no language at all (empty, only `*`, or every
/// range skipped), which callers read as "the client did not say". A header
/// that names languages but none supported gives `Some(Locale::En)`.
#[must_use]
pub fn from_accept_language(header: &str) -> Option<Locale> {
    let mut ranges: Vec<(&str, u16)> = header.split(',').filter_map(parse_range).collect();
    if ranges.is_empty() {
        return None;
    }
    ranges.sort_by_key(|&(_, weight)| Reverse(weight));
    let picked = ranges
        .iter()
        .find_map(|&(tag, _)| Locale::from_tag(tag))
        .unwrap_or_default();
    Some(picked)
}

/// Reads one comma-separated item into its tag and weight.
///
/// `None` skips the item: empty, `*`, a malformed or out-of-range weight, or a
/// weight of 0.
fn parse_range(item: &str) -> Option<(&str, u16)> {
    let mut parts = item.split(';');
    let tag = parts.next().unwrap_or_default().trim();
    if tag.is_empty() || tag == "*" {
        return None;
    }
    let weight = weight_of(parts)?;
    (weight > 0).then_some((tag, weight))
}

/// The weight in thousandths from an item's parameters, or `None` when malformed.
fn weight_of(params: Split<'_, char>) -> Option<u16> {
    for param in params {
        let Some((name, value)) = param.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("q") {
            return parse_weight(value.trim());
        }
    }
    Some(FULL_WEIGHT)
}

/// Parses a `qvalue` (`0` to `1`, at most three decimals) into thousandths.
fn parse_weight(value: &str) -> Option<u16> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if !matches!(whole, "0" | "1")
        || fraction.len() > 3
        || !fraction.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let thousandths = format!("{whole}{fraction:0<3}").parse::<u16>().ok()?;
    (thousandths <= FULL_WEIGHT).then_some(thousandths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highest_weight_wins() {
        assert_eq!(
            from_accept_language("ja,de;q=0.5"),
            Some(Locale::Ja),
            "unweighted beats 0.5"
        );
        assert_eq!(
            from_accept_language("de;q=0.5, ja"),
            Some(Locale::Ja),
            "order in the header does not beat weight"
        );
        assert_eq!(
            from_accept_language("en-US,en;q=0.9"),
            Some(Locale::En),
            "region tags match their language"
        );
        assert_eq!(
            from_accept_language("fr, de;q=0.1"),
            Some(Locale::De),
            "unsupported ranges are passed over"
        );
    }

    #[test]
    fn named_but_unsupported_is_english() {
        assert_eq!(
            from_accept_language("fr-CA, pt;q=0.8"),
            Some(Locale::En),
            "languages named, none supported"
        );
    }

    #[test]
    fn naming_no_language_is_none() {
        for header in ["*", "", "  ", "de;q=0", "de;q=abc", " , ,", "*;q=0.5"] {
            assert_eq!(
                from_accept_language(header),
                None,
                "\"{header}\" names no usable language"
            );
        }
    }

    #[test]
    fn ties_keep_header_order() {
        assert_eq!(
            from_accept_language("de, ja"),
            Some(Locale::De),
            "equal weights keep the first"
        );
        assert_eq!(
            from_accept_language("ja;q=0.5, de;q=0.5"),
            Some(Locale::Ja),
            "explicit ties keep the first"
        );
        assert_eq!(
            from_accept_language("ja;q=0.5, de;q=0.50"),
            Some(Locale::Ja),
            "0.5 and 0.50 are the same weight"
        );
    }

    #[test]
    fn tags_match_case_insensitively() {
        assert_eq!(
            from_accept_language("DE-at"),
            Some(Locale::De),
            "uppercase language subtag"
        );
        assert_eq!(
            from_accept_language("ZH-hant;Q=0.9"),
            Some(Locale::ZhHans),
            "uppercase parameter name"
        );
    }

    #[test]
    fn bad_weights_skip_only_their_range() {
        for header in [
            "de;q=1.5, ja;q=0.2",
            "de;q=-1, ja;q=0.2",
            "de;q=.5, ja;q=0.2",
            "de;q=0.5555, ja;q=0.2",
            "de;q=, ja;q=0.2",
            "de;q=2, ja;q=0.2",
        ] {
            assert_eq!(
                from_accept_language(header),
                Some(Locale::Ja),
                "\"{header}\" skips the malformed range"
            );
        }
    }

    #[test]
    fn weight_forms() {
        assert_eq!(parse_weight("1"), Some(1000), "bare 1");
        assert_eq!(parse_weight("1.000"), Some(1000), "full precision 1");
        assert_eq!(parse_weight("1.001"), None, "above 1");
        assert_eq!(parse_weight("0"), Some(0), "bare 0");
        assert_eq!(parse_weight("0."), Some(0), "trailing dot");
        assert_eq!(parse_weight("0.7"), Some(700), "one decimal");
        assert_eq!(parse_weight("0.123"), Some(123), "three decimals");
        assert_eq!(parse_weight("00.5"), None, "leading zero padding");
    }

    #[test]
    fn extra_parameters_and_whitespace_are_tolerated() {
        assert_eq!(
            from_accept_language(" de ; foo=bar ; q = 0.4 , ja ; q=0.3 "),
            Some(Locale::De),
            "spaces around separators and unknown parameters"
        );
    }
}
