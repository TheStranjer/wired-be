//! The `connected.embed_text` job: gives ranked and engaged posts their text vectors.
//!
//! The posts Connected can show (`post_rank_base`) need vectors to be compared
//! with a reader's interests, and the posts local users favourited, boosted or
//! replied to lately make up those interests. Each run takes the newest such
//! posts that lack a vector by the current model.
//!
//! The model costs hundreds of MB of memory, so it is loaded once there is
//! something to embed and dropped when the run ends. It runs on
//! [`QUEUE_CONNECTED`](super::QUEUE_CONNECTED) and yields between chunks under
//! load: the next run continues with what still lacks a vector.

use std::{path::PathBuf, sync::Arc, time::Instant};

use serde_json::Value;
use sqlx::PgPool;
use tracing::debug;
use uuid::Uuid;

use super::{
    AttemptInfo, HandlerFuture, JobErrorExt as _,
    connected_embed_common::{Tally, blocking, record, wanted_posts},
};
use crate::{
    error::AppResult,
    models::status_embedding::{self, EmbeddingKind},
    services::{
        connected::load::should_yield,
        embeddings::{
            fingerprint::fingerprint,
            post_text::compose_texts,
            text::{TEXT_FILES, TextEncoder},
        },
        runtime_config::connected_settings,
    },
    state::AppState,
};

/// The job kind (every 5 minutes).
pub const KIND_EMBED_TEXT: &str = "connected.embed_text";
/// Posts one run embeds at most.
const TARGET_LIMIT: i64 = 256;
/// Texts the model reads at once.
const CHUNK: usize = 32;
/// The step name the load check logs.
const STEP: &str = "embed_text";

/// The posts wanting a vector by the model `$1`, newest first, at most `$2`.
///
/// Deleted posts and posts with nothing to say never get a vector, so they are
/// left out here: otherwise they would hold places in every run for good.
const TARGETS_SQL: &str = concat!(
    wanted_posts!(),
    "
SELECT w.id FROM wanted w
  JOIN statuses p ON p.id = w.id AND p.deleted_at IS NULL
  LEFT JOIN status_embeddings e ON e.status_id = w.id AND e.kind = 'text' AND e.model = $1
 WHERE e.status_id IS NULL
   AND (p.content <> '' OR p.raw_text <> '' OR p.spoiler_text <> ''
        OR EXISTS (SELECT 1 FROM media_attachments m
                    WHERE m.status_id = w.id AND m.description <> '')
        OR EXISTS (SELECT 1 FROM status_cards c WHERE c.status_id = w.id)
        OR EXISTS (SELECT 1 FROM polls q WHERE q.status_id = w.id))
 ORDER BY w.id DESC
 LIMIT $2"
);

/// The registry handler for [`KIND_EMBED_TEXT`].
pub fn handle_embed_text(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        embed_text(&state)
            .await
            .job_retry("connected text embeddings")
    })
}

/// One run: embeds the newest posts that lack a vector by the current model.
///
/// A model that cannot be read, loaded or run is recorded as the run's error
/// and is no failure of the job: only an admin can mend it.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
async fn embed_text(state: &AppState) -> AppResult<()> {
    let Some(dir) = gate(state).await? else {
        return Ok(());
    };
    let started = Instant::now();
    let files = dir.clone();
    let model = match blocking(move || fingerprint(&files, &TEXT_FILES)).await {
        Ok(model) => model,
        Err(error) => {
            let tally = Tally::failed(error);
            return record(state, EmbeddingKind::Text, started, tally).await;
        }
    };
    status_embedding::delete_other_models(&state.db, EmbeddingKind::Text, &model)
        .await
        .map(drop)?;
    let ids = targets(&state.db, &model).await?;
    let texts = compose_texts(&state.db, &ids).await?;
    if texts.is_empty() || should_yield(state, STEP).await {
        return Ok(());
    }
    let tally = encode_chunks(state, dir, &model, &texts).await?;
    record(state, EmbeddingKind::Text, started, tally).await
}

/// The text model's directory, `None` while text embeddings are switched off.
async fn gate(state: &AppState) -> AppResult<Option<PathBuf>> {
    let settings = connected_settings(&state.db).await?;
    let dir = state.config.embeddings.text_model_dir.as_ref();
    let closed = match (settings.mode.is_on(), settings.embeddings.text, dir) {
        (false, _, _) => "the mode is off",
        (true, false, _) => "text_embeddings is false",
        (true, true, None) => "no text model directory is set",
        (true, true, Some(dir)) => return Ok(Some(dir.clone())),
    };
    debug!(reason = closed, "no text embeddings");
    Ok(None)
}

/// The posts of one run, newest first.
async fn targets(pool: &PgPool, model: &str) -> AppResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar::<_, Uuid>(TARGETS_SQL)
        .bind(model)
        .bind(TARGET_LIMIT)
        .fetch_all(pool)
        .await?)
}

/// Loads the model in `dir` and stores the vectors of `texts`, chunk by chunk.
///
/// Stops before a chunk when the server is busy, and at the first chunk the
/// model fails on. The model is dropped on return.
async fn encode_chunks(
    state: &AppState,
    dir: PathBuf,
    model: &str,
    texts: &[(Uuid, String)],
) -> AppResult<Tally> {
    let encoder = match blocking(move || TextEncoder::load(&dir)).await {
        Ok(encoder) => Arc::new(encoder),
        Err(error) => return Ok(Tally::failed(error)),
    };
    let mut tally = Tally::default();
    for chunk in texts.chunks(CHUNK) {
        if should_yield(state, STEP).await {
            break;
        }
        let (ids, inputs): (Vec<Uuid>, Vec<String>) = chunk.iter().cloned().unzip();
        let worker = Arc::clone(&encoder);
        let vectors = match blocking(move || worker.encode(&inputs)).await {
            Ok(vectors) => vectors,
            Err(error) => {
                tally.error = Some(error);
                break;
            }
        };
        let rows: Vec<(Uuid, Vec<f32>)> = ids.into_iter().zip(vectors).collect();
        let written =
            status_embedding::upsert(&state.db, EmbeddingKind::Text, model, &rows).await?;
        tally.add(written);
    }
    Ok(tally)
}

#[cfg(test)]
mod tests;
