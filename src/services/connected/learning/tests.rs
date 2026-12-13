//! Tests for the learned ranking heads.

use super::*;

/// A head that predicts 0.5 for every post.
const ZERO: Head = Head {
    bias: 0.0,
    weights: [0.0; FEATURE_COUNT],
};

/// Heads that all predict 0.5.
const NEUTRAL: Heads = Heads {
    like: ZERO,
    reply: ZERO,
    boost: ZERO,
    show_less: ZERO,
    dwell: ZERO,
};

/// Whether `actual` is `expected`, within rounding.
fn close(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() < 1e-9
}

/// Features that are all zero but the affinity.
fn with_affinity(affinity: f64) -> Features {
    let mut features = [0.0; FEATURE_COUNT];
    features[0] = affinity;
    features
}

/// An example that was liked exactly when its affinity is positive.
fn example(affinity: f64) -> Example {
    Example {
        features: with_affinity(affinity),
        targets: Targets {
            like: f64::from(u8::from(affinity > 0.0)),
            ..Targets::default()
        },
        weight: 1.0,
        baseline: 0.0,
    }
}

/// 200 examples with alternating affinities of 1 and -1.
fn separable() -> Vec<Example> {
    [1.0, -1.0]
        .into_iter()
        .cycle()
        .take(200)
        .map(example)
        .collect()
}

/// The logistic function is one half at zero, and so is a zero head.
#[test]
fn zero_is_one_half() {
    assert!(close(sigmoid(0.0), 0.5), "sigmoid of 0");
    let predicted = ZERO.predict(&with_affinity(1.0));
    assert!(close(predicted, 0.5), "zero head: {predicted}");
}

/// Training finds that affinity decides the likes.
#[test]
fn a_head_learns_a_separable_signal() {
    let head = train(&separable(), &DEFAULT_TRAIN).like;
    assert!(head.weights[0] > 0.0, "affinity weight: {head:?}");
    let liked = head.predict(&with_affinity(1.0));
    let ignored = head.predict(&with_affinity(-1.0));
    assert!(liked > 0.8, "affinity 1: {liked}");
    assert!(ignored < 0.2, "affinity -1: {ignored}");
}

/// Examples without weight teach nothing, so only the negatives are learnt.
#[test]
fn weights_matter() {
    let mut examples = separable();
    for liked in examples.iter_mut().filter(|e| e.targets.like > 0.0) {
        liked.weight = 0.0;
    }
    let head = train(&examples, &DEFAULT_TRAIN).like;
    for affinity in [-1.0, 0.0, 1.0] {
        let predicted = head.predict(&with_affinity(affinity));
        assert!(predicted < 0.5, "affinity {affinity}: {predicted}");
    }
}

/// Without any examples, or any weight, every head stays neutral.
#[test]
fn no_examples_give_a_neutral_head() {
    assert_eq!(train(&[], &DEFAULT_TRAIN), NEUTRAL, "no examples");
    let weightless = Example {
        weight: 0.0,
        ..example(1.0)
    };
    assert_eq!(
        train(&[weightless], &DEFAULT_TRAIN),
        NEUTRAL,
        "no total weight"
    );
}

/// Each target trains its own head.
#[test]
fn each_target_trains_its_own_head() {
    let taught = |targets| {
        let only = Example {
            targets,
            ..example(1.0)
        };
        train(&[only], &DEFAULT_TRAIN)
    };
    let none = Targets::default();
    let replied = taught(Targets { reply: 1.0, ..none });
    assert!(replied.reply.bias > 0.0, "replied");
    assert!(replied.like.bias < 0.0, "not liked");
    let boosted = taught(Targets { boost: 1.0, ..none });
    assert!(boosted.boost.bias > 0.0, "boosted");
    let unwanted = taught(Targets {
        show_less: 1.0,
        ..none
    });
    assert!(unwanted.show_less.bias > 0.0, "asked for less");
    let held = taught(Targets { dwell: 1.0, ..none });
    assert!(held.dwell.bias > 0.0, "dwelt");
}

/// The combined score weighs the five predictions.
#[test]
fn combined_matches_a_hand_computation() {
    let biased = |bias| Head { bias, ..ZERO };
    let heads = Heads {
        like: ZERO,
        reply: biased(3.0_f64.ln()),
        boost: biased(-(3.0_f64.ln())),
        show_less: biased(-(9.0_f64.ln())),
        dwell: Head {
            bias: 0.0,
            weights: with_affinity(3.0_f64.ln()),
        },
    };
    // 0.5 like + 2 * 0.75 reply + 0.25 boost + 0.5 * 0.75 dwell - 3 * 0.1 show-less.
    let combined = heads.combined(&with_affinity(1.0), 2.0);
    assert!(close(combined, 2.325), "combined: {combined}");
}

/// Heads read back from their serialised form as they were.
#[test]
fn heads_survive_serialisation() {
    let heads = Heads {
        like: Head {
            bias: 0.5,
            weights: with_affinity(-0.25),
        },
        ..NEUTRAL
    };
    let json = serde_json::to_string(&heads).expect("heads serialise");
    let read: Heads = serde_json::from_str(&json).expect("heads deserialise");
    assert_eq!(read, heads, "round trip");
}

/// Any action or a long dwell is engagement, unless the reader asked for less.
#[test]
fn engagement_needs_an_action_and_no_show_less() {
    let none = Targets::default();
    for targets in [
        Targets { like: 1.0, ..none },
        Targets { reply: 1.0, ..none },
        Targets { boost: 1.0, ..none },
        Targets { dwell: 0.5, ..none },
    ] {
        assert!(engaged(&targets), "engaged: {targets:?}");
        let unwanted = Targets {
            show_less: 1.0,
            ..targets
        };
        assert!(!engaged(&unwanted), "asked for less: {unwanted:?}");
    }
    assert!(!engaged(&none), "nothing done");
    assert!(
        !engaged(&Targets {
            dwell: 0.49,
            ..none
        }),
        "a short dwell"
    );
}

/// Scored pairs and the area they should have.
type AucCase = (&'static [(f64, bool)], f64);

/// The AUC counts how often a positive outranks a negative.
#[test]
fn auc_ranks_positives_against_negatives() {
    let cases: [AucCase; 4] = [
        (&[(0.1, false), (0.9, true)], 1.0),
        (&[(0.9, false), (0.1, true)], 0.0),
        (&[(0.3, false), (0.3, true), (0.3, false)], 0.5),
        // Both positives outrank both negatives.
        (
            &[(0.1, false), (0.4, true), (0.35, false), (0.8, true)],
            1.0,
        ),
    ];
    for (pairs, expected) in cases {
        let area = auc(pairs).expect("both classes");
        assert!(close(area, expected), "{pairs:?}: {area}");
    }
}

/// A positive below one of two negatives wins three of four pairs.
#[test]
fn auc_counts_a_misordered_pair() {
    let area = auc(&[(0.1, false), (0.35, true), (0.4, false), (0.8, true)]).expect("both classes");
    assert!(close(area, 0.75), "three of four: {area}");
}

/// The AUC needs a positive and a negative.
#[test]
fn auc_needs_both_classes() {
    assert!(auc(&[]).is_none(), "nothing");
    assert!(auc(&[(0.1, true), (0.2, true)]).is_none(), "only positives");
    assert!(auc(&[(0.1, false)]).is_none(), "only negatives");
}

/// The learned model beats a baseline that cannot tell posts apart.
#[test]
fn training_beats_a_constant_baseline() {
    let (heads, evaluation) =
        train_and_evaluate(&separable(), &DEFAULT_TRAIN, 1.0).expect("both classes held out");
    assert!(heads.like.weights[0] > 0.0, "trained: {heads:?}");
    assert!(close(evaluation.model, 1.0), "{evaluation:?}");
    assert!(close(evaluation.baseline, 0.5), "{evaluation:?}");
}

/// Only the older 80% are trained on, and only the newest 20% are scored.
#[test]
fn the_newest_fifth_is_held_out() {
    // In the held-out tail affinity means the opposite of what it did before.
    let mut examples = separable();
    for held_out in examples.iter_mut().skip(160) {
        held_out.targets.like = 1.0 - held_out.targets.like;
        held_out.baseline = held_out.targets.like;
    }
    let (_, evaluation) =
        train_and_evaluate(&examples, &DEFAULT_TRAIN, 1.0).expect("both classes held out");
    assert!(close(evaluation.model, 0.0), "{evaluation:?}");
    assert!(close(evaluation.baseline, 1.0), "{evaluation:?}");
}

/// Nothing is evaluated when the held-out examples are all of one class.
#[test]
fn a_one_class_hold_out_is_not_evaluated() {
    let mut examples = separable();
    examples.extend(std::iter::repeat_n(example(-1.0), 100));
    assert!(
        train_and_evaluate(&examples, &DEFAULT_TRAIN, 1.0).is_none(),
        "only negatives held out"
    );
    assert!(
        train_and_evaluate(&[], &DEFAULT_TRAIN, 1.0).is_none(),
        "no examples"
    );
}
