//! Tests of the text embedding job over the tiny random model.

use std::{fs, path::Path, time::Duration};

use serde_json::json;
use sqlx::PgPool;
use tempfile::TempDir;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    jobs::{JobError, QUEUE_CONNECTED, QUEUE_DEFAULT, scheduler::periodic_jobs},
    models::{
        job::{NewJob, enqueue},
        status::{self, NewStatus, Status},
        user::User,
    },
    services::embeddings::test_support::write_tiny_text_model,
    test_fixtures::local_user,
    test_support::{app_state_with, broken_state},
};

mod selection;

/// A tokenizer whose unknown-word token is missing, so an unknown word cannot be encoded.
const NO_UNKNOWN_TOKENIZER: &str = r#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,
"pre_tokenizer":{"type":"WhitespaceSplit"},"post_processor":null,"decoder":null,
"model":{"type":"WordLevel","vocab":{"[PAD]":1,"passage:":2,"hello":3},"unk_token":"[UNK]"}}"#;

/// The attempt the handler is told about.
const ATTEMPT: AttemptInfo = AttemptInfo {
    attempts: 1,
    max_attempts: 3,
};

/// A directory holding the tiny model.
fn model_dir() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    write_tiny_text_model(dir.path());
    dir
}

/// Test state whose text model directory is `dir`.
fn state_with(pool: &PgPool, dir: Option<&Path>) -> AppState {
    app_state_with(pool, |config| {
        config.embeddings.text_model_dir = dir.map(Path::to_path_buf);
    })
}

/// Stores `value` as the `:connected` entry.
async fn store_settings(pool: &PgPool, value: Value) {
    sqlx::query(
        "INSERT INTO config_entries (group_name, key, value)
         VALUES (':wired', ':connected', $1)",
    )
    .bind(value)
    .execute(pool)
    .await
    .map(drop)
    .expect("the settings store");
}

/// Switches text embeddings on.
async fn enable(pool: &PgPool) {
    store_settings(pool, json!({"mode": "passive", "text_embeddings": true})).await;
}

/// Stores `new_status`.
async fn stored(pool: &PgPool, new_status: &NewStatus) -> Status {
    status::insert(pool, TEST_BASE_URL, new_status)
        .await
        .expect("the fixture status inserts")
}

/// A public post of `text` by the local account `author`.
async fn post(pool: &PgPool, author: &User, text: &str) -> Status {
    stored(pool, &NewStatus::local(author, text)).await
}

/// Runs the job's work once.
async fn run(state: &AppState) {
    embed_text(state).await.expect("the job runs");
}

/// The stored text vectors as (status, model, length), oldest id first.
async fn vectors(pool: &PgPool) -> Vec<(Uuid, String, i32)> {
    sqlx::query_as(
        "SELECT status_id, model, cardinality(vector) FROM status_embeddings
          WHERE kind = 'text' ORDER BY status_id",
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

/// The last text run.
async fn last_run(pool: &PgPool) -> Option<EmbeddingRun> {
    embedding_run::get(pool, "text")
        .await
        .expect("the run reads")
}

/// The stored vector count and error of the last text run.
async fn outcome(pool: &PgPool) -> (i32, Option<String>) {
    let run = last_run(pool).await.expect("a run is recorded");
    (run.embedded, run.error)
}

/// Queues a hundred due jobs on another queue, which makes Connected work yield.
async fn make_busy(pool: &PgPool) {
    for _ in 0..100 {
        let queued = enqueue(
            pool,
            NewJob {
                queue: QUEUE_DEFAULT,
                kind: "test",
                args: json!({}),
                run_at: None,
                max_attempts: None,
                unique_key: None,
            },
        )
        .await
        .expect("the job inserts");
        assert!(queued.is_some(), "every job is new");
    }
}

/// Every ranked post gets a vector by the current model, and the run is recorded.
#[tokio::test]
async fn ranked_posts_get_text_vectors() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let first = post(&pool, &alice, "hello world").await;
    let second = post(&pool, &alice, "cats dogs").await;
    enable(&pool).await;
    let dir = model_dir();

    run(&state_with(&pool, Some(dir.path()))).await;

    let model = fingerprint(dir.path(), &TEXT_FILES).expect("readable files");
    let expected: Vec<(Uuid, String, i32)> = sorted(vec![first.id, second.id])
        .into_iter()
        .map(|id| (id, model.clone(), 8))
        .collect();
    assert_eq!(vectors(&pool).await, expected, "one vector per post");
    assert_eq!(outcome(&pool).await, (2, None), "a clean run of two");
}

/// Nothing is embedded or recorded unless every switch is on.
#[tokio::test]
async fn nothing_runs_while_switched_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let _post: Status = post(&pool, &alice, "hello").await;
    let dir = model_dir();
    let cases = [
        (
            json!({"mode": "passive", "text_embeddings": false}),
            Some(dir.path()),
        ),
        (
            json!({"mode": "off", "text_embeddings": true}),
            Some(dir.path()),
        ),
        (json!({"mode": "passive", "text_embeddings": true}), None),
    ];

    for (settings, model) in cases {
        sqlx::query("DELETE FROM config_entries")
            .execute(&pool)
            .await
            .map(drop)
            .expect("the settings clear");
        store_settings(&pool, settings.clone()).await;

        run(&state_with(&pool, model)).await;

        assert!(vectors(&pool).await.is_empty(), "no vectors: {settings}");
        assert_eq!(last_run(&pool).await, None, "no run row: {settings}");
    }
}

/// An empty model directory is the run's error, not the job's failure.
#[tokio::test]
async fn missing_model_files_are_recorded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let _post: Status = post(&pool, &alice, "hello").await;
    enable(&pool).await;
    let dir = tempfile::tempdir().expect("tempdir");

    let ran = handle_embed_text(state_with(&pool, Some(dir.path())), ATTEMPT, json!({})).await;

    assert_eq!(ran, Ok(()), "a retry would not help");
    assert!(vectors(&pool).await.is_empty(), "no vectors");
    let (embedded, error) = outcome(&pool).await;
    assert_eq!(embedded, 0, "nothing stored");
    assert!(error.is_some(), "the reason is kept");
}

/// A model that cannot be loaded, or cannot encode, is recorded.
#[tokio::test]
async fn a_model_that_fails_is_recorded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let _post: Status = post(&pool, &alice, "zebra").await;
    enable(&pool).await;

    for tokenizer in ["{}", NO_UNKNOWN_TOKENIZER] {
        let dir = model_dir();
        fs::write(dir.path().join("tokenizer.json"), tokenizer).expect("tokenizer");

        run(&state_with(&pool, Some(dir.path()))).await;

        assert!(vectors(&pool).await.is_empty(), "no vectors: {tokenizer}");
        let (embedded, error) = outcome(&pool).await;
        assert_eq!(embedded, 0, "nothing stored: {tokenizer}");
        assert!(
            error.is_some_and(|message| message.contains("tokenizer")),
            "the tokenizer is named: {tokenizer}"
        );
    }
}

/// A vector by another model is dropped and the post embedded again.
#[tokio::test]
async fn old_model_rows_are_replaced() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let status = post(&pool, &alice, "hello").await;
    let old =
        status_embedding::upsert(&pool, EmbeddingKind::Text, "old", &[(status.id, vec![1.0])])
            .await
            .expect("the old vector stores");
    assert_eq!(old, 1, "one old row");
    enable(&pool).await;
    let dir = model_dir();

    run(&state_with(&pool, Some(dir.path()))).await;

    let model = fingerprint(dir.path(), &TEXT_FILES).expect("readable files");
    assert_eq!(
        vectors(&pool).await,
        [(status.id, model, 8)],
        "the new model's vector"
    );
}

/// A second run finds nothing to do and records nothing.
#[tokio::test]
async fn already_embedded_posts_are_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let _post: Status = post(&pool, &alice, "hello").await;
    enable(&pool).await;
    let dir = model_dir();
    let state = state_with(&pool, Some(dir.path()));
    run(&state).await;
    let first = last_run(&pool).await;

    run(&state).await;

    assert_eq!(vectors(&pool).await.len(), 1, "one vector");
    assert_eq!(last_run(&pool).await, first, "the first run still stands");
}

/// More posts than one chunk holds are all embedded in one run.
#[tokio::test]
async fn many_posts_are_embedded_in_chunks() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    for _ in 0..=CHUNK {
        let _post: Status = post(&pool, &alice, "hello").await;
    }
    enable(&pool).await;
    let dir = model_dir();

    run(&state_with(&pool, Some(dir.path()))).await;

    assert_eq!(vectors(&pool).await.len(), CHUNK + 1, "every post");
    assert_eq!(outcome(&pool).await, (33, None), "counted across chunks");
}

/// A busy server is left alone, before the load and between chunks.
#[tokio::test]
async fn a_busy_server_embeds_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let status = post(&pool, &alice, "hello").await;
    enable(&pool).await;
    make_busy(&pool).await;
    let dir = model_dir();
    let state = state_with(&pool, Some(dir.path()));

    run(&state).await;
    let texts = [(status.id, "hello".to_owned())];
    let tally = encode_chunks(&state, dir.path().to_path_buf(), "model", &texts)
        .await
        .expect("the chunks run");

    assert_eq!(tally, Tally::default(), "no chunk is encoded");
    assert!(vectors(&pool).await.is_empty(), "no vectors");
    assert_eq!(last_run(&pool).await, None, "no run row");
}

/// A panic off the runtime comes back as an error text.
#[tokio::test]
async fn a_panicking_model_run_is_an_error() {
    let done = blocking(|| -> Result<(), EmbedError> { panic!("the model blew up") }).await;

    assert!(done.is_err(), "the panic does not spread");
}

/// A database failure is the job's, so it is retried.
#[tokio::test]
async fn a_database_failure_retries_the_job() {
    let ran = handle_embed_text(broken_state().await, ATTEMPT, json!({})).await;

    assert!(matches!(ran, Err(JobError::Retry(_))), "{ran:?}");
}

/// The job is registered and scheduled every five minutes on the Connected queue.
#[test]
fn the_job_is_registered_and_scheduled() {
    let job = periodic_jobs()
        .into_iter()
        .find(|job| job.kind == KIND_EMBED_TEXT)
        .expect("the job is periodic");

    assert_eq!(job.queue, QUEUE_CONNECTED, "the low-priority lane");
    assert_eq!(job.every, Duration::from_secs(300), "every five minutes");
    assert!(
        crate::job_registry(&crate::config::Config::for_tests())
            .get(KIND_EMBED_TEXT)
            .is_some(),
        "a handler is registered"
    );
}
