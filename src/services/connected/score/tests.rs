//! Tests for the Connected feed's ranking.

mod freshness;

use chrono::TimeDelta;
use serde_json::json;

use super::*;
use crate::{
    entities::status::{ConnectedMeta, StatusWired},
    services::connected::{features::FEATURE_COUNT, learning::Head},
};

/// A head that predicts 0.5 for every post.
const EVEN_HEAD: Head = Head {
    bias: 0.0,
    weights: [0.0; FEATURE_COUNT],
};

/// Heads that all predict 0.5.
const EVEN_HEADS: Heads = Heads {
    like: EVEN_HEAD,
    reply: EVEN_HEAD,
    boost: EVEN_HEAD,
    show_less: EVEN_HEAD,
    dwell: EVEN_HEAD,
};

/// The fixed time the tests rank at.
fn now() -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + TimeDelta::days(20_000)
}

/// A post of `author` without any engagement or signal, posted [`now`].
fn candidate(id: u128, author: u128) -> Candidate {
    Candidate {
        status_id: Uuid::from_u128(id),
        author_id: Uuid::from_u128(author),
        posted_at: now(),
        likes: 0,
        reactions: 0,
        boosts: 0,
        talk: 0,
        peer_boost: 0.0,
        peer_domain: None,
        reach: Reach::Outside,
        author_affinity: 0.0,
        social_proof: 0,
        tag_affinity: 0.0,
        best_tag: None,
        is_new_author: false,
        is_seen: false,
        text_similarity: None,
        image_similarity: None,
    }
}

/// A followed post whose score is `points` tenths of the affinity weight.
fn liked(id: u128, points: f64) -> Candidate {
    Candidate {
        reach: Reach::Followed,
        author_affinity: points,
        ..candidate(id, id)
    }
}

/// `post` as one the viewer was already served.
fn seen(post: Candidate) -> Candidate {
    Candidate {
        is_seen: true,
        ..post
    }
}

/// Outside posts 1, 2 and 3, the last closest to the viewer's interests.
fn similar_pool() -> Vec<Candidate> {
    (1..)
        .zip([0.7, 0.8, 0.9])
        .map(|(n, similarity)| Candidate {
            text_similarity: Some(similarity),
            ..candidate(n, n)
        })
        .collect()
}

/// Outside posts 1, 2 and 3, the last with the image closest to the viewer's interests.
fn alike_image_pool() -> Vec<Candidate> {
    (1..)
        .zip([0.7, 0.8, 0.9])
        .map(|(n, similarity)| Candidate {
            image_similarity: Some(similarity),
            ..candidate(n, n)
        })
        .collect()
}

/// Outside posts numbered from 1 with these text `similarities`.
fn pool_of(similarities: &[Option<f64>]) -> Vec<Candidate> {
    (1..)
        .zip(similarities)
        .map(|(n, &text_similarity)| Candidate {
            text_similarity,
            ..candidate(n, n)
        })
        .collect()
}

/// The text z-values of posts with `similarities`.
fn signals_of(similarities: &[Option<f64>]) -> Vec<f64> {
    similarity_z(&pool_of(similarities), |c| c.text_similarity)
}

/// Ranks `candidates` at [`now`] with the default weights and no tight limit.
fn rank_default(candidates: &[Candidate]) -> Vec<Ranked> {
    rank(candidates, &Weights::DEFAULT, now(), 50, None)
}

/// The placed status ids as numbers.
fn ids(ranked: &[Ranked]) -> Vec<u128> {
    ranked.iter().map(|r| r.status_id.as_u128()).collect()
}

/// The reasons of the only post `candidate` ranks to.
fn reasons_of(candidate: Candidate) -> Vec<Reason> {
    rank_default(&[candidate])
        .pop()
        .expect("one ranked post")
        .reasons
}

/// Ten followed posts and two outside ones, all equally engaged.
fn mixed_pool() -> Vec<Candidate> {
    (1..=12)
        .map(|n| Candidate {
            likes: 3,
            reach: if n <= 10 {
                Reach::Followed
            } else {
                Reach::Outside
            },
            ..candidate(n, n)
        })
        .collect()
}

/// The one-based slots whose first reason is exploration.
fn exploration_slots(ranked: &[Ranked]) -> Vec<usize> {
    ranked
        .iter()
        .zip(1..)
        .filter(|(post, _)| post.reasons.first() == Some(&Reason::Exploration))
        .map(|(_, slot)| slot)
        .collect()
}

/// The decay is HN-style gravity.
#[test]
fn decay_follows_gravity() {
    let fresh = (2.0 * std::f64::consts::SQRT_2).recip();
    assert!((decay(0.0) - fresh).abs() < 1e-9, "a fresh post");
    assert!((decay(2.0) - 0.125).abs() < 1e-9, "a two hour old post");
}

/// A post dated after `now` is treated as brand new.
#[test]
fn a_future_post_has_no_age() {
    let age = age_hours(now() + TimeDelta::hours(1), now());
    assert!(age.abs() < 1e-9, "the age is never negative");
}

/// Boosts and talk count double, and talk follows the replies weight.
#[test]
fn engagement_weights_boosts_and_talk() {
    let post = Candidate {
        likes: 1,
        reactions: 1,
        boosts: 1,
        talk: 1,
        ..candidate(1, 1)
    };
    assert!((engagement(&post, 1.0) - 6.0).abs() < 1e-9, "full replies");
    assert!((engagement(&post, 0.0) - 4.0).abs() < 1e-9, "no replies");
}

/// More engagement ranks higher.
#[test]
fn a_more_engaged_post_ranks_first() {
    let quiet = Candidate {
        likes: 1,
        ..candidate(1, 1)
    };
    let loud = Candidate {
        likes: 5,
        ..candidate(2, 2)
    };
    assert_eq!(ids(&rank_default(&[quiet, loud])), [2, 1], "loud first");
}

/// Age decays a post's engagement.
#[test]
fn an_older_post_with_equal_engagement_ranks_lower() {
    let older = Candidate {
        likes: 5,
        posted_at: now() - TimeDelta::hours(10),
        ..candidate(1, 1)
    };
    let newer = Candidate {
        likes: 5,
        ..candidate(2, 2)
    };
    assert_eq!(ids(&rank_default(&[older, newer])), [2, 1], "newer first");
}

/// Only unfollowed authors are discounted.
#[test]
fn followed_authors_escape_the_out_of_network_discount() {
    let outside = Candidate {
        likes: 5,
        ..candidate(1, 1)
    };
    let followed = Candidate {
        likes: 5,
        reach: Reach::Followed,
        ..candidate(2, 2)
    };
    assert_eq!(
        ids(&rank_default(&[outside, followed])),
        [2, 1],
        "followed first"
    );
}

/// A new author outranks an equal established one outside the network.
#[test]
fn new_authors_get_a_boost_outside_the_network() {
    let established = Candidate {
        likes: 5,
        reach: Reach::TwoHop,
        ..candidate(1, 1)
    };
    let newcomer = Candidate {
        likes: 5,
        reach: Reach::TwoHop,
        is_new_author: true,
        ..candidate(2, 2)
    };
    assert_eq!(
        ids(&rank_default(&[established, newcomer])),
        [2, 1],
        "newcomer first"
    );
}

/// Repeats of an author yield to a weaker post of another.
#[test]
fn diversity_spreads_one_authors_posts() {
    let mut pool: Vec<Candidate> = (1..=3)
        .map(|n| Candidate {
            likes: 10,
            ..candidate(n, 100)
        })
        .collect();
    pool.push(Candidate {
        likes: 3,
        ..candidate(4, 200)
    });
    assert_eq!(
        ids(&rank_default(&pool)),
        [1, 2, 4, 3],
        "the other author goes before the third repeat"
    );
}

/// The repeat discount stops at the floor.
#[test]
fn diversity_never_drops_below_the_floor() {
    assert!((diversity(0) - 1.0).abs() < 1e-9, "no repeat");
    assert!((diversity(1) - 0.5).abs() < 1e-9, "one repeat");
    assert!((diversity(5) - DIVERSITY_FLOOR).abs() < 1e-9, "floored");
    assert!(
        (diversity(usize::MAX) - DIVERSITY_FLOOR).abs() < 1e-9,
        "a huge count is floored too"
    );
}

/// The default share gives one slot in five to exploration.
#[test]
fn every_fifth_slot_is_exploration() {
    let ranked = rank(&mixed_pool(), &Weights::DEFAULT, now(), 10, None);
    assert_eq!(ranked.len(), 10, "the limit is filled");
    assert_eq!(exploration_slots(&ranked), [5, 10], "fifth and tenth");
}

/// A zero share never explores.
#[test]
fn zero_exploration_places_no_exploration_slot() {
    let weights = Weights {
        exploration: 0.0,
        ..Weights::DEFAULT
    };
    let ranked = rank(&mixed_pool(), &weights, now(), 12, None);
    assert_eq!(ranked.len(), 12, "everything is placed");
    assert!(exploration_slots(&ranked).is_empty(), "no exploration");
}

/// Without outsiders the slots are filled by score.
#[test]
fn no_outside_candidates_fills_normally() {
    let pool: Vec<Candidate> = (1..=6)
        .map(|n| Candidate {
            reach: Reach::Followed,
            ..candidate(n, n)
        })
        .collect();
    let ranked = rank_default(&pool);
    assert_eq!(ids(&ranked), [1, 2, 3, 4, 5, 6], "all placed in order");
    assert!(exploration_slots(&ranked).is_empty(), "no exploration");
}

/// Exploration picks the fastest outsider, not the highest score.
#[test]
fn exploration_takes_the_fastest_outsider() {
    let followed = Candidate {
        reach: Reach::Followed,
        author_affinity: 10.0,
        ..candidate(1, 1)
    };
    let liked_author = Candidate {
        likes: 1,
        author_affinity: 10.0,
        ..candidate(2, 2)
    };
    let fast = Candidate {
        likes: 10,
        ..candidate(3, 3)
    };
    let weights = Weights {
        exploration: 0.5,
        ..Weights::DEFAULT
    };
    let ranked = rank(&[followed, liked_author, fast], &weights, now(), 3, None);
    assert_eq!(ids(&ranked), [1, 3, 2], "the fast outsider explores");
}

/// Only the three strongest reasons are kept, ties in their fixed order.
#[test]
fn reasons_are_strongest_first_and_capped_at_three() {
    let everything = Candidate {
        likes: 5,
        reach: Reach::Followed,
        author_affinity: 10.0,
        social_proof: 5,
        tag_affinity: 10.0,
        best_tag: Some("rust".to_owned()),
        ..candidate(1, 1)
    };
    assert_eq!(
        reasons_of(everything.clone()),
        [
            Reason::Followed,
            Reason::Affinity,
            Reason::SocialProof { count: 5 }
        ],
        "capped at three"
    );
    let weak_affinity = Candidate {
        author_affinity: 2.0,
        ..everything
    };
    assert_eq!(
        reasons_of(weak_affinity),
        [
            Reason::Followed,
            Reason::SocialProof { count: 5 },
            Reason::Tag {
                tag: "rust".to_owned()
            }
        ],
        "stronger signals first"
    );
}

/// A tag signal and a new author are reasons of their own.
#[test]
fn tags_and_new_authors_are_reasons() {
    let post = Candidate {
        tag_affinity: 5.0,
        best_tag: Some("rust".to_owned()),
        is_new_author: true,
        ..candidate(1, 1)
    };
    assert_eq!(
        reasons_of(post),
        [
            Reason::Tag {
                tag: "rust".to_owned()
            },
            Reason::NewAuthor
        ],
        "tag then new author"
    );
}

/// A velocity set by a peer's trend names the peer.
#[test]
fn peer_trending_names_the_peer() {
    let post = Candidate {
        peer_boost: 0.8,
        peer_domain: Some("poster.place".to_owned()),
        ..candidate(1, 1)
    };
    let value = serde_json::to_value(reasons_of(post)).expect("reasons serialize");
    assert_eq!(
        value,
        json!([{"kind": "trending", "domain": "poster.place"}]),
        "the peer is named"
    );
}

/// A velocity set by local engagement names no peer.
#[test]
fn local_trending_names_no_domain() {
    let post = Candidate {
        likes: 5,
        peer_boost: 0.1,
        peer_domain: Some("poster.place".to_owned()),
        ..candidate(1, 1)
    };
    let value = serde_json::to_value(reasons_of(post)).expect("reasons serialize");
    assert_eq!(
        value,
        json!([{"kind": "trending", "domain": null}]),
        "the domain is null, not absent"
    );
}

/// The wire form tags each reason with a `snake_case` kind.
#[test]
fn reason_kinds_serialize_snake_case() {
    let block = StatusWired {
        connected: ConnectedMeta {
            reasons: vec![Reason::SocialProof { count: 3 }, Reason::NewAuthor],
        },
    };
    let value = serde_json::to_value(block).expect("the block serializes");
    assert_eq!(
        value,
        json!({"connected": {"reasons": [
            {"kind": "social_proof", "count": 3},
            {"kind": "new_author"}
        ]}}),
        "snake case kinds"
    );
}

/// Similarity above the pool's usual lifts a post and becomes a reason.
#[test]
fn a_post_close_to_the_viewers_interests_outranks_an_equal_one() {
    let ranked = rank_default(&similar_pool());

    let first = ranked.first().expect("three ranked posts");
    assert_eq!(first.status_id, Uuid::from_u128(3), "the closest first");
    assert_eq!(first.reasons, [Reason::Similar], "and it says why");
}

/// A zero weight leaves similarity out of the order.
#[test]
fn the_content_weight_scales_similarity() {
    let weights = Weights {
        content: 0.0,
        ..Weights::DEFAULT
    };

    let ranked = rank(&similar_pool(), &weights, now(), 3, None);

    assert_eq!(ids(&ranked), [1, 2, 3], "the tie-break order");
}

/// Too few or equal similarities give nobody a signal.
#[test]
fn content_signals_need_a_spread_of_values() {
    let none = signals_of(&[None, None]);
    let one = signals_of(&[Some(0.9), None]);
    let equal = signals_of(&[Some(0.8), Some(0.8), Some(0.8)]);

    for signals in [none, one, equal] {
        assert!(signals.iter().all(|s| s.abs() < 1e-9), "zeros: {signals:?}");
    }
}

/// A similarity is signed by its side of the pool's mean.
#[test]
fn similarity_z_measures_against_the_pool() {
    let signals = signals_of(&[Some(0.9), Some(0.7), None]);

    let &[close, far, unknown] = signals.as_slice() else {
        panic!("one signal per candidate: {signals:?}");
    };
    assert!((close - 0.5).abs() < 1e-9, "one deviation above: {close}");
    assert!((far + 0.5).abs() < 1e-9, "one deviation below: {far}");
    assert!(unknown.abs() < 1e-9, "no similarity: {unknown}");
}

/// Far outliers are clamped to -1.
#[test]
fn similarity_z_is_clamped() {
    let mut similarities = vec![Some(0.9); 20];
    similarities.push(Some(0.1));

    let signals = signals_of(&similarities);

    let &outlier = signals.last().expect("one signal per candidate");
    assert!((outlier + 1.0).abs() < 1e-9, "floored: {outlier}");
}

/// The score counts no below-average likeness, though the feature keeps it.
#[test]
fn the_score_signal_stays_clamped_at_zero() {
    let pool = pool_of(&[Some(0.9), Some(0.7)]);

    let all = scored(&pool, &Weights::DEFAULT, now(), None);

    let far = all
        .iter()
        .find(|entry| entry.candidate.status_id == Uuid::from_u128(2))
        .expect("the far post");
    let &[_, _, _, _, text_feature, ..] = &far.features;
    assert!(far.signals.content.abs() < 1e-9, "no score signal");
    assert!((text_feature + 0.5).abs() < 1e-9, "signed: {text_feature}");
}

/// Placed posts carry their features and whether they explored.
#[test]
fn rank_fills_features_and_the_exploration_flag() {
    let followed = Candidate {
        likes: 3,
        posted_at: now() - TimeDelta::hours(12),
        reach: Reach::Followed,
        author_affinity: 5.0,
        ..candidate(1, 1)
    };
    let outsider = Candidate {
        likes: 3,
        ..candidate(2, 2)
    };
    let weights = Weights {
        exploration: 1.0,
        ..Weights::DEFAULT
    };

    let ranked = rank(&[followed, outsider], &weights, now(), 2, None);

    let [explored, other] = ranked.as_slice() else {
        panic!("two posts: {ranked:?}");
    };
    assert!(explored.is_exploration, "the outsider explores");
    assert!(!other.is_exploration, "the followed post does not");
    let velocity = decay(12.0) / decay(0.0);
    let expected = [0.5, 0.0, velocity, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.25];
    assert!(
        other
            .features
            .iter()
            .zip(expected)
            .all(|(actual, wanted)| (actual - wanted).abs() < 1e-9),
        "the followed post's features: {:?}",
        other.features
    );
}

/// A repeated author's post keeps its score from before the diversity discount.
#[test]
fn rank_reports_the_score_before_diversity() {
    let pool: Vec<Candidate> = (1..=2)
        .map(|n| Candidate {
            reach: Reach::Followed,
            author_affinity: 10.0,
            ..candidate(n, 100)
        })
        .collect();

    let ranked = rank_default(&pool);

    assert_eq!(ranked.len(), 2, "both placed");
    assert!(
        ranked
            .iter()
            .all(|post| (post.score - Weights::DEFAULT.affinity).abs() < 1e-9),
        "undiscounted: {ranked:?}"
    );
}

/// An image above the pool's usual lifts a post and becomes a reason.
#[test]
fn an_image_close_to_the_viewers_interests_outranks_an_equal_post() {
    let ranked = rank_default(&alike_image_pool());

    let first = ranked.first().expect("three ranked posts");
    assert_eq!(first.status_id, Uuid::from_u128(3), "the closest first");
    assert_eq!(first.reasons, [Reason::Similar], "and it says why");
}

/// A zero weight leaves image similarity out of the order.
#[test]
fn the_visual_weight_scales_image_similarity() {
    let weights = Weights {
        visual: 0.0,
        ..Weights::DEFAULT
    };

    let ranked = rank(&alike_image_pool(), &weights, now(), 3, None);

    assert_eq!(ids(&ranked), [1, 2, 3], "the tie-break order");
}

/// A post alike in both text and image says so once.
#[test]
fn text_and_image_similarity_give_one_similar_reason() {
    let pool: Vec<Candidate> = similar_pool()
        .into_iter()
        .map(|post| Candidate {
            image_similarity: post.text_similarity,
            ..post
        })
        .collect();

    let ranked = rank_default(&pool);

    let first = ranked.first().expect("three ranked posts");
    assert_eq!(first.status_id, Uuid::from_u128(3), "the closest first");
    assert_eq!(first.reasons, [Reason::Similar], "one reason, not two");
}

/// The image picker is measured against the pool's images alone.
#[test]
fn similarity_z_reads_the_picked_field() {
    let mut pool = alike_image_pool();
    pool.push(Candidate {
        text_similarity: Some(0.99),
        ..candidate(4, 4)
    });

    let signals = similarity_z(&pool, |c| c.image_similarity);

    let &[far, middle, close, text_only] = signals.as_slice() else {
        panic!("one signal per candidate: {signals:?}");
    };
    assert!(far < -0.5, "below the mean: {far}");
    assert!(middle.abs() < 1e-9, "at the mean: {middle}");
    assert!(close > 0.5, "above the mean: {close}");
    assert!(text_only.abs() < 1e-9, "no image similarity: {text_only}");
}

/// The wire form of the new reason is its kind alone.
#[test]
fn the_similar_reason_serializes_as_its_kind() {
    let value = serde_json::to_value(Reason::Similar).expect("the reason serializes");

    assert_eq!(value, json!({"kind": "similar"}), "only the kind");
}

/// No more than `limit` posts are placed.
#[test]
fn limit_caps_the_result() {
    let ranked = rank(&mixed_pool(), &Weights::DEFAULT, now(), 3, None);
    assert_eq!(ranked.len(), 3, "three posts");
}

/// No candidates make an empty feed.
#[test]
fn an_empty_input_ranks_nothing() {
    assert!(rank_default(&[]).is_empty(), "nothing to place");
}

/// Heads whose like head follows tag affinity alone.
fn tag_heads() -> Heads {
    let like = Head {
        bias: 0.0,
        weights: [0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    };
    Heads { like, ..EVEN_HEADS }
}

/// Posts 1 and 2 differing only in tag affinity, which post 2 has.
fn tagged_pool() -> [Candidate; 2] {
    [
        candidate(1, 1),
        Candidate {
            tag_affinity: 5.0,
            ..candidate(2, 2)
        },
    ]
}

/// The heads order the feed, while the stored score stays the hand one.
#[test]
fn a_learned_model_decides_the_order() {
    let weights = Weights {
        tag_affinity: 0.0,
        ..Weights::DEFAULT
    };
    let tied = rank(&tagged_pool(), &weights, now(), 2, None);
    assert_eq!(ids(&tied), [1, 2], "the hand weights tie");

    let ranked = rank(
        &tagged_pool(),
        &Weights::DEFAULT,
        now(),
        2,
        Some(&tag_heads()),
    );

    assert_eq!(ids(&ranked), [2, 1], "the tagged post first");
    let hand = rank_default(&tagged_pool());
    assert!(
        ranked
            .iter()
            .zip(hand)
            .all(|(learned, by_hand)| (learned.score - by_hand.score).abs() < 1e-9),
        "hand-weighted scores are reported: {ranked:?}"
    );
}

/// A slider at zero hides its feature from the heads.
#[test]
fn sliders_scale_the_learned_features() {
    let weights = Weights {
        tag_affinity: 0.0,
        ..Weights::DEFAULT
    };

    let ranked = rank(&tagged_pool(), &weights, now(), 2, Some(&tag_heads()));

    assert_eq!(ids(&ranked), [1, 2], "the tie-break order");
}

/// Certain show-less scores nothing rather than less, and still fills the feed.
#[test]
fn learned_scores_are_never_negative() {
    let never = Head {
        bias: -100.0,
        ..EVEN_HEAD
    };
    let heads = Heads {
        like: never,
        reply: never,
        boost: never,
        show_less: Head {
            bias: 100.0,
            ..EVEN_HEAD
        },
        dwell: never,
    };

    let pool = mixed_pool();
    let all = scored(&pool, &Weights::DEFAULT, now(), Some(&heads));
    let ranked = rank(&pool, &Weights::DEFAULT, now(), 5, Some(&heads));

    assert!(
        all.iter().all(|entry| entry.score >= 0.0),
        "no negative score: {all:?}"
    );
    assert_eq!(ranked.len(), 5, "the slots are filled");
}

/// A learned score is the lifted combination, discounted outside the network.
#[test]
fn learned_scores_are_lifted_and_discounted() {
    let pool = [
        Candidate {
            reach: Reach::Followed,
            ..candidate(1, 1)
        },
        candidate(2, 2),
        Candidate {
            is_new_author: true,
            ..candidate(3, 3)
        },
    ];

    let all = scored(&pool, &Weights::DEFAULT, now(), Some(&EVEN_HEADS));

    // Heads at one half combine to 0.25, which the offset lifts to 3.25.
    for (id, expected) in [(1, 3.25), (2, 3.25 * 0.7), (3, 3.25 * 0.7 * 1.25)] {
        let entry = all
            .iter()
            .find(|entry| entry.candidate.status_id == Uuid::from_u128(id))
            .expect("every post is scored");
        assert!(
            (entry.score - expected).abs() < 1e-9,
            "post {id}: {}",
            entry.score
        );
    }
}

/// Each slider scales its own feature, and the other four are left alone.
#[test]
fn slid_scales_the_slider_features() {
    let features = [1.0, 0.9, 0.8, 0.7, 0.6, 0.5, 0.4, 0.3, 0.2, 0.1];
    let weights = Weights {
        affinity: 2.0,
        social_proof: 3.0,
        velocity: 0.5,
        tag_affinity: 0.0,
        content: 1.5,
        visual: 2.5,
        ..Weights::DEFAULT
    };

    let scaled = slid(&features, &weights);

    let expected = [2.0, 2.7, 0.4, 0.0, 0.9, 1.25, 0.4, 0.3, 0.2, 0.1];
    assert!(
        scaled
            .iter()
            .zip(expected)
            .all(|(actual, wanted)| (actual - wanted).abs() < 1e-9),
        "scaled: {scaled:?}"
    );
}

/// A seen post yields to unseen ones above [`SEEN_FACTOR`] of its score only.
#[test]
fn a_seen_post_is_discounted() {
    let pool = [seen(liked(1, 10.0)), liked(2, 4.0), liked(3, 2.0)];

    let ranked = rank_default(&pool);

    assert_eq!(ids(&ranked), [2, 1, 3], "between the two unseen posts");
    let stored = ranked.get(1).expect("the seen post").score;
    let expected = Weights::DEFAULT.affinity * SEEN_FACTOR;
    assert!((stored - expected).abs() < 1e-9, "discounted: {stored}");
}

/// The discount never raises a post whose score is below zero.
#[test]
fn a_seen_post_with_a_negative_score_is_not_raised() {
    let pool = [seen(liked(1, -10.0)), liked(2, -5.0)];

    assert_eq!(ids(&rank_default(&pool)), [2, 1], "the seen one stays last");
}

/// Learned scores are discounted for a seen post too.
#[test]
fn a_seen_post_is_discounted_by_learned_heads() {
    let pool = [seen(liked(1, 0.0)), liked(2, 0.0)];

    let all = scored(&pool, &Weights::DEFAULT, now(), Some(&EVEN_HEADS));

    let order: Vec<u128> = all
        .iter()
        .map(|entry| entry.candidate.status_id.as_u128())
        .collect();
    assert_eq!(order, [2, 1], "the unseen post first");
    let last = all.last().expect("the seen post").score;
    let expected = 3.25 * SEEN_FACTOR;
    assert!((last - expected).abs() < 1e-9, "{last}");
}

/// Exploration passes over a faster outsider the viewer has seen.
#[test]
fn exploration_prefers_an_unseen_outsider() {
    let fast = seen(Candidate {
        likes: 10,
        ..candidate(1, 1)
    });
    let slow = Candidate {
        likes: 5,
        ..candidate(2, 2)
    };
    let weights = Weights {
        exploration: 1.0,
        ..Weights::DEFAULT
    };

    let ranked = rank(&[fast, slow], &weights, now(), 2, None);

    assert_eq!(ids(&ranked), [2, 1], "the unseen one explores first");
    assert!(
        ranked.iter().all(|post| post.is_exploration),
        "then the seen one: {ranked:?}"
    );
}

/// With every outsider seen, exploration still picks among them.
#[test]
fn exploration_falls_back_to_seen_outsiders() {
    let outsider = seen(candidate(2, 2));
    let weights = Weights {
        exploration: 1.0,
        ..Weights::DEFAULT
    };

    let ranked = rank(&[liked(1, 10.0), outsider], &weights, now(), 2, None);

    assert_eq!(ids(&ranked), [2, 1], "the seen outsider explores");
    assert!(
        ranked.first().is_some_and(|post| post.is_exploration),
        "in an exploration slot"
    );
}
