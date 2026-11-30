//! Tests of the `matrix.federation_send` job handler.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use super::edu;
use crate::{
    jobs::{AttemptInfo, JobError},
    matrix::{
        federation::sender::{MAX_ATTEMPTS, handle_send},
        state_handle::MatrixState,
    },
    models::matrix_federation_outbox as outbox,
    state::AppState,
    test_support::{app_state, app_state_with},
};

/// The attempt info of a first try.
const ATTEMPT: AttemptInfo = AttemptInfo {
    attempts: 1,
    max_attempts: MAX_ATTEMPTS,
};

/// `state` with the Matrix components loaded.
async fn with_matrix(pool: &PgPool, state: AppState) -> AppState {
    let matrix = MatrixState::load(pool, &state.config.matrix, &state.http_client)
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..state
    }
}

/// Runs the handler for `args` over `state`.
async fn run(state: &AppState, args: Value) -> Result<(), JobError> {
    handle_send(state.clone(), ATTEMPT, args).await
}

/// A job for a destination with nothing queued is done.
#[tokio::test]
async fn an_empty_queue_completes_the_job() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = with_matrix(db.pool(), app_state(db.pool())).await;

    let result = run(&state, json!({"destination": "a.test"})).await;

    assert_eq!(result, Ok(()), "nothing to send");
}

/// Arguments that are not a destination are discarded, never retried.
#[tokio::test]
async fn unusable_arguments_are_discarded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = with_matrix(db.pool(), app_state(db.pool())).await;

    let result = run(&state, json!({"to": 1})).await;

    assert!(
        matches!(result, Err(JobError::Discard(_))),
        "got {result:?}"
    );
}

/// Without the Matrix state there is nothing to send with: the job is discarded.
#[tokio::test]
async fn without_matrix_the_job_is_discarded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let result = run(&state, json!({"destination": "a.test"})).await;

    assert!(
        matches!(result, Err(JobError::Discard(_))),
        "got {result:?}"
    );
}

/// While federation is off the job is discarded and the rows stay queued.
#[tokio::test]
async fn a_disabled_federation_discards_the_job_and_keeps_the_rows() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = with_matrix(
        db.pool(),
        app_state_with(db.pool(), |config| config.matrix.federation = false.into()),
    )
    .await;
    outbox::insert_edu(db.pool(), "a.test", &edu(1))
        .await
        .expect("a row");

    let result = run(&state, json!({"destination": "a.test"})).await;

    assert!(
        matches!(result, Err(JobError::Discard(_))),
        "got {result:?}"
    );
    assert_eq!(
        outbox::count(db.pool(), "a.test").await.expect("count"),
        1,
        "the row waits"
    );
}
