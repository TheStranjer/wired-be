//! The training examples of the learned ranking heads.
//!
//! Each row of `connected_served` is one example: the features the post was
//! ranked on, and what its reader did with it since. A row is used once it is a
//! day old, so the reader had time to act, and until it is 30 days old. Rows of
//! another feature schema are left out.

use sqlx::PgPool;

use super::{
    features::{Features, SCHEMA_VERSION},
    learning::{Example, Targets, engaged},
};
use crate::error::AppResult;

/// The youngest example used: readers get a day to act on what they saw.
const MIN_AGE_HOURS: i32 = 24;
/// The oldest example used (the served log keeps 30 days).
const MAX_AGE_DAYS: i32 = 30;
/// How much more an exploration slot counts.
const EXPLORATION_WEIGHT: f64 = 5.0;
/// The dwell that counts as fully held, in seconds.
const FULL_DWELL_SECONDS: f64 = 60.0;

/// [`load`]: the served rows of one schema in the age window, with what each reader did.
///
/// A deleted reply or boost does not count.
const LOAD_SQL: &str = "SELECT cs.features, cs.score, cs.exploration, cs.dwell_ms,
       (cs.opened_thread OR cs.opened_media OR cs.opened_profile OR cs.opened_link) AS opened,
       EXISTS (SELECT 1 FROM favourites f
                WHERE f.user_id = cs.user_id AND f.status_id = cs.status_id) AS liked,
       EXISTS (SELECT 1 FROM statuses r
                WHERE r.user_id = cs.user_id AND r.in_reply_to_id = cs.status_id
                  AND r.deleted_at IS NULL) AS replied,
       EXISTS (SELECT 1 FROM statuses b
                WHERE b.user_id = cs.user_id AND b.reblog_of_id = cs.status_id
                  AND b.deleted_at IS NULL) AS boosted,
       EXISTS (SELECT 1 FROM connected_show_less l
                WHERE l.viewer_id = cs.user_id AND l.status_id = cs.status_id) AS hid
  FROM connected_served cs
 WHERE cs.schema_version = $1
   AND cs.served_at < now() - make_interval(hours => $2)
   AND cs.served_at > now() - make_interval(days => $3)
 ORDER BY cs.served_at, cs.user_id, cs.status_id";

/// One row of [`LOAD_SQL`], in its column order.
///
/// Features, score, exploration, dwell milliseconds, then whether the post was
/// opened, liked, replied to, boosted and asked for less of.
type ServedRow = (
    Vec<f64>,
    f64,
    bool,
    Option<i32>,
    bool,
    bool,
    bool,
    bool,
    bool,
);

/// How long a post held its reader, on a log scale of 0..=1; an opened post is 1.
fn dwell_of(opened: bool, dwell_ms: Option<i32>) -> f64 {
    if opened {
        return 1.0;
    }
    let seconds = f64::from(dwell_ms.unwrap_or(0)) / 1000.0;
    (seconds.ln_1p() / FULL_DWELL_SECONDS.ln_1p()).clamp(0.0, 1.0)
}

/// The example a served row makes, or `None` when its features have the wrong length.
fn example_of(row: &ServedRow) -> Option<Example> {
    let (features, score, exploration, dwell_ms, opened, liked, replied, boosted, hid) = row;
    let flag = |set: bool| f64::from(u8::from(set));
    Some(Example {
        features: Features::try_from(features.as_slice()).ok()?,
        targets: Targets {
            like: flag(*liked),
            reply: flag(*replied),
            boost: flag(*boosted),
            show_less: flag(*hid),
            dwell: dwell_of(*opened, *dwell_ms),
        },
        weight: if *exploration {
            EXPLORATION_WEIGHT
        } else {
            1.0
        },
        baseline: *score,
    })
}

/// The training examples of the current schema, oldest first.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn load(pool: &PgPool) -> AppResult<Vec<Example>> {
    let rows: Vec<ServedRow> = sqlx::query_as(LOAD_SQL)
        .bind(SCHEMA_VERSION)
        .bind(MIN_AGE_HOURS)
        .bind(MAX_AGE_DAYS)
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().filter_map(example_of).collect())
}

/// How many of `examples` were engaged with.
#[must_use]
pub fn positives(examples: &[Example]) -> usize {
    examples
        .iter()
        .filter(|example| engaged(&example.targets))
        .count()
}

#[cfg(test)]
mod tests;
