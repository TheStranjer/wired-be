//! Tests of the image embedding job over the tiny random model.

use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use axum::{Router, routing::get};
use bytes::Bytes;
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    jobs::{
        JobError, QUEUE_CONNECTED,
        scheduler::periodic_jobs,
        test_support::{make_busy, store_connected_settings},
    },
    models::{
        embedding_run::{self, EmbeddingRun},
        media_attachment::{self, NewMediaAttachment},
        status::{self, NewStatus, Status},
        user::User,
    },
    services::embeddings::test_support::{png, tiny_vision_config, write_tiny_image_model},
    test_fixtures::local_user,
    test_server::{bind, origin, refused, spawn},
    test_support::{app_state_with, broken_state},
    uploads::media_key,
};

/// The attempt the handler is told about.
const ATTEMPT: AttemptInfo = AttemptInfo {
    attempts: 1,
    max_attempts: 3,
};

/// A database with image embeddings on, a tiny model, storage and an author.
struct Rig {
    /// The database.
    pool: PgPool,
    /// The state under test.
    state: AppState,
    /// The model's directory.
    model: TempDir,
    /// The upload storage, kept alive for the state.
    _uploads: TempDir,
    /// The local account that posts.
    author: User,
}

/// Test state over `pool` with these model and upload directories.
fn state_with(pool: &PgPool, model: Option<&Path>, uploads: &Path) -> AppState {
    AppState {
        http_client: HttpClient::new_for_tests("Wired (https://test.example)"),
        ..app_state_with(pool, |config| {
            config.embeddings.image_model_dir = model.map(Path::to_path_buf);
            config.uploads_dir = uploads.to_path_buf();
        })
    }
}

/// Builds the [`Rig`] over `pool`.
async fn rig(pool: &PgPool) -> Rig {
    let model = tempfile::tempdir().expect("tempdir");
    write_tiny_image_model(model.path());
    let uploads = tempfile::tempdir().expect("tempdir");
    store_connected_settings(pool, json!({"mode": "passive", "image_embeddings": true})).await;
    Rig {
        pool: pool.clone(),
        state: state_with(pool, Some(model.path()), uploads.path()),
        model,
        _uploads: uploads,
        author: local_user(pool, "alice").await,
    }
}

/// Loads the tiny vision tower.
fn load_tiny(dir: &Path) -> Result<ImageEncoder, EmbedError> {
    ImageEncoder::load_with(dir, &tiny_vision_config())
}

/// Loads the tiny tower with a head count its vectors cannot be split into.
fn load_three_headed(dir: &Path) -> Result<ImageEncoder, EmbedError> {
    let mut shape = tiny_vision_config();
    shape.num_attention_heads = 3;
    ImageEncoder::load_with(dir, &shape)
}

/// A plain red picture.
fn red() -> Vec<u8> {
    png(40, 30, |_, _| [255, 0, 0])
}

/// A black and white checkerboard.
fn checkered() -> Vec<u8> {
    png(
        40,
        30,
        |x, y| {
            if (x ^ y) & 8 == 0 { [0; 3] } else { [255; 3] }
        },
    )
}

/// A new public post by the rig's author.
async fn post(rig: &Rig) -> Status {
    status::insert(
        &rig.pool,
        TEST_BASE_URL,
        &NewStatus::local(&rig.author, "a post"),
    )
    .await
    .expect("the fixture status inserts")
}

/// Stores the attachment row.
async fn attach(rig: &Rig, attachment: NewMediaAttachment) {
    media_attachment::insert(&rig.pool, &attachment)
        .await
        .map(drop)
        .expect("the attachment inserts");
}

/// A local file of `content_type` under `key`, at `position` of the post.
fn local(status_id: Uuid, position: i32, content_type: &str, key: &str) -> NewMediaAttachment {
    NewMediaAttachment {
        status_id: Some(status_id),
        position,
        storage_key: Some(key.to_owned()),
        url: format!("{TEST_BASE_URL}/media/{key}"),
        content_type: content_type.to_owned(),
        ..NewMediaAttachment::default()
    }
}

/// A remote file of `content_type` at `url` on the post.
fn remote(
    status_id: Uuid,
    content_type: &str,
    url: String,
    preview_url: Option<String>,
) -> NewMediaAttachment {
    NewMediaAttachment {
        status_id: Some(status_id),
        remote_url: Some(url.clone()),
        url,
        preview_url,
        content_type: content_type.to_owned(),
        ..NewMediaAttachment::default()
    }
}

/// Uploads `bytes` and attaches them to the post as an image at `position`.
async fn upload(rig: &Rig, status_id: Uuid, position: i32, bytes: Vec<u8>) -> String {
    let key = media_key(status_id, None, "image/png");
    rig.state
        .uploader
        .put(&key, Bytes::from(bytes), "image/png")
        .await
        .expect("the upload stores");
    attach(rig, local(status_id, position, "image/png", &key)).await;
    key
}

/// Runs the job's work once over the tiny model.
async fn run(state: &AppState) {
    embed_images(state, load_tiny).await.expect("the job runs");
}

/// The posts with an image vector, oldest id first.
async fn embedded(pool: &PgPool) -> Vec<Uuid> {
    sqlx::query_scalar(
        "SELECT status_id FROM status_embeddings WHERE kind = 'image' ORDER BY status_id",
    )
    .fetch_all(pool)
    .await
    .expect("the vectors read")
}

/// `ids`, oldest first.
fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort_unstable();
    ids
}

/// The last image run.
async fn last_run(pool: &PgPool) -> Option<EmbeddingRun> {
    embedding_run::get(pool, "image")
        .await
        .expect("the run reads")
}

/// The stored vector count and error of the last image run.
async fn outcome(pool: &PgPool) -> (i32, Option<String>) {
    let run = last_run(pool).await.expect("a run is recorded");
    (run.embedded, run.error)
}

/// A peer serving `/picture.png` and an oversized `/huge.png`, all else a 404.
///
/// Answers its origin and how often the picture was asked for.
async fn mock_pictures() -> (String, Arc<AtomicUsize>) {
    let listener = bind().await;
    let base = origin(&listener);
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let app = Router::new()
        .route(
            "/picture.png",
            get(move || {
                let _before = counted.fetch_add(1, Ordering::SeqCst);
                async { red() }
            }),
        )
        .route(
            "/huge.png",
            get(|| async { vec![0_u8; MAX_IMAGE_BYTES + 1] }),
        );
    let _server = spawn(listener, app);
    (base, hits)
}

/// A local picture becomes one vector by the current model, and the run is recorded.
#[tokio::test]
async fn a_ranked_post_with_a_local_image_gets_an_image_vector() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let status = post(&rig).await;
    let _key = upload(&rig, status.id, 0, red()).await;

    run(&rig.state).await;

    let model = fingerprint(rig.model.path(), &IMAGE_FILES).expect("readable files");
    let rows: Vec<(Uuid, String, i32)> = sqlx::query_as(
        "SELECT status_id, model, cardinality(vector) FROM status_embeddings
          WHERE kind = 'image'",
    )
    .fetch_all(&rig.pool)
    .await
    .expect("the vectors read");
    assert_eq!(rows, [(status.id, model, 8)], "one vector");
    assert_eq!(outcome(&rig.pool).await, (1, None), "a clean run of one");
}

/// Audio is passed over, and of two pictures the earlier one counts.
#[tokio::test]
async fn the_first_visual_attachment_is_used() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let status = post(&rig).await;
    let _later = upload(&rig, status.id, 2, checkered()).await;
    attach(&rig, local(status.id, 0, "audio/mpeg", "nobody/song.mp3")).await;
    let _first = upload(&rig, status.id, 1, red()).await;

    run(&rig.state).await;

    let model = fingerprint(rig.model.path(), &IMAGE_FILES).expect("readable files");
    let stored =
        status_embedding::for_statuses(&rig.pool, EmbeddingKind::Image, &model, &[status.id])
            .await
            .expect("the vectors read");
    let expected = load_tiny(rig.model.path())
        .and_then(|encoder| encoder.encode(&[red()]))
        .expect("the model runs")
        .pop()
        .flatten();
    assert_eq!(stored.get(&status.id), expected.as_ref(), "the red picture");
}

/// Remote previews, else remote images, are fetched; what fails is left for later.
#[tokio::test]
async fn a_remote_posts_preview_is_fetched() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let (base, hits) = mock_pictures().await;
    let dead = refused();
    let picture = format!("{base}/picture.png");
    let gone = format!("{base}/missing.png");
    let shown = post(&rig).await;
    let previewed = remote(shown.id, "image/png", gone.clone(), Some(picture.clone()));
    attach(&rig, previewed).await;
    let clip = post(&rig).await;
    let video = remote(clip.id, "video/mp4", gone.clone(), Some(picture.clone()));
    attach(&rig, video).await;
    let plain = post(&rig).await;
    attach(&rig, remote(plain.id, "image/png", picture.clone(), None)).await;
    let failing = [
        (picture.clone(), Some(gone)),
        (format!("{base}/huge.png"), None),
        (format!("{}/picture.png", dead.origin()), None),
    ];
    for (url, preview) in failing {
        let status = post(&rig).await;
        attach(&rig, remote(status.id, "image/png", url, preview)).await;
    }

    run(&rig.state).await;

    assert_eq!(
        embedded(&rig.pool).await,
        sorted(vec![shown.id, clip.id, plain.id]),
        "what could be fetched"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 3, "once for each of those");
    assert_eq!(outcome(&rig.pool).await, (3, None), "no error for the rest");
}

/// With every permit held nothing is fetched, and what was read is embedded.
#[tokio::test]
async fn no_permit_no_fetches() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let (base, hits) = mock_pictures().await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(post(&rig).await.id);
    }
    let ids = sorted(ids);
    let [oldest, middle, newest] = ids[..] else {
        panic!("three posts");
    };
    let _old = upload(&rig, oldest, 0, red()).await;
    let url = format!("{base}/picture.png");
    attach(&rig, remote(middle, "image/png", url, None)).await;
    let _new = upload(&rig, newest, 0, red()).await;
    let _held = Arc::clone(&rig.state.background_fetches)
        .try_acquire_many_owned(2)
        .expect("both permits are free");

    run(&rig.state).await;

    assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing was fetched");
    assert_eq!(embedded(&rig.pool).await, [newest], "what came before");
    assert_eq!(outcome(&rig.pool).await, (1, None), "a clean end");
}

/// Nothing is embedded or recorded unless every switch is on.
#[tokio::test]
async fn nothing_runs_while_switched_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let status = post(&rig).await;
    let _key = upload(&rig, status.id, 0, red()).await;
    let uploads = rig.state.config.uploads_dir.clone();
    let model = Some(rig.model.path());
    let cases = [
        (json!({"mode": "passive", "image_embeddings": false}), model),
        (json!({"mode": "off", "image_embeddings": true}), model),
        (json!({"mode": "passive", "image_embeddings": true}), None),
    ];

    for (settings, dir) in cases {
        sqlx::query("DELETE FROM config_entries")
            .execute(&rig.pool)
            .await
            .map(drop)
            .expect("the settings clear");
        store_connected_settings(&rig.pool, settings.clone()).await;

        run(&state_with(&rig.pool, dir, &uploads)).await;

        assert!(embedded(&rig.pool).await.is_empty(), "none: {settings}");
        assert_eq!(last_run(&rig.pool).await, None, "no run row: {settings}");
    }
}

/// An empty model directory is the run's error, not the job's failure.
#[tokio::test]
async fn missing_model_files_are_recorded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let empty = tempfile::tempdir().expect("tempdir");
    let state = state_with(&rig.pool, Some(empty.path()), empty.path());

    let ran = handle_embed_images(state, ATTEMPT, json!({})).await;

    assert_eq!(ran, Ok(()), "a retry would not help");
    let (stored, error) = outcome(&rig.pool).await;
    assert_eq!(stored, 0, "nothing stored");
    assert!(error.is_some(), "the reason is kept");
}

/// Weights that do not fit the real model are recorded by the registered handler.
#[tokio::test]
async fn a_model_that_does_not_load_is_recorded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let status = post(&rig).await;
    let _key = upload(&rig, status.id, 0, red()).await;

    let ran = handle_embed_images(rig.state.clone(), ATTEMPT, json!({})).await;

    assert_eq!(ran, Ok(()), "a retry would not help");
    assert!(embedded(&rig.pool).await.is_empty(), "no vectors");
    let (stored, error) = outcome(&rig.pool).await;
    assert_eq!(stored, 0, "nothing stored");
    assert!(error.is_some(), "the reason is kept");
}

/// A model that loads but cannot run is recorded.
#[tokio::test]
async fn a_model_that_does_not_run_is_recorded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let status = post(&rig).await;
    let _key = upload(&rig, status.id, 0, red()).await;

    embed_images(&rig.state, load_three_headed)
        .await
        .expect("the job runs");

    assert!(embedded(&rig.pool).await.is_empty(), "no vectors");
    let (stored, error) = outcome(&rig.pool).await;
    assert_eq!(stored, 0, "nothing stored");
    assert!(error.is_some(), "the reason is kept");
}

/// Bytes that are no picture, and files that are gone, are skipped.
#[tokio::test]
async fn undecodable_bytes_are_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let good = post(&rig).await;
    let _picture = upload(&rig, good.id, 0, red()).await;
    let broken = post(&rig).await;
    let _junk = upload(&rig, broken.id, 0, b"not an image".to_vec()).await;
    let lost = post(&rig).await;
    attach(&rig, local(lost.id, 0, "image/png", "nobody/lost.png")).await;

    run(&rig.state).await;

    assert_eq!(embedded(&rig.pool).await, [good.id], "only the picture");
    assert_eq!(outcome(&rig.pool).await, (1, None), "no error");
}

/// Another model's vector is replaced, and an embedded post is left alone.
#[tokio::test]
async fn a_post_is_embedded_once_per_model() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let status = post(&rig).await;
    let _key = upload(&rig, status.id, 0, red()).await;
    let old = status_embedding::upsert(
        &rig.pool,
        EmbeddingKind::Image,
        "old",
        &[(status.id, vec![1.0])],
    )
    .await
    .expect("the old vector stores");
    assert_eq!(old, 1, "one old row");

    run(&rig.state).await;
    let first = last_run(&rig.pool).await;
    run(&rig.state).await;

    let models: Vec<String> = sqlx::query_scalar("SELECT model FROM status_embeddings")
        .fetch_all(&rig.pool)
        .await
        .expect("the models read");
    let model = fingerprint(rig.model.path(), &IMAGE_FILES).expect("readable files");
    assert_eq!(models, [model], "only the new model's row");
    assert_eq!(outcome(&rig.pool).await, (1, None), "embedded once");
    assert_eq!(
        last_run(&rig.pool).await,
        first,
        "the first run still stands"
    );
}

/// More posts than one chunk holds are all embedded in one run.
#[tokio::test]
async fn many_posts_are_embedded_in_chunks() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let first = post(&rig).await;
    let key = upload(&rig, first.id, 0, red()).await;
    for _ in 0..CHUNK {
        let status = post(&rig).await;
        attach(&rig, local(status.id, 0, "image/png", &key)).await;
    }

    run(&rig.state).await;

    assert_eq!(embedded(&rig.pool).await.len(), CHUNK + 1, "every post");
    assert_eq!(
        outcome(&rig.pool).await,
        (17, None),
        "counted across chunks"
    );
}

/// A busy server is left alone, before the load and between chunks.
#[tokio::test]
async fn a_busy_server_embeds_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let status = post(&rig).await;
    let _key = upload(&rig, status.id, 0, red()).await;
    make_busy(&rig.pool).await;

    run(&rig.state).await;
    let picked = targets(&rig.pool, "model").await.expect("the targets read");
    let dir = rig.model.path().to_path_buf();
    let tally = encode_chunks(&rig.state, dir, load_tiny, "model", &picked)
        .await
        .expect("the chunks run");

    assert_eq!(picked.len(), 1, "there was work");
    assert_eq!(tally, Tally::default(), "no chunk is encoded");
    assert!(embedded(&rig.pool).await.is_empty(), "no vectors");
    assert_eq!(last_run(&rig.pool).await, None, "no run row");
}

/// Posts that can never give a picture, and deleted ones, take no place in a run.
#[tokio::test]
async fn posts_without_a_picture_are_not_targeted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let rig = rig(db.pool()).await;
    let url = "https://remote.example/media/file".to_owned();
    let _bare = post(&rig).await;
    let song = post(&rig).await;
    attach(&rig, local(song.id, 0, "audio/mpeg", "nobody/song.mp3")).await;
    let own_clip = post(&rig).await;
    attach(&rig, local(own_clip.id, 0, "video/mp4", "nobody/clip.mp4")).await;
    let blind_clip = post(&rig).await;
    attach(&rig, remote(blind_clip.id, "video/mp4", url.clone(), None)).await;
    let deleted = post(&rig).await;
    attach(&rig, remote(deleted.id, "image/png", url.clone(), None)).await;
    let tombstone = status::soft_delete(&rig.pool, deleted.id)
        .await
        .expect("the delete runs");
    assert!(tombstone.is_some(), "the post was live");
    let seen_clip = post(&rig).await;
    let preview = Some(url.clone());
    attach(&rig, remote(seen_clip.id, "video/mp4", url, preview)).await;

    let picked: Vec<Uuid> = targets(&rig.pool, "model")
        .await
        .expect("the targets read")
        .into_iter()
        .map(|target| target.status_id)
        .collect();

    assert_eq!(picked, [seen_clip.id], "only the one with a thumbnail");
}

/// Which URL or key each kind of attachment is read from.
#[test]
fn the_image_source_follows_the_kind_of_attachment() {
    let cases = [
        (Some("k"), Some("p"), "image/png", Source::Stored("k")),
        (Some("k"), None, "image/png", Source::Stored("k")),
        (Some("k"), Some("p"), "video/mp4", Source::Nowhere),
        (None, Some("p"), "image/png", Source::Remote("p")),
        (None, None, "image/png", Source::Remote("u")),
        (None, Some("p"), "video/mp4", Source::Remote("p")),
        (None, None, "video/mp4", Source::Nowhere),
    ];

    for (key, preview, content_type, expected) in cases {
        let target = Target {
            status_id: Uuid::nil(),
            storage_key: key.map(str::to_owned),
            preview_url: preview.map(str::to_owned),
            url: "u".to_owned(),
            content_type: content_type.to_owned(),
        };
        assert_eq!(image_source(&target), expected, "{target:?}");
    }
}

/// A database failure is the job's, so it is retried.
#[tokio::test]
async fn a_database_failure_retries_the_job() {
    let ran = handle_embed_images(broken_state().await, ATTEMPT, json!({})).await;

    assert!(matches!(ran, Err(JobError::Retry(_))), "{ran:?}");
}

/// The job is registered and scheduled every ten minutes on the Connected queue.
#[test]
fn the_job_is_registered_and_scheduled() {
    let job = periodic_jobs()
        .into_iter()
        .find(|job| job.kind == KIND_EMBED_IMAGES)
        .expect("the job is periodic");

    assert_eq!(job.queue, QUEUE_CONNECTED, "the low-priority lane");
    assert_eq!(job.every, Duration::from_secs(600), "every ten minutes");
    assert!(
        crate::job_registry(&crate::config::Config::for_tests())
            .get(KIND_EMBED_IMAGES)
            .is_some(),
        "a handler is registered"
    );
}
