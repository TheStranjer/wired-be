//! Tests for the fade of a post's score with its age.

use super::*;

/// `post` as one written `hours` before [`now`].
fn aged(hours: i64, post: Candidate) -> Candidate {
    Candidate {
        posted_at: now() - TimeDelta::hours(hours),
        ..post
    }
}

/// The score halves with every half-life, and clock skew does not raise it.
#[test]
fn freshness_halves_every_half_life() {
    for (age_h, expected) in [(0.0, 1.0), (12.0, 0.5), (24.0, 0.25), (-3.0, 1.0)] {
        let kept = freshness(age_h);
        assert!((kept - expected).abs() < 1e-12, "at {age_h} hours: {kept}");
    }
}

/// Of two posts with the same signals the newer leads, with twice the score.
#[test]
fn a_newer_post_outranks_an_older_twin() {
    let pool = [aged(13, liked(1, 10.0)), aged(1, liked(2, 10.0))];

    let ranked = rank_default(&pool);

    let [newer, older] = ranked.as_slice() else {
        panic!("two posts: {ranked:?}");
    };
    assert_eq!(ids(&ranked), [2, 1], "the newer first");
    assert!(
        2.0_f64.mul_add(-older.score, newer.score).abs() < 1e-9,
        "twice the score: {ranked:?}"
    );
}

/// A strong but old post yields to a weaker new one.
#[test]
fn an_old_favorite_yields_to_a_new_post() {
    let pool = [aged(30, liked(1, 10.0)), aged(1, liked(2, 3.0))];

    assert_eq!(ids(&rank_default(&pool)), [2, 1], "the new one first");
}

/// Age never raises a post whose score is below zero.
#[test]
fn an_old_post_with_a_negative_score_is_not_raised() {
    let pool = [aged(24, liked(1, -10.0)), liked(2, -5.0)];

    assert_eq!(ids(&rank_default(&pool)), [2, 1], "the old one stays last");
}

/// Learned scores fade with age too.
#[test]
fn learned_scores_fade_with_age() {
    let pool = [aged(12, liked(1, 0.0)), liked(2, 0.0)];

    let all = scored(&pool, &Weights::DEFAULT, now(), Some(&EVEN_HEADS));

    let [newer, older] = all.as_slice() else {
        panic!("two posts: {all:?}");
    };
    assert_eq!(newer.candidate.status_id, Uuid::from_u128(2), "newer first");
    assert!((newer.score - 3.25).abs() < 1e-9, "{}", newer.score);
    assert!((older.score - 1.625).abs() < 1e-9, "{}", older.score);
}
