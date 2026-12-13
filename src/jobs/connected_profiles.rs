//! The `connected.profiles` job: builds each local reader's interest profile.
//!
//! Content similarity compares a candidate's vector with what the reader
//! likes. Rather than averaging dozens of vectors for every page, each run
//! stores one vector per reader and kind: the weighted mean of the vectors of
//! the posts they favourited, boosted or replied to lately. A reader with too
//! little history is seeded from recent posts under the hashtags they follow.
//! A reader who opted out of Connected gets no profile.
//!
//! It runs on [`QUEUE_CONNECTED`](super::QUEUE_CONNECTED) and yields between
//! readers under load.

use std::time::Instant;

use serde_json::Value;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use super::{AttemptInfo, HandlerFuture, JobErrorExt as _};
use crate::{
    error::AppResult,
    models::{
        interest_profile::{self, InterestProfile},
        status_embedding::EmbeddingKind,
    },
    services::{
        connected::load::should_yield, embeddings::vector::weighted_mean,
        runtime_config::connected_settings,
    },
    state::AppState,
};

/// The job kind (hourly).
pub const KIND_PROFILES: &str = "connected.profiles";
/// Posts a profile needs at least.
const MIN_SAMPLES: usize = 5;
/// How many days of engagement count.
const WINDOW_DAYS: i32 = 30;
/// The weight of a post the reader replied to.
const REPLY: f32 = 3.0;
/// The weight of a post the reader boosted.
const BOOST: f32 = 2.0;
/// The weight of a post the reader favourited.
const LIKE: f32 = 1.0;
/// The weight of a post under a hashtag the reader follows.
const TAG_SEED: f32 = 0.5;
/// Engaged posts one profile reads at most, the newest first.
const MAX_SAMPLES: i64 = 300;
/// Followed-hashtag posts one profile is seeded with at most.
const SEED_LIMIT: i64 = 50;
/// How many days old a seeding post may be.
const SEED_DAYS: i32 = 7;
/// Readers listed at once.
const READER_BATCH: i64 = 100;
/// The step name the load check logs.
const STEP: &str = "profiles";

/// The model of the newest vector of the kind `$1`.
const LATEST_MODEL_SQL: &str = "SELECT model FROM status_embeddings
     WHERE kind = $1 GROUP BY model ORDER BY max(created_at) DESC LIMIT 1";

/// The local readers after the id `$1` who have not opted out, at most `$2`.
const READERS_SQL: &str = "SELECT u.id FROM users u
  LEFT JOIN connected_preferences p ON p.user_id = u.id
 WHERE u.local AND u.is_active AND u.deleted_at IS NULL
   AND p.consent IS DISTINCT FROM 'off' AND u.id > $1
 ORDER BY u.id
 LIMIT $2";

/// The posts the reader `$1` engaged with that have a `$2` vector by the model `$3`.
///
/// `$4`, `$5` and `$6` weigh a favourite, a boost and a reply; a post engaged
/// with twice keeps the highest. `$7` is the window in days, `$8` the limit.
const ENGAGED_SQL: &str = "SELECT e.status_id, e.vector, max(w.weight) AS weight
  FROM (
    SELECT status_id, $4::real AS weight, inserted_at FROM favourites
     WHERE user_id = $1 AND inserted_at > now() - make_interval(days => $7)
    UNION ALL
    SELECT reblog_of_id, $5::real, inserted_at FROM statuses
     WHERE user_id = $1 AND reblog_of_id IS NOT NULL AND deleted_at IS NULL
       AND inserted_at > now() - make_interval(days => $7)
    UNION ALL
    SELECT in_reply_to_id, $6::real, inserted_at FROM statuses
     WHERE user_id = $1 AND in_reply_to_id IS NOT NULL AND deleted_at IS NULL
       AND inserted_at > now() - make_interval(days => $7)
  ) w
  JOIN status_embeddings e ON e.status_id = w.status_id AND e.kind = $2 AND e.model = $3
 GROUP BY e.status_id, e.kind
 ORDER BY max(w.inserted_at) DESC
 LIMIT $8";

/// The vectors of recent posts under the hashtags the reader `$1` follows.
///
/// `$2` and `$3` name the kind and model, `$4` the age in days and `$5` the
/// limit; the posts in `$6` are already counted. Only posts any local reader
/// may see seed a profile.
const SEEDS_SQL: &str = "SELECT e.vector
  FROM statuses s
  JOIN status_embeddings e ON e.status_id = s.id AND e.kind = $2 AND e.model = $3
 WHERE s.inserted_at > now() - make_interval(days => $4)
   AND s.deleted_at IS NULL
   AND s.visibility IN ('public', 'unlisted', 'local')
   AND s.id <> ALL($6)
   AND s.id IN (SELECT t.status_id FROM hashtag_follows f
                  JOIN status_hashtags t ON t.hashtag_id = f.hashtag_id
                 WHERE f.user_id = $1)
 ORDER BY s.id DESC
 LIMIT $5";

/// Drops the profiles of readers who opted out.
const DELETE_OPTED_OUT_SQL: &str = "DELETE FROM viewer_interest_profiles v
 USING connected_preferences c
 WHERE c.user_id = v.user_id AND c.consent = 'off'";

/// Drops the profiles of the kind `$1` made by a model other than `$2`.
const DELETE_STALE_SQL: &str =
    "DELETE FROM viewer_interest_profiles WHERE kind = $1 AND model <> $2";

/// One post's vector and the weight it enters a profile with.
type Sample = (Vec<f32>, f32);

/// The vectors a run averages: one kind, made by one model.
#[derive(Debug)]
struct Source {
    /// The kind of vector.
    kind: EmbeddingKind,
    /// The model that made the newest one.
    model: String,
}

/// The registry handler for [`KIND_PROFILES`].
pub fn handle_profiles(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        build_profiles(&state)
            .await
            .job_retry("connected interest profiles")
    })
}

/// One run: rebuilds the profiles of every kind, then drops the opted-out ones.
///
/// Does nothing while the mode is off.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
async fn build_profiles(state: &AppState) -> AppResult<()> {
    if !connected_settings(&state.db).await?.mode.is_on() {
        return Ok(());
    }
    for kind in [EmbeddingKind::Text, EmbeddingKind::Image] {
        build_kind(state, kind).await?;
    }
    sqlx::query(DELETE_OPTED_OUT_SQL)
        .execute(&state.db)
        .await
        .map(drop)?;
    Ok(())
}

/// Rebuilds the profiles of `kind` from its current model, if it has one.
async fn build_kind(state: &AppState, kind: EmbeddingKind) -> AppResult<()> {
    let started = Instant::now();
    let latest = sqlx::query_scalar::<_, String>(LATEST_MODEL_SQL)
        .bind(kind.name())
        .fetch_optional(&state.db)
        .await?;
    let Some(model) = latest else {
        return Ok(());
    };
    let source = Source { kind, model };
    let profiles = build_readers(state, &source).await?;
    sqlx::query(DELETE_STALE_SQL)
        .bind(kind.name())
        .bind(&source.model)
        .execute(&state.db)
        .await
        .map(drop)?;
    info!(
        kind = kind.name(),
        profiles,
        millis = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        "interest profiles"
    );
    Ok(())
}

/// Builds reader after reader until none is left or the server is busy.
///
/// Answers the number of profiles stored.
async fn build_readers(state: &AppState, source: &Source) -> AppResult<u64> {
    let mut built = 0_u64;
    let mut after = Uuid::nil();
    loop {
        let readers = sqlx::query_scalar::<_, Uuid>(READERS_SQL)
            .bind(after)
            .bind(READER_BATCH)
            .fetch_all(&state.db)
            .await?;
        let Some(&last) = readers.last() else {
            return Ok(built);
        };
        after = last;
        for reader in readers {
            if should_yield(state, STEP).await {
                return Ok(built);
            }
            let stored = build_reader(&state.db, reader, source).await?;
            built = built.saturating_add(u64::from(stored));
        }
    }
}

/// Rebuilds one reader's profile, or drops it when their history is too thin.
///
/// Answers whether a profile was stored.
async fn build_reader(pool: &PgPool, reader: Uuid, source: &Source) -> AppResult<bool> {
    let samples = samples_of(pool, reader, source).await?;
    let Some(vector) = mean_of(&samples) else {
        interest_profile::delete(pool, reader, source.kind).await?;
        return Ok(false);
    };
    let profile = InterestProfile {
        user_id: reader,
        kind: source.kind,
        model: &source.model,
        vector: &vector,
        samples: i32::try_from(samples.len()).unwrap_or(i32::MAX),
    };
    interest_profile::upsert(pool, &profile).await?;
    Ok(true)
}

/// The profile vector of `samples`, `None` when there are too few or no direction.
fn mean_of(samples: &[Sample]) -> Option<Vec<f32>> {
    if samples.len() < MIN_SAMPLES {
        return None;
    }
    let weighted: Vec<(&[f32], f32)> = samples
        .iter()
        .map(|(vector, weight)| (vector.as_slice(), *weight))
        .collect();
    weighted_mean(&weighted)
}

/// The reader's weighted vectors: engaged posts, topped up from followed hashtags.
async fn samples_of(pool: &PgPool, reader: Uuid, source: &Source) -> AppResult<Vec<Sample>> {
    let engaged = sqlx::query_as::<_, (Uuid, Vec<f32>, f32)>(ENGAGED_SQL)
        .bind(reader)
        .bind(source.kind.name())
        .bind(&source.model)
        .bind(LIKE)
        .bind(BOOST)
        .bind(REPLY)
        .bind(WINDOW_DAYS)
        .bind(MAX_SAMPLES)
        .fetch_all(pool)
        .await?;
    let (counted, mut samples): (Vec<Uuid>, Vec<Sample>) = engaged
        .into_iter()
        .map(|(id, vector, weight)| (id, (vector, weight)))
        .unzip();
    if samples.len() < MIN_SAMPLES {
        let seeds = sqlx::query_scalar::<_, Vec<f32>>(SEEDS_SQL)
            .bind(reader)
            .bind(source.kind.name())
            .bind(&source.model)
            .bind(SEED_DAYS)
            .bind(SEED_LIMIT)
            .bind(&counted)
            .fetch_all(pool)
            .await?;
        samples.extend(seeds.into_iter().map(|vector| (vector, TAG_SEED)));
    }
    Ok(samples)
}

#[cfg(test)]
mod tests;
