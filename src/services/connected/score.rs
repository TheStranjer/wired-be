//! The pure ranking of the Connected feed.
//!
//! [`rank`] scores each [`Candidate`] from the viewer's signals and weights,
//! then fills the feed slot by slot: a share of slots goes to exploring
//! accounts outside the viewer's network, and every repeat of an author is
//! discounted. A score is the weighted sum of the signals, or comes from the
//! [`learning`](super::learning) heads when [`rank`] is given some. Either way,
//! a post the viewer was already served is discounted by [`SEEN_FACTOR`] and
//! explored only when no unseen outsider is left. The score also fades with age
//! as a whole, with half-life [`FRESHNESS_HALF_LIFE_HOURS`]. Nothing here reads
//! the database or the clock.

use std::{cmp::Ordering, collections::HashMap};

use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{
    features::{FeatureInputs, Features, features_of},
    learning::Heads,
};
use crate::{entities::status::Reason, models::connected_weights::Weights};

/// The score multiplier of a new author the viewer does not follow.
pub const NEW_AUTHOR_BOOST: f64 = 1.25;
/// The score multiplier of a post the viewer was already served.
pub const SEEN_FACTOR: f64 = 0.3;
/// Hours after which a post's whole score has halved.
pub const FRESHNESS_HALF_LIFE_HOURS: f64 = 12.0;
/// The score multiplier applied once per already placed post of an author.
pub const DIVERSITY_DECAY: f64 = 0.5;
/// The smallest multiplier author diversity applies.
pub const DIVERSITY_FLOOR: f64 = 0.1;
/// The author affinity points that count as a full signal.
pub const AFFINITY_SCALE: f64 = 10.0;
/// The number of engaging followed accounts that counts as a full signal.
pub const SOCIAL_PROOF_SCALE: f64 = 5.0;
/// The tag points that count as a full signal.
pub const TAG_SCALE: f64 = 10.0;
/// The deviation of similarities below which they count as equal.
pub const SIMILARITY_SPREAD_FLOOR: f64 = 1e-6;
/// The rounding tolerance when the exploration share adds up to a slot.
pub const SLOT_EPSILON: f64 = 1e-9;
/// The most reasons one post carries.
pub const MAX_REASONS: usize = 3;
/// What is added to a combined learned score, whose least value is its negative.
pub const LEARNED_OFFSET: f64 = 3.0;

/// How the viewer is connected to a candidate's author.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// The viewer follows the author.
    Followed,
    /// Someone the viewer follows follows the author.
    TwoHop,
    /// Neither.
    Outside,
}

/// One post the ranking may place, with the viewer's signals for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    /// The post.
    pub status_id: Uuid,
    /// Its author.
    pub author_id: Uuid,
    /// When it was posted, which the age decay is measured from.
    pub posted_at: DateTime<Utc>,
    /// Its favourites.
    pub likes: i32,
    /// Its emoji reactions.
    pub reactions: i32,
    /// Its reblogs.
    pub boosts: i32,
    /// Its replies and quotes.
    pub talk: i32,
    /// Normalized peer trend strength, 0.0 or 0.1..=1.0 (`post_rank_base.peer_boost`).
    pub peer_boost: f64,
    /// The peer [`peer_boost`](Self::peer_boost) came from.
    pub peer_domain: Option<String>,
    /// How the viewer is connected to the author.
    pub reach: Reach,
    /// Sum of the viewer's 90-day affinity points for the author (may be negative).
    pub author_affinity: f64,
    /// Accounts the viewer follows that favourited, reblogged or reacted.
    pub social_proof: i32,
    /// Sum of the viewer's tag points over the post's hashtags (+5 per followed tag).
    pub tag_affinity: f64,
    /// The post's hashtag with the most viewer points, if any has points > 0.
    pub best_tag: Option<String>,
    /// Whether the author has fewer than 25 followers.
    pub is_new_author: bool,
    /// Whether the reader was served it within the last day.
    pub is_seen: bool,
    /// Cosine similarity of the post's text to the viewer's interests, when both have vectors.
    pub text_similarity: Option<f64>,
    /// Cosine similarity of the post's image to the viewer's interests, when both have vectors.
    pub image_similarity: Option<f64>,
}

/// A placed post, its reasons and what it was ranked with.
#[derive(Clone, Debug, PartialEq)]
pub struct Ranked {
    /// The post.
    pub status_id: Uuid,
    /// Why it is in the feed, strongest first.
    pub reasons: Vec<Reason>,
    /// The signals it was ranked with.
    pub features: Features,
    /// Whether it filled an exploration slot.
    pub is_exploration: bool,
    /// Its hand-weighted score before author diversity, even when heads ranked it.
    ///
    /// The seen discount and the fade with age are already applied.
    ///
    /// Training measures a new model against this.
    pub score: f64,
}

/// The signals of one candidate that depend on the rest of the pool.
#[derive(Clone, Copy, Debug)]
struct Signals {
    /// The decayed engagement relative to the best candidate, or the peer boost.
    velocity: f64,
    /// How far above the pool's usual similarity to the viewer the text is (0.0..=1.0).
    content: f64,
    /// How far above the pool's usual similarity to the viewer the image is (0.0..=1.0).
    visual: f64,
}

/// A candidate with its computed score, waiting for a slot.
#[derive(Clone, Copy, Debug)]
struct Scored<'a> {
    /// The scored candidate.
    candidate: &'a Candidate,
    /// The score that orders the post, before author diversity.
    score: f64,
    /// The hand-weighted score, the same as `score` unless heads rank.
    hand_score: f64,
    /// The signals the score and the reasons were computed from.
    signals: Signals,
    /// The feature vector of the post in this ranking.
    features: Features,
}

/// Places up to `limit` of `candidates` for a viewer with `weights` at `now`.
///
/// `learned` heads, when given, score the posts instead of the hand-weighted
/// sum, on features the viewer's `weights` scale.
#[must_use]
pub fn rank(
    candidates: &[Candidate],
    weights: &Weights,
    now: DateTime<Utc>,
    limit: usize,
    learned: Option<&Heads>,
) -> Vec<Ranked> {
    let mut open = scored(candidates, weights, now, learned);
    let mut placed_by_author: HashMap<Uuid, usize> = HashMap::new();
    let mut ranked = Vec::new();
    let mut exploration_due = 0.0_f64;
    while ranked.len() < limit && !open.is_empty() {
        exploration_due += weights.exploration;
        let explored = if exploration_due >= 1.0 - SLOT_EPSILON {
            exploration_position(&open)
        } else {
            None
        };
        if explored.is_some() {
            exploration_due -= 1.0;
        }
        let Some(position) = explored.or_else(|| best_position(&open, &placed_by_author)) else {
            break;
        };
        let chosen = open.remove(position);
        *placed_by_author
            .entry(chosen.candidate.author_id)
            .or_default() += 1;
        ranked.push(Ranked {
            status_id: chosen.candidate.status_id,
            reasons: reasons(chosen.candidate, &chosen.signals, explored.is_some()),
            features: chosen.features,
            is_exploration: explored.is_some(),
            score: chosen.hand_score,
        });
    }
    ranked
}

/// Scores every candidate, sorted by score with the standard tie-breaks.
fn scored<'a>(
    candidates: &'a [Candidate],
    weights: &Weights,
    now: DateTime<Utc>,
    learned: Option<&Heads>,
) -> Vec<Scored<'a>> {
    let raw: Vec<f64> = candidates
        .iter()
        .map(|c| engagement(c, weights.replies) * decay(age_hours(c.posted_at, now)))
        .collect();
    let max_raw = raw.iter().copied().fold(0.0, f64::max);
    let text_by_candidate = similarity_z(candidates, |c| c.text_similarity);
    let image_by_candidate = similarity_z(candidates, |c| c.image_similarity);
    let mut all: Vec<Scored<'a>> = candidates
        .iter()
        .zip(raw)
        .zip(text_by_candidate)
        .zip(image_by_candidate)
        .map(|(((candidate, own_raw), text_z), image_z)| {
            let relative = if max_raw > 0.0 {
                own_raw / max_raw
            } else {
                0.0
            };
            // The score only rewards likeness above the pool's usual.
            let signals = Signals {
                velocity: relative.max(candidate.peer_boost),
                content: text_z.max(0.0),
                visual: image_z.max(0.0),
            };
            let age_h = age_hours(candidate.posted_at, now);
            let inputs = FeatureInputs {
                velocity: signals.velocity,
                text_z,
                image_z,
                age_hours: age_h,
            };
            let features = features_of(candidate, &inputs);
            let hand_score = for_age(score_of(candidate, &signals, weights), age_h);
            Scored {
                candidate,
                score: learned.map_or(hand_score, |heads| {
                    for_age(
                        learned_score_of(candidate, &features, weights, heads),
                        age_h,
                    )
                }),
                hand_score,
                signals,
                features,
            }
        })
        .collect();
    all.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| tie_break(left.candidate, right.candidate))
    });
    all
}

/// Half the z-score of the similarity `pick` reads, per candidate in order.
///
/// The models' cosines are bunched, so each is measured against the pool: two
/// deviations above the mean make 1.0, two below make -1.0. A post without a
/// similarity gets 0.0, and so does every post when fewer than two have one or
/// they are all but equal.
fn similarity_z(candidates: &[Candidate], pick: fn(&Candidate) -> Option<f64>) -> Vec<f64> {
    let known = || candidates.iter().filter_map(pick);
    let (sum, count) = known().fold((0.0_f64, 0.0_f64), |(sum, n), v| (sum + v, n + 1.0));
    if count < 2.0 {
        return vec![0.0; candidates.len()];
    }
    let mean = sum / count;
    let squares = known().fold(0.0_f64, |total, v| (v - mean).mul_add(v - mean, total));
    let deviation = (squares / count).sqrt();
    if deviation < SIMILARITY_SPREAD_FLOOR {
        return vec![0.0; candidates.len()];
    }
    candidates
        .iter()
        .map(|c| {
            pick(c).map_or(0.0, |similarity| {
                ((similarity - mean) / deviation / 2.0).clamp(-1.0, 1.0)
            })
        })
        .collect()
}

/// The weighted score of one candidate with the given signals.
fn score_of(candidate: &Candidate, signals: &Signals, weights: &Weights) -> f64 {
    let affinity = normalized(candidate.author_affinity, AFFINITY_SCALE);
    let social = normalized(f64::from(candidate.social_proof), SOCIAL_PROOF_SCALE);
    let tags = normalized(candidate.tag_affinity, TAG_SCALE);
    let likeness = weights
        .content
        .mul_add(signals.content, weights.visual * signals.visual);
    let total = weights.affinity.mul_add(
        affinity,
        weights.social_proof.mul_add(
            social,
            weights.velocity.mul_add(
                signals.velocity,
                weights.tag_affinity.mul_add(tags, likeness),
            ),
        ),
    );
    for_seen(candidate, for_reach(candidate, total, weights))
}

/// The score `heads` give one candidate with `features`, never negative.
fn learned_score_of(
    candidate: &Candidate,
    features: &Features,
    weights: &Weights,
    heads: &Heads,
) -> f64 {
    let combined = heads.combined(&slid(features, weights), weights.replies);
    let total = (combined + LEARNED_OFFSET).max(0.0);
    for_seen(candidate, for_reach(candidate, total, weights))
}

/// `features` as the viewer's sliders scale them for learned heads.
const fn slid(features: &Features, weights: &Weights) -> Features {
    let [
        affinity,
        social,
        velocity,
        tags,
        text,
        image,
        followed,
        two_hop,
        new_author,
        age,
    ] = *features;
    [
        affinity * weights.affinity,
        social * weights.social_proof,
        velocity * weights.velocity,
        tags * weights.tag_affinity,
        text * weights.content,
        image * weights.visual,
        followed,
        two_hop,
        new_author,
        age,
    ]
}

/// `total` after the out-of-network discount and the new-author boost.
const fn for_reach(candidate: &Candidate, total: f64, weights: &Weights) -> f64 {
    match candidate.reach {
        Reach::Followed => total,
        Reach::TwoHop | Reach::Outside => {
            let discounted = total * weights.out_of_network;
            if candidate.is_new_author {
                discounted * NEW_AUTHOR_BOOST
            } else {
                discounted
            }
        }
    }
}

/// `total` after the discount of an already served post.
///
/// A negative total stays as it is: multiplying it would raise the post.
const fn for_seen(candidate: &Candidate, total: f64) -> f64 {
    if candidate.is_seen {
        total.min(total * SEEN_FACTOR)
    } else {
        total
    }
}

/// `total` after the fade of a post `age_h` hours old.
///
/// A negative total stays as it is, like in [`for_seen`].
fn for_age(total: f64, age_h: f64) -> f64 {
    total.min(total * freshness(age_h))
}

/// The order of equally ranked posts: newest first, then by id.
fn tie_break(left: &Candidate, right: &Candidate) -> Ordering {
    right
        .posted_at
        .cmp(&left.posted_at)
        .then_with(|| left.status_id.cmp(&right.status_id))
}

/// Where in `open` the next exploration pick is: the fastest unseen outsider.
///
/// A seen outsider explores only when no unseen one is left.
fn exploration_position(open: &[Scored<'_>]) -> Option<usize> {
    open.iter()
        .enumerate()
        .filter(|(_, entry)| entry.candidate.reach == Reach::Outside)
        .min_by(|(_, left), (_, right)| {
            // `false` sorts first, so every unseen post beats every seen one.
            left.candidate
                .is_seen
                .cmp(&right.candidate.is_seen)
                .then_with(|| right.signals.velocity.total_cmp(&left.signals.velocity))
                .then_with(|| tie_break(left.candidate, right.candidate))
        })
        .map(|(position, _)| position)
}

/// Where in `open` the best post is once author diversity is applied.
///
/// `open` is in score order, so the first of equal values wins.
fn best_position(open: &[Scored<'_>], placed_by_author: &HashMap<Uuid, usize>) -> Option<usize> {
    let adjusted = |entry: &Scored<'_>| {
        let placed = placed_by_author.get(&entry.candidate.author_id);
        entry.score * diversity(placed.copied().unwrap_or_default())
    };
    open.iter()
        .enumerate()
        .min_by(|(_, left), (_, right)| adjusted(right).total_cmp(&adjusted(left)))
        .map(|(position, _)| position)
}

/// The score multiplier of an author with `placed` posts already in the feed.
fn diversity(placed: usize) -> f64 {
    DIVERSITY_DECAY
        .powi(i32::try_from(placed).unwrap_or(i32::MAX))
        .max(DIVERSITY_FLOOR)
}

/// The reasons of a placed post, strongest first, at most [`MAX_REASONS`].
fn reasons(candidate: &Candidate, signals: &Signals, is_exploration: bool) -> Vec<Reason> {
    let Signals {
        velocity,
        content,
        visual,
    } = *signals;
    // Text and image likeness share one reason, as strong as the stronger.
    let likeness = content.max(visual);
    let affinity = normalized(candidate.author_affinity, AFFINITY_SCALE);
    let social = normalized(f64::from(candidate.social_proof), SOCIAL_PROOF_SCALE);
    let tags = normalized(candidate.tag_affinity, TAG_SCALE);
    let followed = candidate.reach == Reach::Followed;
    let mut found: Vec<(f64, u8, Reason)> = [
        is_exploration.then_some((2.0, 0, Reason::Exploration)),
        followed.then_some((1.5, 1, Reason::Followed)),
        (affinity >= 0.1).then_some((affinity, 2, Reason::Affinity)),
        (candidate.social_proof >= 1).then_some((
            social,
            3,
            Reason::SocialProof {
                count: candidate.social_proof,
            },
        )),
        candidate
            .best_tag
            .as_ref()
            .filter(|_| tags >= 0.1)
            .map(|tag| (tags, 4, Reason::Tag { tag: tag.clone() })),
        (velocity >= 0.5).then(|| {
            // The peer is named only when its trend is what set the velocity.
            let domain = candidate
                .peer_domain
                .clone()
                .filter(|_| candidate.peer_boost >= velocity);
            (velocity, 5, Reason::Trending { domain })
        }),
        (candidate.is_new_author && !followed).then_some((0.3, 6, Reason::NewAuthor)),
        (likeness >= 0.5).then_some((likeness, 7, Reason::Similar)),
    ]
    .into_iter()
    .flatten()
    .collect();
    found.sort_by(|left, right| {
        right
            .0
            .total_cmp(&left.0)
            .then_with(|| left.1.cmp(&right.1))
    });
    found
        .into_iter()
        .take(MAX_REASONS)
        .map(|(_, _, reason)| reason)
        .collect()
}

/// Hours since `posted_at`, never negative.
fn age_hours(posted_at: DateTime<Utc>, now: DateTime<Utc>) -> f64 {
    let seconds = (now - posted_at).num_seconds().max(0);
    f64::from(i32::try_from(seconds).unwrap_or(i32::MAX)) / 3600.0
}

/// The share of its score a post keeps at `age_h` hours old: 1 when new, ½ after a half-life.
#[must_use]
pub fn freshness(age_h: f64) -> f64 {
    0.5_f64.powf(age_h.max(0.0) / FRESHNESS_HALF_LIFE_HOURS)
}

/// The gravity decay `1 / (age_h + 2)^1.5`.
#[must_use]
pub fn decay(age_h: f64) -> f64 {
    (age_h + 2.0).powf(1.5).recip()
}

/// Decay-free engagement with the replies weight applied to talk.
#[must_use]
pub fn engagement(c: &Candidate, replies_weight: f64) -> f64 {
    let quiet = f64::from(c.likes) + f64::from(c.reactions);
    let spread = 2.0_f64.mul_add(f64::from(c.boosts), quiet);
    (2.0 * replies_weight).mul_add(f64::from(c.talk), spread)
}

/// `value / scale` clamped to -1.0..=1.0.
pub(super) const fn normalized(value: f64, scale: f64) -> f64 {
    (value / scale).clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests;
