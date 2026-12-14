//! The `connected.train` job: trains the learned Connected ranking.
//!
//! Each run trains on the served posts of learning readers and compares the
//! result with the hand weights on the newest of them. Every attempt is stored
//! in `connected_models`; a model is activated only when there was enough data
//! and it beats the hand weights clearly. Whether an activated model ranks is
//! the admin's `learned_ranking` switch, which training does not wait for, so
//! the numbers can be watched first.
//!
//! It runs on [`QUEUE_CONNECTED`](super::QUEUE_CONNECTED).

use std::time::Instant;

use chrono::Utc;
use serde_json::Value;
use sqlx::PgPool;
use tokio::task::spawn_blocking;
use tracing::info;

use super::{AttemptInfo, HandlerFuture, JobError, JobErrorExt as _};
use crate::{
    error::AppResult,
    models::connected_model::{self, TrainingRecord},
    services::{
        connected::{
            dataset,
            learning::{DEFAULT_TRAIN, Evaluation, Heads, train_and_evaluate},
        },
        runtime_config::connected_settings,
    },
    state::AppState,
};

/// The job kind (daily).
pub const KIND_TRAIN: &str = "connected.train";
/// Examples training needs at least.
const MIN_EXAMPLES: usize = 2000;
/// Engaged examples training needs at least.
const MIN_POSITIVES: usize = 50;
/// How much the model's AUC must exceed the hand weights' to be activated.
const MIN_AUC_GAIN: f64 = 0.01;
/// How much a predicted reply counts in the combined score.
const REPLIES_WEIGHT: f64 = 1.0;
/// What a failed run is called.
const WHAT: &str = "connected training";

/// The registry handler for [`KIND_TRAIN`].
pub fn handle_train(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move { run_training(&state).await })
}

/// One run: trains, judges and stores one attempt.
///
/// Does nothing while the mode is off.
///
/// # Errors
///
/// [`JobError::Retry`] on a database failure or a panic of the trainer.
async fn run_training(state: &AppState) -> Result<(), JobError> {
    let settings = connected_settings(&state.db).await.job_retry(WHAT)?;
    if !settings.mode.is_on() {
        return Ok(());
    }
    let started = Instant::now();
    let examples = dataset::load(&state.db).await.job_retry(WHAT)?;
    let count = examples.len();
    let positives = dataset::positives(&examples);
    let trained = if count < MIN_EXAMPLES || positives < MIN_POSITIVES {
        None
    } else {
        spawn_blocking(move || train_and_evaluate(&examples, &DEFAULT_TRAIN, REPLIES_WEIGHT))
            .await
            .job_retry(WHAT)?
    };
    let evaluation = trained.map(|(_, evaluation)| evaluation);
    let record = TrainingRecord {
        trained_at: Utc::now(),
        examples: i32::try_from(count).unwrap_or(i32::MAX),
        positives: i32::try_from(positives).unwrap_or(i32::MAX),
        auc_model: evaluation.map(|scored| scored.model),
        auc_baseline: evaluation.map(|scored| scored.baseline),
        activated: evaluation.is_some_and(beats_hand_weights),
    };
    let heads = trained.map(|(heads, _)| heads);
    store(&state.db, &record, heads.as_ref())
        .await
        .job_retry(WHAT)?;
    report(&record, started);
    Ok(())
}

/// Whether the model is clearly better than the hand weights.
fn beats_hand_weights(evaluation: Evaluation) -> bool {
    evaluation.model > evaluation.baseline + MIN_AUC_GAIN
}

/// Stores one attempt and drops the ones too old to keep.
async fn store(pool: &PgPool, record: &TrainingRecord, heads: Option<&Heads>) -> AppResult<()> {
    let _id = connected_model::insert(pool, record, heads).await?;
    let _pruned = connected_model::prune(pool).await?;
    Ok(())
}

/// Logs what a run found.
fn report(record: &TrainingRecord, started: Instant) {
    info!(
        examples = record.examples,
        positives = record.positives,
        auc_model = record.auc_model,
        auc_baseline = record.auc_baseline,
        activated = record.activated,
        millis = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        "connected training"
    );
}

#[cfg(test)]
mod tests;
