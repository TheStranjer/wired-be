//! The `connected_weights` table: a local user's Wired Connected feed weights.
//!
//! A user without a row has [`Weights::DEFAULT`]. A change arrives as a
//! [`WeightsPatch`], is checked by [`apply_patch`] and stored whole by
//! [`put`].

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::AppResult;

/// [`get`]: the nine weights of one user's row.
const GET_SQL: &str = "SELECT affinity, social_proof, velocity, tag_affinity, replies, \
     exploration, out_of_network, content, visual FROM connected_weights WHERE user_id = $1";

/// [`put`]: all nine weights of one user, written over any earlier row.
const PUT_SQL: &str = "INSERT INTO connected_weights (user_id, affinity, social_proof, \
     velocity, tag_affinity, replies, exploration, out_of_network, content, visual) \
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
     ON CONFLICT (user_id) DO UPDATE SET affinity = EXCLUDED.affinity, \
     social_proof = EXCLUDED.social_proof, velocity = EXCLUDED.velocity, \
     tag_affinity = EXCLUDED.tag_affinity, replies = EXCLUDED.replies, \
     exploration = EXCLUDED.exploration, out_of_network = EXCLUDED.out_of_network, \
     content = EXCLUDED.content, visual = EXCLUDED.visual, updated_at = now()";

/// A user's Connected feed weights.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, sqlx::FromRow)]
pub struct Weights {
    /// Multiplier of the viewer's own affinity for the author (0.0..=3.0).
    pub affinity: f64,
    /// Multiplier of engagement by accounts the viewer follows (0.0..=3.0).
    pub social_proof: f64,
    /// Multiplier of the post's decayed engagement velocity (0.0..=3.0).
    pub velocity: f64,
    /// Multiplier of the viewer's affinity for the post's hashtags (0.0..=3.0).
    pub tag_affinity: f64,
    /// Weight of replies and quotes inside engagement (0.0..=3.0).
    pub replies: f64,
    /// Share of feed slots given to accounts outside the viewer's network (0.0..=0.5).
    pub exploration: f64,
    /// Multiplier of posts by accounts the viewer does not follow (0.0..=1.0).
    pub out_of_network: f64,
    /// Multiplier of how close the post's text is to the viewer's interests (0.0..=3.0).
    pub content: f64,
    /// Multiplier of how close the post's image is to the images the viewer engages with (0.0..=3.0).
    pub visual: f64,
}

impl Weights {
    /// The defaults a user without a row gets.
    pub const DEFAULT: Self = Self {
        affinity: 1.0,
        social_proof: 1.0,
        velocity: 1.0,
        tag_affinity: 1.0,
        replies: 1.0,
        exploration: 0.2,
        out_of_network: 0.7,
        content: 1.0,
        visual: 1.0,
    };
}

/// A PUT body: any subset of the nine fields.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
pub struct WeightsPatch {
    /// The new [`Weights::affinity`], if it changes.
    pub affinity: Option<f64>,
    /// The new [`Weights::social_proof`], if it changes.
    pub social_proof: Option<f64>,
    /// The new [`Weights::velocity`], if it changes.
    pub velocity: Option<f64>,
    /// The new [`Weights::tag_affinity`], if it changes.
    pub tag_affinity: Option<f64>,
    /// The new [`Weights::replies`], if it changes.
    pub replies: Option<f64>,
    /// The new [`Weights::exploration`], if it changes.
    pub exploration: Option<f64>,
    /// The new [`Weights::out_of_network`], if it changes.
    pub out_of_network: Option<f64>,
    /// The new [`Weights::content`], if it changes.
    pub content: Option<f64>,
    /// The new [`Weights::visual`], if it changes.
    pub visual: Option<f64>,
}

/// `current` with `patch` applied, or the message of the first out-of-range field.
///
/// # Errors
///
/// `<field> must be between <lo> and <hi>` for the first patched value
/// outside its range, in the order the fields are declared. NaN is out of
/// every range.
pub fn apply_patch(current: Weights, patch: &WeightsPatch) -> Result<Weights, String> {
    Ok(Weights {
        affinity: checked("affinity", patch.affinity, current.affinity, 0.0, 3.0)?,
        social_proof: checked(
            "social_proof",
            patch.social_proof,
            current.social_proof,
            0.0,
            3.0,
        )?,
        velocity: checked("velocity", patch.velocity, current.velocity, 0.0, 3.0)?,
        tag_affinity: checked(
            "tag_affinity",
            patch.tag_affinity,
            current.tag_affinity,
            0.0,
            3.0,
        )?,
        replies: checked("replies", patch.replies, current.replies, 0.0, 3.0)?,
        exploration: checked(
            "exploration",
            patch.exploration,
            current.exploration,
            0.0,
            0.5,
        )?,
        out_of_network: checked(
            "out_of_network",
            patch.out_of_network,
            current.out_of_network,
            0.0,
            1.0,
        )?,
        content: checked("content", patch.content, current.content, 0.0, 3.0)?,
        visual: checked("visual", patch.visual, current.visual, 0.0, 3.0)?,
    })
}

/// `value` if it lies in `lo..=hi`, or `current` when there is no value.
fn checked(field: &str, value: Option<f64>, current: f64, lo: f64, hi: f64) -> Result<f64, String> {
    let Some(requested) = value else {
        return Ok(current);
    };
    if (lo..=hi).contains(&requested) {
        Ok(requested)
    } else {
        Err(format!("{field} must be between {lo:.1} and {hi:.1}"))
    }
}

/// `user_id`'s weights, or [`Weights::DEFAULT`].
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if the query fails.
pub async fn get(pool: &PgPool, user_id: Uuid) -> AppResult<Weights> {
    let stored = sqlx::query_as::<_, Weights>(GET_SQL)
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    Ok(stored.unwrap_or(Weights::DEFAULT))
}

/// Stores `weights` for `user_id` and returns them.
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if the write
/// fails, including for a `user_id` that names no user.
pub async fn put(pool: &PgPool, user_id: Uuid, weights: &Weights) -> AppResult<Weights> {
    sqlx::query(PUT_SQL)
        .bind(user_id)
        .bind(weights.affinity)
        .bind(weights.social_proof)
        .bind(weights.velocity)
        .bind(weights.tag_affinity)
        .bind(weights.replies)
        .bind(weights.exploration)
        .bind(weights.out_of_network)
        .bind(weights.content)
        .bind(weights.visual)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(*weights)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::local_user as user;

    /// A set of weights that differs from the default in every field.
    const CUSTOM: Weights = Weights {
        affinity: 2.0,
        social_proof: 1.5,
        velocity: 0.5,
        tag_affinity: 2.5,
        replies: 0.25,
        exploration: 0.4,
        out_of_network: 0.9,
        content: 2.25,
        visual: 1.75,
    };

    /// The refusal of `patch` applied to the defaults.
    fn refusal(patch: WeightsPatch) -> String {
        apply_patch(Weights::DEFAULT, &patch).expect_err("the patch is out of range")
    }

    #[tokio::test]
    async fn no_row_answers_the_defaults() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = user(&pool, "alice").await;

        let weights = get(&pool, alice.id).await.expect("the read works");

        assert_eq!(weights, Weights::DEFAULT, "no row means the defaults");
    }

    #[tokio::test]
    async fn put_then_get_round_trips() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = user(&pool, "alice").await;

        let stored = put(&pool, alice.id, &CUSTOM).await.expect("the insert");
        assert_eq!(stored, CUSTOM, "put answers what it stored");
        let read = get(&pool, alice.id).await.expect("the read works");
        assert_eq!(read, CUSTOM, "every column round-trips");

        let replaced = put(&pool, alice.id, &Weights::DEFAULT)
            .await
            .expect("the second put updates the row");
        assert_eq!(replaced, Weights::DEFAULT, "put answers the new set");
        let reread = get(&pool, alice.id).await.expect("the read works");
        assert_eq!(reread, Weights::DEFAULT, "the row was replaced");
    }

    #[test]
    fn a_patch_changes_only_its_fields() {
        let patch = WeightsPatch {
            velocity: Some(2.5),
            out_of_network: Some(0.1),
            ..WeightsPatch::default()
        };

        let patched = apply_patch(CUSTOM, &patch).expect("both values are in range");

        assert_eq!(
            patched,
            Weights {
                velocity: 2.5,
                out_of_network: 0.1,
                ..CUSTOM
            },
            "the other fields keep their current values"
        );
    }

    #[test]
    fn affinity_above_three_is_refused() {
        let message = refusal(WeightsPatch {
            affinity: Some(3.1),
            ..WeightsPatch::default()
        });

        assert_eq!(message, "affinity must be between 0.0 and 3.0", "affinity");
    }

    #[test]
    fn exploration_above_half_is_refused() {
        let message = refusal(WeightsPatch {
            exploration: Some(0.6),
            ..WeightsPatch::default()
        });

        assert_eq!(
            message, "exploration must be between 0.0 and 0.5",
            "exploration"
        );
    }

    #[test]
    fn out_of_network_above_one_is_refused() {
        let message = refusal(WeightsPatch {
            out_of_network: Some(1.1),
            ..WeightsPatch::default()
        });

        assert_eq!(
            message, "out_of_network must be between 0.0 and 1.0",
            "out_of_network"
        );
    }

    #[test]
    fn negative_values_are_refused() {
        let message = refusal(WeightsPatch {
            replies: Some(-0.1),
            ..WeightsPatch::default()
        });

        assert_eq!(message, "replies must be between 0.0 and 3.0", "replies");
    }

    #[test]
    fn every_field_has_its_range_checked() {
        let nan = Some(f64::NAN);
        let empty = WeightsPatch::default();
        let cases = [
            (
                WeightsPatch {
                    social_proof: nan,
                    ..empty
                },
                "social_proof must be between 0.0 and 3.0",
            ),
            (
                WeightsPatch {
                    velocity: nan,
                    ..empty
                },
                "velocity must be between 0.0 and 3.0",
            ),
            (
                WeightsPatch {
                    tag_affinity: nan,
                    ..empty
                },
                "tag_affinity must be between 0.0 and 3.0",
            ),
            (
                WeightsPatch {
                    content: nan,
                    ..empty
                },
                "content must be between 0.0 and 3.0",
            ),
            (
                WeightsPatch {
                    visual: nan,
                    ..empty
                },
                "visual must be between 0.0 and 3.0",
            ),
        ];

        for (patch, expected) in cases {
            assert_eq!(refusal(patch), expected, "NaN is out of range");
        }
    }

    #[test]
    fn the_first_bad_field_is_reported() {
        let message = refusal(WeightsPatch {
            affinity: Some(9.0),
            exploration: Some(9.0),
            ..WeightsPatch::default()
        });

        assert_eq!(
            message, "affinity must be between 0.0 and 3.0",
            "affinity is checked before exploration"
        );
    }

    #[test]
    fn bounds_are_inclusive() {
        let upper = WeightsPatch {
            affinity: Some(3.0),
            social_proof: Some(3.0),
            velocity: Some(3.0),
            tag_affinity: Some(3.0),
            replies: Some(3.0),
            exploration: Some(0.5),
            out_of_network: Some(1.0),
            content: Some(3.0),
            visual: Some(3.0),
        };
        let lower = WeightsPatch {
            affinity: Some(0.0),
            social_proof: Some(0.0),
            velocity: Some(0.0),
            tag_affinity: Some(0.0),
            replies: Some(0.0),
            exploration: Some(0.0),
            out_of_network: Some(0.0),
            content: Some(0.0),
            visual: Some(0.0),
        };

        let highest = apply_patch(Weights::DEFAULT, &upper).expect("upper bounds pass");
        let lowest = apply_patch(Weights::DEFAULT, &lower).expect("lower bounds pass");

        assert_eq!(
            highest,
            Weights {
                affinity: 3.0,
                social_proof: 3.0,
                velocity: 3.0,
                tag_affinity: 3.0,
                replies: 3.0,
                exploration: 0.5,
                out_of_network: 1.0,
                content: 3.0,
                visual: 3.0,
            },
            "every upper bound is accepted"
        );
        assert_eq!(
            lowest,
            Weights {
                affinity: 0.0,
                social_proof: 0.0,
                velocity: 0.0,
                tag_affinity: 0.0,
                replies: 0.0,
                exploration: 0.0,
                out_of_network: 0.0,
                content: 0.0,
                visual: 0.0,
            },
            "zero is accepted everywhere"
        );
    }
}
