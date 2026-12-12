//! Normalisation of the host names a peer's `/api/v1/instance/peers` answers.
//!
//! The list is untrusted: only public DNS names survive. Blocked and rejected
//! domains are the crawler's to filter, as that needs the database.

use std::collections::HashSet;

use url::{Host, Url};

use crate::models::crawl_peer::PEERS_PER_RESPONSE;

/// The longest host name DNS allows.
const MAX_HOST_LEN: usize = 253;

/// Characters that make an entry more than a bare host name.
///
/// The backslash is among them because a URL parser reads it as `/`.
const FORBIDDEN_CHARS: &str = "/\\@:?#[]*";

/// Endings of names that are not reachable on the public internet.
const PRIVATE_SUFFIXES: [&str; 6] = [
    ".onion",
    ".i2p",
    ".local",
    ".localhost",
    ".internal",
    ".arpa",
];

/// The usable hosts of a peers list, normalised and deduplicated in order.
///
/// Only the first [`PEERS_PER_RESPONSE`] entries are read, and `own_host` is
/// never among the answers.
#[must_use]
pub fn normalize_peer_list(raw: &[String], own_host: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    raw.iter()
        .take(PEERS_PER_RESPONSE)
        .filter_map(|entry| normalize_host(entry))
        .filter(|host| host != own_host && seen.insert(host.clone()))
        .collect()
}

/// One entry normalised, or `None` when it is not a plain DNS name.
///
/// The entry is trimmed, lowercased, stripped of one trailing dot and put
/// through IDNA by [`Url`], so an international name answers as punycode. IP
/// literals, dotless names and private-network names are refused.
#[must_use]
pub fn normalize_host(raw: &str) -> Option<String> {
    let lowered = raw.trim().to_lowercase();
    let host = lowered.strip_suffix('.').unwrap_or(&lowered);
    let not_bare = |c: char| c.is_whitespace() || FORBIDDEN_CHARS.contains(c);
    if host.is_empty() || host.len() > MAX_HOST_LEN || host.contains(not_bare) {
        return None;
    }
    let url = Url::parse(&format!("https://{host}/")).ok()?;
    let Some(Host::Domain(name)) = url.host() else {
        return None;
    };
    is_public_name(name).then(|| name.to_owned())
}

/// Whether `name` has at least two non-empty labels and a public ending.
///
/// Empty labels are refused after IDNA, which can turn other characters into
/// dots and so hide a private ending behind a trailing one.
fn is_public_name(name: &str) -> bool {
    name.contains('.')
        && !name.split('.').any(str::is_empty)
        && !PRIVATE_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host every test treats as this instance's own.
    const OWN: &str = "wired.example";

    /// `entries` as the owned list a peer answers.
    fn list(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| (*entry).to_owned()).collect()
    }

    /// Case, padding and the trailing dot are dropped.
    #[test]
    fn entries_are_normalised() {
        assert_eq!(
            normalize_host(" Mastodon.Social. "),
            Some("mastodon.social".to_owned()),
            "trimmed, lowercased and without the trailing dot"
        );
    }

    /// International names are stored in their ASCII form.
    #[test]
    fn idn_hosts_become_punycode() {
        assert_eq!(
            normalize_host("bücher.example"),
            Some("xn--bcher-kva.example".to_owned()),
            "IDNA applies"
        );
    }

    /// Anything but a public DNS name is refused.
    #[test]
    fn invalid_entries_are_dropped() {
        let too_long = format!("{}example", "a.".repeat(130));
        for entry in [
            "",
            "   ",
            "10.0.0.1",
            "[::1]",
            "a.onion",
            "a.i2p",
            "printer.local",
            "a.localhost",
            "db.internal",
            "1.0.0.10.in-addr.arpa",
            "a.onion..",
            "a.onion\u{3002}",
            ".example",
            "foo",
            "x.example/path",
            "x.example\\path",
            "u@x.example",
            "x.example:8080",
            "x.example?q",
            "x.example#f",
            "*.example",
            "x .example",
            "x%2f.example",
            too_long.as_str(),
        ] {
            assert_eq!(normalize_host(entry), None, "{entry} is refused");
        }
    }

    /// This instance's host is left out, however it is spelled.
    #[test]
    fn own_host_is_dropped() {
        assert_eq!(
            normalize_peer_list(&list(&["Wired.Example.", "a.example"]), OWN),
            list(&["a.example"]),
            "this instance is not its own peer"
        );
    }

    /// A repeated host is answered once, where it first appeared.
    #[test]
    fn duplicates_keep_first_order() {
        assert_eq!(
            normalize_peer_list(
                &list(&["b.example", "a.example", "B.example.", "nope", "a.example"]),
                OWN
            ),
            list(&["b.example", "a.example"]),
            "one of each, first seen first"
        );
    }

    /// Entries past the cap are never read.
    #[test]
    fn only_the_first_5000_entries_count() {
        let entries: Vec<String> = (0..=PEERS_PER_RESPONSE)
            .map(|n| format!("h{n}.example"))
            .collect();

        let kept = normalize_peer_list(&entries, OWN);

        assert_eq!(kept.len(), PEERS_PER_RESPONSE, "the last entry is unread");
    }
}
