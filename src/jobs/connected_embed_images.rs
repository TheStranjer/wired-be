//! The `connected.embed_images` job: gives ranked and engaged posts their image vectors.
//!
//! The posts are the text job's ([`connected_embed_text`](super::connected_embed_text)):
//! the ones Connected can show and the ones local users favourited, boosted or
//! replied to lately. A post gets one vector, of its first picture or video in
//! `position` order; a video (or gifv) is judged by its thumbnail, and audio is
//! passed over. Each run takes the newest such posts that lack a vector by the
//! current model.
//!
//! A local file is read from upload storage. A remote one is fetched, its
//! preview when it has one, under a background permit: with none free the run
//! embeds what it already has. A post whose picture cannot be had is tried
//! again by a later run.
//!
//! The model costs hundreds of MB of memory, so it is loaded once there is a
//! picture to embed and dropped when the run ends. It runs on
//! [`QUEUE_CONNECTED`](super::QUEUE_CONNECTED) and yields between chunks under
//! load.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use serde_json::Value;
use sqlx::{FromRow, PgPool};
use tracing::debug;
use uuid::Uuid;

use super::{
    AttemptInfo, HandlerFuture, JobErrorExt as _,
    connected_embed_common::{Tally, blocking, record, wanted_posts},
};
use crate::{
    error::AppResult,
    http_client::HttpClient,
    models::status_embedding::{self, EmbeddingKind},
    services::{
        connected::{fetch::try_permit, load::should_yield},
        embeddings::{
            error::EmbedError,
            fingerprint::fingerprint,
            image::{IMAGE_FILES, ImageEncoder, ImageVectors},
        },
        runtime_config::connected_settings,
    },
    state::AppState,
};

/// The job kind (every 10 minutes).
pub const KIND_EMBED_IMAGES: &str = "connected.embed_images";
/// Posts one run embeds at most.
const TARGET_LIMIT: i64 = 128;
/// Images the model reads at once.
const CHUNK: usize = 16;
/// The largest remote image fetched.
const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
/// The step name the load check logs.
const STEP: &str = "embed_images";

/// The first visual attachment of posts wanting a vector by the model `$1`.
///
/// Newest post first, at most `$2`. Deleted posts are left out, and so are
/// videos without a thumbnail that can be had (a local one has no stored
/// thumbnail key): they never get a vector, so they would hold places in every
/// run for good.
const TARGETS_SQL: &str = concat!(
    wanted_posts!(),
    ",
first_visual AS (
    SELECT DISTINCT ON (m.status_id)
           m.status_id, m.storage_key, m.preview_url, m.url, m.content_type
      FROM media_attachments m
      JOIN wanted w ON w.id = m.status_id
     WHERE m.content_type LIKE 'image/%' OR m.content_type LIKE 'video/%'
     ORDER BY m.status_id, m.position, m.id
)
SELECT v.status_id, v.storage_key, v.preview_url, v.url, v.content_type
  FROM first_visual v
  JOIN statuses p ON p.id = v.status_id AND p.deleted_at IS NULL
  LEFT JOIN status_embeddings e
    ON e.status_id = v.status_id AND e.kind = 'image' AND e.model = $1
 WHERE e.status_id IS NULL
   AND (v.content_type NOT LIKE 'video/%'
        OR (v.storage_key IS NULL AND v.preview_url IS NOT NULL))
 ORDER BY v.status_id DESC
 LIMIT $2"
);

/// How the model is loaded from its directory.
type Loader = fn(&Path) -> Result<ImageEncoder, EmbedError>;

/// The attachment one post is embedded by.
#[derive(Debug, FromRow)]
struct Target {
    /// The post.
    status_id: Uuid,
    /// The upload storage key of a local file.
    storage_key: Option<String>,
    /// The thumbnail URL.
    preview_url: Option<String>,
    /// The URL of the file itself.
    url: String,
    /// The file's media type.
    content_type: String,
}

/// Where the image bytes of a [`Target`] come from.
#[derive(Debug, PartialEq, Eq)]
enum Source<'a> {
    /// The upload storage, under this key.
    Stored(&'a str),
    /// A fetch of this URL.
    Remote(&'a str),
    /// There is no picture to read.
    Nowhere,
}

/// What reading one picture came to.
#[derive(Debug)]
enum Fetched {
    /// Its bytes.
    Image(Vec<u8>),
    /// It cannot be had now.
    Skipped,
    /// Every background permit is taken.
    Busy,
}

/// The pictures of one chunk that could be read.
#[derive(Debug, Default)]
struct Batch {
    /// The posts, in the order of `images`.
    ids: Vec<Uuid>,
    /// Their picture bytes.
    images: Vec<Vec<u8>>,
    /// Whether a fetch found no free permit, so the run takes no more.
    busy: bool,
}

/// The image model, loaded when the first picture needs it.
#[derive(Debug)]
struct LazyEncoder {
    /// The model's directory.
    dir: PathBuf,
    /// How the model is loaded.
    load: Loader,
    /// The model, once loaded.
    loaded: Option<Arc<ImageEncoder>>,
}

impl LazyEncoder {
    /// The vectors of `images`, computed off the async runtime.
    async fn encode(&mut self, images: Vec<Vec<u8>>) -> Result<ImageVectors, String> {
        let encoder = if let Some(encoder) = self.loaded.take() {
            encoder
        } else {
            let (dir, load) = (self.dir.clone(), self.load);
            Arc::new(blocking(move || load(&dir)).await?)
        };
        self.loaded = Some(Arc::clone(&encoder));
        blocking(move || encoder.encode(&images)).await
    }
}

/// The registry handler for [`KIND_EMBED_IMAGES`].
pub fn handle_embed_images(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        embed_images(&state, ImageEncoder::load)
            .await
            .job_retry("connected image embeddings")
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
async fn embed_images(state: &AppState, load: Loader) -> AppResult<()> {
    let Some(dir) = gate(state).await? else {
        return Ok(());
    };
    let started = Instant::now();
    let files = dir.clone();
    let model = match blocking(move || fingerprint(&files, &IMAGE_FILES)).await {
        Ok(model) => model,
        Err(error) => {
            let tally = Tally::failed(error);
            return record(state, EmbeddingKind::Image, started, tally).await;
        }
    };
    status_embedding::delete_other_models(&state.db, EmbeddingKind::Image, &model)
        .await
        .map(drop)?;
    let targets = targets(&state.db, &model).await?;
    if targets.is_empty() || should_yield(state, STEP).await {
        return Ok(());
    }
    let tally = encode_chunks(state, dir, load, &model, &targets).await?;
    record(state, EmbeddingKind::Image, started, tally).await
}

/// The image model's directory, `None` while image embeddings are switched off.
async fn gate(state: &AppState) -> AppResult<Option<PathBuf>> {
    let settings = connected_settings(&state.db).await?;
    let dir = state.config.embeddings.image_model_dir.as_ref();
    let closed = match (settings.mode.is_on(), settings.image_embeddings, dir) {
        (false, _, _) => "the mode is off",
        (true, false, _) => "image_embeddings is false",
        (true, true, None) => "no image model directory is set",
        (true, true, Some(dir)) => return Ok(Some(dir.clone())),
    };
    debug!(reason = closed, "no image embeddings");
    Ok(None)
}

/// The posts of one run, newest first.
async fn targets(pool: &PgPool, model: &str) -> AppResult<Vec<Target>> {
    Ok(sqlx::query_as::<_, Target>(TARGETS_SQL)
        .bind(model)
        .bind(TARGET_LIMIT)
        .fetch_all(pool)
        .await?)
}

/// Where the picture of `target` is read from.
///
/// An image is its stored file, or remotely its preview, else itself. A video
/// is only ever its remote preview: a local one has no stored thumbnail key.
fn image_source(target: &Target) -> Source<'_> {
    let video = target.content_type.starts_with("video/");
    match (&target.storage_key, &target.preview_url) {
        (None, Some(preview)) => Source::Remote(preview),
        _ if video => Source::Nowhere,
        (Some(key), _) => Source::Stored(key),
        (None, None) => Source::Remote(&target.url),
    }
}

/// Reads the picture of `target`.
async fn image_bytes(state: &AppState, target: &Target) -> Fetched {
    match image_source(target) {
        Source::Stored(key) => stored_bytes(state, key).await,
        Source::Remote(url) => remote_bytes(state, url).await,
        Source::Nowhere => Fetched::Skipped,
    }
}

/// Reads the uploaded file at `key`.
async fn stored_bytes(state: &AppState, key: &str) -> Fetched {
    match state.uploader.read(key).await {
        Ok(bytes) => Fetched::Image(bytes.to_vec()),
        Err(err) => {
            debug!(error = %err, key, "an upload to embed cannot be read");
            Fetched::Skipped
        }
    }
}

/// Fetches `url` under a background permit, at most [`MAX_IMAGE_BYTES`] of it.
async fn remote_bytes(state: &AppState, url: &str) -> Fetched {
    let Some(_permit) = try_permit(state) else {
        return Fetched::Busy;
    };
    match download(&state.http_client, url).await {
        Ok(bytes) => Fetched::Image(bytes),
        Err(reason) => {
            debug!(reason, url, "an image to embed cannot be fetched");
            Fetched::Skipped
        }
    }
}

/// The body of a successful `GET` of `url`, or why there is none.
async fn download(client: &HttpClient, url: &str) -> Result<Vec<u8>, String> {
    let response = client
        .get_limited(url, &[], MAX_IMAGE_BYTES)
        .await
        .map_err(|err| err.to_string())?;
    if !(200..=299).contains(&response.status) {
        return Err(format!("status {}", response.status));
    }
    Ok(response.body.to_vec())
}

/// Reads the pictures of `targets`, stopping when no background permit is free.
async fn collect(state: &AppState, targets: &[Target]) -> Batch {
    let mut batch = Batch::default();
    for target in targets {
        match image_bytes(state, target).await {
            Fetched::Image(bytes) => {
                batch.ids.push(target.status_id);
                batch.images.push(bytes);
            }
            Fetched::Skipped => {}
            Fetched::Busy => {
                batch.busy = true;
                break;
            }
        }
    }
    batch
}

/// Stores the vectors of `targets`, chunk by chunk.
///
/// Stops before a chunk when the server is busy, after one that found no free
/// permit, and at the first chunk the model fails on. The model is dropped on
/// return.
async fn encode_chunks(
    state: &AppState,
    dir: PathBuf,
    load: Loader,
    model: &str,
    targets: &[Target],
) -> AppResult<Tally> {
    let mut encoder = LazyEncoder {
        dir,
        load,
        loaded: None,
    };
    let mut tally = Tally::default();
    for chunk in targets.chunks(CHUNK) {
        if should_yield(state, STEP).await {
            break;
        }
        let batch = collect(state, chunk).await;
        let busy = batch.busy;
        match embed_batch(&state.db, &mut encoder, model, batch).await? {
            Ok(written) => tally.add(written),
            Err(error) => tally.error = Some(error),
        }
        if busy || tally.error.is_some() {
            break;
        }
    }
    Ok(tally)
}

/// Stores the vectors of the pictures of `batch` that decode.
///
/// Answers how many were stored, or why the model failed. An empty batch loads
/// and runs nothing.
async fn embed_batch(
    pool: &PgPool,
    encoder: &mut LazyEncoder,
    model: &str,
    batch: Batch,
) -> AppResult<Result<u64, String>> {
    if batch.images.is_empty() {
        return Ok(Ok(0));
    }
    let vectors = match encoder.encode(batch.images).await {
        Ok(vectors) => vectors,
        Err(error) => return Ok(Err(error)),
    };
    let rows: Vec<(Uuid, Vec<f32>)> = batch
        .ids
        .into_iter()
        .zip(vectors)
        .filter_map(|(id, vector)| Some((id, vector?)))
        .collect();
    let written = status_embedding::upsert(pool, EmbeddingKind::Image, model, &rows).await?;
    Ok(Ok(written))
}

#[cfg(test)]
mod tests;
