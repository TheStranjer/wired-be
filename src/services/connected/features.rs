//! The fixed feature vector of a ranked post.
//!
//! The vector's order and formulas are a contract shared with the models
//! trained on it (`docs/CONNECTED_FEATURES.md`): any change to them bumps
//! [`SCHEMA_VERSION`].

use super::score::{AFFINITY_SCALE, Candidate, Reach, SOCIAL_PROOF_SCALE, TAG_SCALE, normalized};

/// The version of the feature vector's layout.
pub const SCHEMA_VERSION: i32 = 1;
/// How many features a vector holds.
pub const FEATURE_COUNT: usize = 10;
/// The features' names, in vector order.
pub const FEATURE_NAMES: [&str; FEATURE_COUNT] = [
    "affinity",
    "social_proof",
    "velocity",
    "tag_affinity",
    "text_similarity",
    "image_similarity",
    "followed",
    "two_hop",
    "new_author",
    "age",
];
/// The post age in hours at which the `age` feature is full.
pub const AGE_SCALE_HOURS: f64 = 48.0;

/// One post's features, in [`FEATURE_NAMES`] order.
pub type Features = [f64; FEATURE_COUNT];

/// The values of a candidate that depend on the ranking it is part of.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FeatureInputs {
    /// The ranking's velocity signal (0.0..=1.0).
    pub velocity: f64,
    /// Half the z-score of the text cosine in this ranking (-1.0..=1.0), 0.0 when unknown.
    pub text_z: f64,
    /// Half the z-score of the image cosine in this ranking (-1.0..=1.0), 0.0 when unknown.
    pub image_z: f64,
    /// Hours since the post was made.
    pub age_hours: f64,
}

/// The features of `candidate` given the ranking's per-candidate values.
#[must_use]
pub fn features_of(candidate: &Candidate, inputs: &FeatureInputs) -> Features {
    let flag = |set: bool| f64::from(u8::from(set));
    [
        normalized(candidate.author_affinity, AFFINITY_SCALE),
        normalized(f64::from(candidate.social_proof), SOCIAL_PROOF_SCALE),
        inputs.velocity.clamp(0.0, 1.0),
        normalized(candidate.tag_affinity, TAG_SCALE),
        inputs.text_z.clamp(-1.0, 1.0),
        inputs.image_z.clamp(-1.0, 1.0),
        flag(candidate.reach == Reach::Followed),
        flag(candidate.reach == Reach::TwoHop),
        flag(candidate.is_new_author),
        (inputs.age_hours / AGE_SCALE_HOURS).clamp(0.0, 1.0),
    ]
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use uuid::Uuid;

    use super::*;

    /// An outside post without any engagement or signal.
    fn candidate() -> Candidate {
        Candidate {
            status_id: Uuid::from_u128(1),
            author_id: Uuid::from_u128(2),
            posted_at: DateTime::UNIX_EPOCH,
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

    /// Ranking values that are all zero.
    const QUIET: FeatureInputs = FeatureInputs {
        velocity: 0.0,
        text_z: 0.0,
        image_z: 0.0,
        age_hours: 0.0,
    };

    /// The feature `name` of `candidate` under `inputs`.
    fn feature(name: &str, candidate: &Candidate, inputs: &FeatureInputs) -> f64 {
        FEATURE_NAMES
            .iter()
            .zip(features_of(candidate, inputs))
            .find(|(own, _)| **own == name)
            .map(|(_, value)| value)
            .expect("a known feature name")
    }

    /// Whether `actual` is `expected`, within rounding.
    fn close(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() < 1e-9
    }

    /// The layout is version 1, with every name in its place.
    #[test]
    fn the_layout_is_version_one() {
        assert_eq!(SCHEMA_VERSION, 1, "bump with any layout change");
        assert_eq!(
            FEATURE_NAMES.join(","),
            "affinity,social_proof,velocity,tag_affinity,text_similarity,\
             image_similarity,followed,two_hop,new_author,age",
            "the shared order"
        );
    }

    /// Affinity is a tenth of the points, clamped to -1..=1.
    #[test]
    fn affinity_is_scaled_and_clamped() {
        for (points, expected) in [(25.0, 1.0), (-3.0, -0.3)] {
            let post = Candidate {
                author_affinity: points,
                ..candidate()
            };
            let value = feature("affinity", &post, &QUIET);
            assert!(close(value, expected), "{points} points: {value}");
        }
    }

    /// Social proof is a fifth of the engaging accounts.
    #[test]
    fn social_proof_is_scaled() {
        let post = Candidate {
            social_proof: 2,
            ..candidate()
        };
        let value = feature("social_proof", &post, &QUIET);
        assert!(close(value, 0.4), "two accounts: {value}");
    }

    /// Velocity is the ranking's own signal.
    #[test]
    fn velocity_is_the_rankings_signal() {
        let inputs = FeatureInputs {
            velocity: 0.75,
            ..QUIET
        };
        let value = feature("velocity", &candidate(), &inputs);
        assert!(close(value, 0.75), "passed through: {value}");
    }

    /// Tag affinity is a tenth of the points.
    #[test]
    fn tag_affinity_is_scaled() {
        let post = Candidate {
            tag_affinity: 5.0,
            ..candidate()
        };
        let value = feature("tag_affinity", &post, &QUIET);
        assert!(close(value, 0.5), "five points: {value}");
    }

    /// Text likeness is the ranking's text value, and 0 when unknown.
    #[test]
    fn text_similarity_is_the_rankings_value() {
        let inputs = FeatureInputs {
            text_z: -0.5,
            ..QUIET
        };
        let known = feature("text_similarity", &candidate(), &inputs);
        let unknown = feature("text_similarity", &candidate(), &QUIET);
        assert!(close(known, -0.5), "below average: {known}");
        assert!(close(unknown, 0.0), "unknown: {unknown}");
    }

    /// Image likeness is the ranking's image value, and 0 when unknown.
    #[test]
    fn image_similarity_is_the_rankings_value() {
        let inputs = FeatureInputs {
            image_z: 0.5,
            ..QUIET
        };
        let known = feature("image_similarity", &candidate(), &inputs);
        let unknown = feature("image_similarity", &candidate(), &QUIET);
        assert!(close(known, 0.5), "above average: {known}");
        assert!(close(unknown, 0.0), "unknown: {unknown}");
    }

    /// The reach flag `name` of a post reached by `reach`.
    fn reach_flag(name: &str, reach: Reach) -> f64 {
        let post = Candidate {
            reach,
            ..candidate()
        };
        feature(name, &post, &QUIET)
    }

    /// Only a followed author sets `followed`.
    #[test]
    fn followed_flags_followed_authors() {
        assert!(close(reach_flag("followed", Reach::Followed), 1.0), "set");
        assert!(close(reach_flag("followed", Reach::TwoHop), 0.0), "two-hop");
        assert!(
            close(reach_flag("followed", Reach::Outside), 0.0),
            "outside"
        );
    }

    /// Only a two-hop author sets `two_hop`.
    #[test]
    fn two_hop_flags_two_hop_authors() {
        assert!(close(reach_flag("two_hop", Reach::TwoHop), 1.0), "set");
        assert!(
            close(reach_flag("two_hop", Reach::Followed), 0.0),
            "followed"
        );
        assert!(close(reach_flag("two_hop", Reach::Outside), 0.0), "outside");
    }

    /// Only a new author sets `new_author`.
    #[test]
    fn new_author_flags_new_authors() {
        let post = Candidate {
            is_new_author: true,
            ..candidate()
        };
        let new = feature("new_author", &post, &QUIET);
        let old = feature("new_author", &candidate(), &QUIET);
        assert!(close(new, 1.0), "new: {new}");
        assert!(close(old, 0.0), "established: {old}");
    }

    /// Age fills up over two days.
    #[test]
    fn age_fills_over_two_days() {
        for (age_hours, expected) in [(12.0, 0.25), (100.0, 1.0)] {
            let inputs = FeatureInputs { age_hours, ..QUIET };
            let value = feature("age", &candidate(), &inputs);
            assert!(close(value, expected), "{age_hours} h: {value}");
        }
    }

    /// Extreme inputs keep all ten features finite and within -1..=1.
    #[test]
    fn features_stay_in_bounds() {
        for sign in [1.0, -1.0] {
            let post = Candidate {
                author_affinity: sign * 1e12,
                social_proof: i32::MAX,
                tag_affinity: sign * 1e12,
                reach: Reach::Followed,
                is_new_author: true,
                ..candidate()
            };
            let inputs = FeatureInputs {
                velocity: sign * 1e12,
                text_z: sign * 1e12,
                image_z: sign * 1e12,
                age_hours: 1000.0,
            };
            let features = features_of(&post, &inputs);
            assert!(
                features.iter().all(|v| (-1.0..=1.0).contains(v)),
                "in bounds: {features:?}"
            );
        }
    }
}
