//! The order one publish queues its deliveries in: inboxes of named
//! recipients first, then the biggest inboxes.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
};

/// The candidate inboxes of one publish, before deduplication and
/// filtering, split by why they are candidates.
///
/// An inbox appears once per account it stands for, so a shared inbox with
/// 40 followers behind it appears 40 times.
#[derive(Debug, Default)]
pub(super) struct Candidates {
    /// Inboxes a named recipient (a mention, a reply target, a quoted or
    /// boosted author, a direct-message recipient) is reached at.
    pub(super) named: Vec<String>,
    /// Everything else: follower inboxes, relay inboxes and extra inboxes.
    pub(super) rest: Vec<String>,
}

impl Candidates {
    /// Every candidate, named ones first, for the deduplicating filter.
    pub(super) fn all(&self) -> Vec<String> {
        self.named.iter().chain(&self.rest).cloned().collect()
    }
}

/// What a target sorts by: tier (`false` is tier 0), weight (heavier
/// first), then the inbox URL itself.
type SortKey = (bool, Reverse<usize>, String);

/// Sorts the deliverable `targets` into the order they are queued in.
///
/// Tier 0 holds every target some named recipient is reached at, tier 1 the
/// rest. Within a tier the heavier inbox goes first, its weight being how
/// many times it appears in `candidates` (named and rest together), and
/// ties go by inbox URL ascending, so the order is deterministic. Only
/// `targets` are returned; `candidates` only supply tiers and weights.
pub(super) fn order_targets(candidates: &Candidates, targets: Vec<String>) -> Vec<String> {
    let mut weights: HashMap<&str, usize> = HashMap::new();
    for inbox in candidates.named.iter().chain(&candidates.rest) {
        *weights.entry(inbox.as_str()).or_default() += 1;
    }
    let named: HashSet<&str> = candidates.named.iter().map(String::as_str).collect();
    let mut keyed: Vec<SortKey> = targets
        .into_iter()
        .map(|inbox| {
            let weight = weights.get(inbox.as_str()).copied().unwrap_or(1);
            (!named.contains(inbox.as_str()), Reverse(weight), inbox)
        })
        .collect();
    keyed.sort();
    keyed.into_iter().map(|(_, _, inbox)| inbox).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds the owned list a candidate set holds from `inboxes`, each
    /// repeated `times` times.
    fn repeated(inboxes: &[(&str, usize)]) -> Vec<String> {
        inboxes
            .iter()
            .flat_map(|(inbox, times)| std::iter::repeat_n((*inbox).to_owned(), *times))
            .collect()
    }

    /// Orders `targets` against the candidates `named` and `rest`.
    fn ordered(named: &[(&str, usize)], rest: &[(&str, usize)], targets: &[&str]) -> Vec<String> {
        let candidates = Candidates {
            named: repeated(named),
            rest: repeated(rest),
        };
        order_targets(
            &candidates,
            targets.iter().map(|target| (*target).to_owned()).collect(),
        )
    }

    /// A named inbox of weight 1 beats a follower inbox of weight 50.
    #[test]
    fn a_named_inbox_comes_before_a_heavier_follower_inbox() {
        let order = ordered(
            &[("https://m.example/inbox", 1)],
            &[("https://big.example/inbox", 50)],
            &["https://big.example/inbox", "https://m.example/inbox"],
        );

        assert_eq!(
            order,
            vec!["https://m.example/inbox", "https://big.example/inbox"],
            "tier 0 goes first whatever the weights"
        );
    }

    /// Follower inboxes go heaviest first.
    #[test]
    fn follower_inboxes_sort_by_weight_descending() {
        let order = ordered(
            &[],
            &[
                ("https://a.example/inbox", 2),
                ("https://b.example/inbox", 40),
                ("https://c.example/inbox", 7),
            ],
            &[
                "https://a.example/inbox",
                "https://b.example/inbox",
                "https://c.example/inbox",
            ],
        );

        assert_eq!(
            order,
            vec![
                "https://b.example/inbox",
                "https://c.example/inbox",
                "https://a.example/inbox"
            ],
            "40, then 7, then 2"
        );
    }

    /// Equal weights fall back to the inbox URL, ascending, whatever order
    /// the targets arrive in.
    #[test]
    fn ties_sort_by_url_ascending() {
        let order = ordered(
            &[
                ("https://z.example/inbox", 1),
                ("https://y.example/inbox", 1),
            ],
            &[
                ("https://b.example/inbox", 3),
                ("https://a.example/inbox", 3),
            ],
            &[
                "https://z.example/inbox",
                "https://b.example/inbox",
                "https://y.example/inbox",
                "https://a.example/inbox",
            ],
        );

        assert_eq!(
            order,
            vec![
                "https://y.example/inbox",
                "https://z.example/inbox",
                "https://a.example/inbox",
                "https://b.example/inbox"
            ],
            "URL order inside each tier"
        );
    }

    /// An inbox that is both named and a follower target appears once, in
    /// tier 0, and its weight counts both lists.
    #[test]
    fn a_named_follower_inbox_is_one_heavy_tier_zero_entry() {
        let order = ordered(
            &[
                ("https://a.example/inbox", 1),
                ("https://b.example/inbox", 1),
            ],
            &[
                ("https://b.example/inbox", 2),
                ("https://c.example/inbox", 9),
            ],
            &[
                "https://a.example/inbox",
                "https://b.example/inbox",
                "https://c.example/inbox",
            ],
        );

        assert_eq!(
            order,
            vec![
                "https://b.example/inbox",
                "https://a.example/inbox",
                "https://c.example/inbox"
            ],
            "b weighs 3 against a's 1, and both precede c's 9"
        );
    }

    /// Relay and extra inboxes weigh one per appearance in the list.
    #[test]
    fn relay_and_extra_inboxes_rank_by_their_own_count() {
        let order = ordered(
            &[],
            &[
                ("https://relay.example/inbox", 1),
                ("https://extra.example/inbox", 2),
                ("https://follower.example/inbox", 3),
            ],
            &[
                "https://relay.example/inbox",
                "https://extra.example/inbox",
                "https://follower.example/inbox",
            ],
        );

        assert_eq!(
            order,
            vec![
                "https://follower.example/inbox",
                "https://extra.example/inbox",
                "https://relay.example/inbox"
            ],
            "3, then 2, then 1"
        );
    }

    /// Candidates the filter dropped are not resurrected.
    #[test]
    fn only_the_given_targets_are_returned() {
        let order = ordered(
            &[("https://a.example/inbox", 1)],
            &[("https://b.example/inbox", 1)],
            &["https://b.example/inbox"],
        );

        assert_eq!(order, vec!["https://b.example/inbox"], "just the target");
        assert!(
            ordered(&[], &[], &[]).is_empty(),
            "no targets, no deliveries"
        );
    }
}
