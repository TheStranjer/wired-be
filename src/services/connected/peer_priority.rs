//! How much the crawl wants to poll a peer next.

use crate::models::crawl_peer::CrawlPeer;

/// Weight of `NodeInfo` activity in a peer's priority.
pub const ACTIVITY_WEIGHT: f64 = 0.35;
/// Weight of local engagement with the peer's accounts.
pub const ENGAGEMENT_WEIGHT: f64 = 0.30;
/// Weight of the peer's in-degree in the peer graph.
pub const CENTRALITY_WEIGHT: f64 = 0.20;
/// Weight of the novelty bonus for rarely polled peers.
pub const NOVELTY_WEIGHT: f64 = 0.15;

/// Monthly active users at which the activity component is full.
const FULL_ACTIVITY: f64 = 10_000.0;
/// Local engagement at which the engagement component is full.
const FULL_ENGAGEMENT: f64 = 100.0;

/// A peer's priority in 0.0..=1.0.
///
/// `max_in_degree` is the largest in-degree in the graph, against which the
/// peer's own is measured.
#[must_use]
pub fn priority(peer: &CrawlPeer, max_in_degree: i32) -> f64 {
    let activity = peer
        .active_month
        .map_or(0.0, |users| log_share(users, FULL_ACTIVITY));
    let engagement = log_share(peer.local_engagement, FULL_ENGAGEMENT);
    let centrality = if max_in_degree <= 0 {
        0.0
    } else {
        (f64::from(peer.in_degree) / f64::from(max_in_degree)).clamp(0.0, 1.0)
    };
    let novelty = 1.0 / (1.0 + f64::from(peer.polls.max(0)));
    ACTIVITY_WEIGHT.mul_add(
        activity,
        ENGAGEMENT_WEIGHT.mul_add(
            engagement,
            CENTRALITY_WEIGHT.mul_add(centrality, NOVELTY_WEIGHT * novelty),
        ),
    )
}

/// `count` on a logarithmic scale that reaches 1.0 at `full`.
fn log_share(count: i32, full: f64) -> f64 {
    (f64::from(count.max(0)).ln_1p() / full.ln_1p()).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;

    /// A never-polled peer nothing is known about.
    fn quiet() -> CrawlPeer {
        CrawlPeer {
            host: "a.example".to_owned(),
            discovered_at: Utc::now(),
            software: None,
            active_month: None,
            local_posts: None,
            has_trends: false,
            nodeinfo_at: None,
            local_engagement: 0,
            in_degree: 0,
            polls: 0,
            priority: 0.0,
            last_polled_at: None,
            next_poll_at: None,
            trends_polled_at: None,
            last_request_at: None,
            failures: 0,
            retry_at: None,
        }
    }

    /// Asserts that `peer` scores `expected` against `max_in_degree`.
    fn assert_scores(peer: &CrawlPeer, max_in_degree: i32, expected: f64) {
        let score = priority(peer, max_in_degree);
        assert!(
            (score - expected).abs() < 1e-9,
            "scored {score}, expected {expected}"
        );
    }

    /// With nothing known, only the novelty bonus counts.
    #[test]
    fn a_never_polled_quiet_peer_scores_its_novelty() {
        assert_scores(&quiet(), 10, NOVELTY_WEIGHT);
    }

    /// Every component full makes the whole weight.
    #[test]
    fn a_busy_engaged_central_peer_scores_near_one() {
        let peer = CrawlPeer {
            active_month: Some(10_000),
            local_engagement: 100,
            in_degree: 40,
            ..quiet()
        };

        assert_scores(&peer, 40, 1.0);
    }

    /// No component leaves 0.0..=1.0.
    #[test]
    fn components_are_clamped() {
        let huge = CrawlPeer {
            active_month: Some(10_000_000),
            ..quiet()
        };
        let beyond = CrawlPeer {
            local_engagement: 1_000_000,
            in_degree: 50,
            ..quiet()
        };
        let negative = CrawlPeer {
            active_month: Some(-5),
            local_engagement: -5,
            in_degree: -5,
            polls: -1,
            ..quiet()
        };

        assert_scores(&huge, 10, ACTIVITY_WEIGHT + NOVELTY_WEIGHT);
        assert_scores(
            &beyond,
            10,
            ENGAGEMENT_WEIGHT + CENTRALITY_WEIGHT + NOVELTY_WEIGHT,
        );
        assert_scores(&negative, 10, NOVELTY_WEIGHT);
    }

    /// The bonus shrinks with every poll.
    #[test]
    fn polls_wear_off_the_novelty() {
        let peer = CrawlPeer {
            polls: 2,
            ..quiet()
        };

        assert_scores(&peer, 10, NOVELTY_WEIGHT / 3.0);
    }

    /// An edgeless graph gives nobody centrality.
    #[test]
    fn zero_max_in_degree_means_no_centrality() {
        let peer = CrawlPeer {
            in_degree: 5,
            ..quiet()
        };

        assert_scores(&peer, 0, NOVELTY_WEIGHT);
    }
}
