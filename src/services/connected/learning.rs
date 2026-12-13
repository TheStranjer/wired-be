//! The pure trainer of the Connected feed's learned ranking heads.
//!
//! Five heads each predict one thing a reader may do with a served post: like
//! it, reply to it, boost it, ask for less like it, or dwell on it. A head is
//! one logistic regression over the [`Features`] of schema v1, on purpose: a
//! small instance has a few thousand examples, which cannot support anything
//! larger.
//!
//! The [`Heads`] of a model are serialised into the database, so their
//! serialised form must stay backwards compatible within a schema version
//! ([`SCHEMA_VERSION`](super::features::SCHEMA_VERSION)).
//!
//! Nothing here reads the database or the clock.

use serde::{Deserialize, Serialize};

use super::features::{FEATURE_COUNT, Features};

/// What a reader did with one served post; each value is 0.0..=1.0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Targets {
    /// 1 when the reader favourited it.
    pub like: f64,
    /// 1 when the reader replied to it.
    pub reply: f64,
    /// 1 when the reader boosted it.
    pub boost: f64,
    /// 1 when the reader asked for less like it.
    pub show_less: f64,
    /// How long it held the reader, scaled to 0..=1 (opens count as 1).
    pub dwell: f64,
}

/// One training example.
#[derive(Clone, Debug, PartialEq)]
pub struct Example {
    /// The features the post was ranked on when it was served.
    pub features: Features,
    /// What the reader did.
    pub targets: Targets,
    /// How much the example counts (exploration slots count more).
    pub weight: f64,
    /// The hand-weighted score it was served with, for the baseline AUC.
    pub baseline: f64,
}

/// One logistic regression over the features.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Head {
    /// The intercept.
    pub bias: f64,
    /// One weight per feature, in schema order.
    pub weights: Features,
}

/// The five heads of a learned ranking model.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Heads {
    /// Predicts a favourite.
    pub like: Head,
    /// Predicts a reply.
    pub reply: Head,
    /// Predicts a boost.
    pub boost: Head,
    /// Predicts a request for less like the post.
    pub show_less: Head,
    /// Predicts how long the post holds the reader.
    pub dwell: Head,
}

/// Gradient descent settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrainConfig {
    /// Full passes over the examples.
    pub epochs: u32,
    /// The step size.
    pub learning_rate: f64,
    /// The L2 penalty on weights (not on the bias).
    pub l2: f64,
}

/// The settings nightly training uses.
pub const DEFAULT_TRAIN: TrainConfig = TrainConfig {
    epochs: 300,
    learning_rate: 0.5,
    l2: 1e-3,
};

/// How a trained model compares with the hand weights on held-out examples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Evaluation {
    /// The learned model's AUC.
    pub model: f64,
    /// The hand-weighted score's AUC.
    pub baseline: f64,
}

/// The logistic function.
fn sigmoid(z: f64) -> f64 {
    (1.0 + (-z).exp()).recip()
}

impl Head {
    /// The probability this head predicts for `features`.
    #[must_use]
    pub fn predict(&self, features: &Features) -> f64 {
        sigmoid(
            self.weights
                .iter()
                .zip(features)
                .fold(self.bias, |acc, (w, x)| w.mul_add(*x, acc)),
        )
    }
}

/// A head trained on `examples` for the target `pick` returns.
fn train_head(examples: &[Example], pick: fn(&Targets) -> f64, config: &TrainConfig) -> Head {
    let mut head = Head {
        bias: 0.0,
        weights: [0.0; FEATURE_COUNT],
    };
    let total: f64 = examples.iter().map(|example| example.weight).sum();
    if total <= 0.0 {
        return head;
    }
    for _ in 0..config.epochs {
        let mut weight_gradient = [0.0; FEATURE_COUNT];
        let mut bias_gradient = 0.0;
        for example in examples {
            let error = (head.predict(&example.features) - pick(&example.targets)) * example.weight;
            bias_gradient += error;
            for (g, x) in weight_gradient.iter_mut().zip(&example.features) {
                *g = error.mul_add(*x, *g);
            }
        }
        head.bias -= config.learning_rate * bias_gradient / total;
        for (w, g) in head.weights.iter_mut().zip(&weight_gradient) {
            let slope = config.l2.mul_add(*w, g / total);
            *w = config.learning_rate.mul_add(-slope, *w);
        }
    }
    head
}

/// All five heads trained on `examples`.
#[must_use]
pub fn train(examples: &[Example], config: &TrainConfig) -> Heads {
    Heads {
        like: train_head(examples, |t| t.like, config),
        reply: train_head(examples, |t| t.reply, config),
        boost: train_head(examples, |t| t.boost, config),
        show_less: train_head(examples, |t| t.show_less, config),
        dwell: train_head(examples, |t| t.dwell, config),
    }
}

impl Heads {
    /// The combined learned score of `features`.
    ///
    /// Likes, weighted replies, boosts and half the dwell, minus three times
    /// show-less.
    #[must_use]
    pub fn combined(&self, features: &Features, replies_weight: f64) -> f64 {
        let like = self.like.predict(features);
        let reply = self.reply.predict(features);
        let boost = self.boost.predict(features);
        let dwell = self.dwell.predict(features);
        let show_less = self.show_less.predict(features);
        (-3.0_f64).mul_add(
            show_less,
            0.5_f64.mul_add(dwell, replies_weight.mul_add(reply, like + boost)),
        )
    }
}

/// Whether the reader engaged with a post and did not ask for less.
///
/// Engaging is liking, replying, boosting or dwelling at least half the scale.
#[must_use]
pub const fn engaged(targets: &Targets) -> bool {
    let acted =
        targets.like > 0.0 || targets.reply > 0.0 || targets.boost > 0.0 || targets.dwell >= 0.5;
    acted && targets.show_less <= 0.0
}

/// How many items `items` yields, as a float.
fn tally<I: Iterator>(items: I) -> f64 {
    items.fold(0.0, |n, _| n + 1.0)
}

/// The area under the ROC curve of `(score, positive)` pairs, ties counted half.
///
/// `None` without both classes.
#[must_use]
pub fn auc(pairs: &[(f64, bool)]) -> Option<f64> {
    let mut sorted = pairs.to_vec();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut below = 0.0_f64;
    let mut positives = 0.0_f64;
    let mut rank_sum = 0.0_f64;
    for group in sorted.chunk_by(|a, b| a.0.total_cmp(&b.0).is_eq()) {
        let size = tally(group.iter());
        let hits = tally(group.iter().filter(|(_, positive)| *positive));
        // Ranks start at 1, and tied scores all take their group's average.
        let rank = below + f64::midpoint(1.0, size);
        rank_sum = rank.mul_add(hits, rank_sum);
        positives += hits;
        below += size;
    }
    let negatives = below - positives;
    if positives <= 0.0 || negatives <= 0.0 {
        return None;
    }
    Some((rank_sum - positives * (positives + 1.0) / 2.0) / (positives * negatives))
}

/// The AUC of `score` at telling which of `examples` were engaged with.
fn auc_of<F: Fn(&Example) -> f64>(examples: &[Example], score: F) -> Option<f64> {
    let pairs: Vec<(f64, bool)> = examples
        .iter()
        .map(|example| (score(example), engaged(&example.targets)))
        .collect();
    auc(&pairs)
}

/// Trains on the older 80% of `examples` and evaluates on the newest 20%.
///
/// The examples arrive oldest first. `None` when the held-out part lacks a
/// positive or a negative.
#[must_use]
pub fn train_and_evaluate(
    examples: &[Example],
    config: &TrainConfig,
    replies_weight: f64,
) -> Option<(Heads, Evaluation)> {
    let split = examples.len().saturating_mul(4).div_euclid(5);
    let (older, newer) = examples.split_at_checked(split)?;
    // The baseline comes first: it spares the training when one class is missing.
    let baseline = auc_of(newer, |example| example.baseline)?;
    let heads = train(older, config);
    let model = auc_of(newer, |example| {
        heads.combined(&example.features, replies_weight)
    })?;
    Some((heads, Evaluation { model, baseline }))
}

#[cfg(test)]
mod tests;
