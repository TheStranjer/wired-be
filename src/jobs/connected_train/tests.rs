//! Tests of the training job over served rows written in bulk.

use std::time::Duration;

use serde_json::json;

use super::*;
use crate::{
    jobs::{QUEUE_CONNECTED, scheduler::periodic_jobs},
    services::connected::features::SCHEMA_VERSION,
    test_fixtures::local_user,
    test_support::{app_state, broken_state},
};

/// `$2` posts served to `$1` two days ago, every other one liked.
///
/// The first feature is 1 on an even post and -1 on an odd one, the others 0.
/// The even posts up to the number `$4` were favourited. The score is the
/// first feature when `$5` holds and 1 otherwise.
const SERVE_SQL: &str = "WITH posts AS (
    INSERT INTO statuses (id, uri, user_id, visibility, conversation_id, local)
    SELECT md5('post' || n)::uuid, 'train:' || n, $1, 'public', md5('post' || n)::uuid, true
      FROM generate_series(1, $2) AS n
), served AS (
    INSERT INTO connected_served
        (user_id, status_id, served_at, schema_version, features, score, exploration)
    SELECT $1, md5('post' || n)::uuid,
           now() - interval '48 hours' + n * interval '1 millisecond', $3,
           ARRAY[f.x, 0, 0, 0, 0, 0, 0, 0, 0, 0]::double precision[],
           CASE WHEN $5 THEN f.x ELSE 1 END, false
      FROM generate_series(1, $2) AS n,
           LATERAL (SELECT (CASE WHEN n % 2 = 0 THEN 1 ELSE -1 END)::double precision AS x) AS f
)
INSERT INTO favourites (id, user_id, status_id)
SELECT md5('like' || n)::uuid, $1, md5('post' || n)::uuid
  FROM generate_series(1, $2) AS n
 WHERE n % 2 = 0 AND n <= $4";

/// The served history a test writes.
#[derive(Clone, Copy, Debug)]
struct History {
    /// The posts served.
    rows: i32,
    /// The last post number that may have been liked.
    liked_through: i32,
    /// Whether the hand weights' score already tells the liked posts apart.
    score_follows_feature: bool,
}

/// Writes `history` for a new reader.
async fn serve(pool: &PgPool, history: History) {
    let reader = local_user(pool, "alice").await;
    let liked = sqlx::query(SERVE_SQL)
        .bind(reader.id)
        .bind(history.rows)
        .bind(SCHEMA_VERSION)
        .bind(history.liked_through)
        .bind(history.score_follows_feature)
        .execute(pool)
        .await
        .expect("the history writes")
        .rows_affected();
    let expected = history.rows.min(history.liked_through).div_euclid(2);
    assert_eq!(i32::try_from(liked), Ok(expected), "the likes");
}

/// Stores `mode` as the Connected mode.
async fn set_mode(pool: &PgPool, mode: &str) {
    sqlx::query(
        "INSERT INTO config_entries (group_name, key, value)
         VALUES (':wired', ':connected', $1)",
    )
    .bind(json!({ "mode": mode }))
    .execute(pool)
    .await
    .map(drop)
    .expect("the settings store");
}

/// Runs the job once.
async fn run(pool: &PgPool) {
    run_training(&app_state(pool)).await.expect("the job runs");
}

/// The attempts stored, and how many of them hold heads.
async fn attempts(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as("SELECT count(*), count(heads) FROM connected_models")
        .fetch_one(pool)
        .await
        .expect("the attempts count")
}

/// The newest attempt.
async fn newest(pool: &PgPool) -> TrainingRecord {
    connected_model::latest(pool)
        .await
        .expect("the attempt reads")
        .expect("an attempt")
}

/// Asserts that the one attempt on `pool` holds no model.
async fn assert_untrained(pool: &PgPool, examples: i32, positives: i32) {
    assert_eq!(attempts(pool).await, (1, 0), "one record, no heads");
    let record = newest(pool).await;
    assert_eq!(
        (record.examples, record.positives),
        (examples, positives),
        "the counts"
    );
    assert_eq!(
        (record.auc_model, record.auc_baseline),
        (None, None),
        "not evaluated"
    );
    assert!(!record.activated, "not activated");
    let active = connected_model::active(pool).await.expect("read");
    assert_eq!(active, None, "no model");
}

/// Too few rows leave a record without a model.
#[tokio::test]
async fn too_little_data_records_an_attempt_without_a_model() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    serve(
        &pool,
        History {
            rows: 10,
            liked_through: 10,
            score_follows_feature: false,
        },
    )
    .await;

    run(&pool).await;

    assert_untrained(&pool, 10, 5).await;
}

/// Enough rows with one engaged example too few are not trained on.
#[tokio::test]
async fn too_few_positives_are_not_trained_on() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    serve(
        &pool,
        History {
            rows: 2000,
            liked_through: 98,
            score_follows_feature: false,
        },
    )
    .await;

    run(&pool).await;

    assert_untrained(&pool, 2000, 49).await;
}

/// Data whose newest fifth holds no engaged post cannot be evaluated.
#[tokio::test]
async fn an_unevaluable_history_records_no_model() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    serve(
        &pool,
        History {
            rows: 2000,
            liked_through: 100,
            score_follows_feature: false,
        },
    )
    .await;

    run(&pool).await;

    assert_untrained(&pool, 2000, 50).await;
}

/// A signal the hand weights miss activates the model.
#[tokio::test]
async fn a_learnable_signal_activates_a_model() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    serve(
        &pool,
        History {
            rows: 2500,
            liked_through: 2500,
            score_follows_feature: false,
        },
    )
    .await;

    run(&pool).await;

    assert_eq!(attempts(&pool).await, (1, 1), "one record with heads");
    let (heads, record) = connected_model::active(&pool)
        .await
        .expect("read")
        .expect("an activated model");
    assert!(record.activated, "activated");
    assert_eq!((record.examples, record.positives), (2500, 1250));
    assert!(
        record.auc_model.is_some_and(|auc| auc > 0.99),
        "the model separates: {record:?}"
    );
    assert!(
        record.auc_baseline.is_some_and(|auc| auc < 0.51),
        "the constant score does not: {record:?}"
    );
    assert!(
        heads.like.weights.first().is_some_and(|w| *w > 0.0),
        "liking follows the first feature: {heads:?}"
    );
}

/// Hand weights that already separate the posts keep the model inactive.
#[tokio::test]
async fn a_model_no_better_than_the_hand_weights_stays_inactive() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    serve(
        &pool,
        History {
            rows: 2500,
            liked_through: 2500,
            score_follows_feature: true,
        },
    )
    .await;

    run(&pool).await;

    assert_eq!(attempts(&pool).await, (1, 1), "the heads are kept");
    let record = newest(&pool).await;
    assert!(!record.activated, "no gain: {record:?}");
    assert!(
        record.auc_baseline.is_some_and(|auc| auc > 0.99),
        "the score separates: {record:?}"
    );
    let active = connected_model::active(&pool).await.expect("read");
    assert_eq!(active, None, "no model");
}

/// Only a gain above a hundredth of AUC counts.
#[test]
fn only_a_clear_gain_beats_the_hand_weights() {
    for (model, baseline, expected) in [
        (0.72, 0.70, true),
        (0.705, 0.70, false),
        (0.70, 0.70, false),
        (0.60, 0.70, false),
    ] {
        assert_eq!(
            beats_hand_weights(Evaluation { model, baseline }),
            expected,
            "{model} against {baseline}"
        );
    }
}

/// While the mode is off no attempt is made.
#[tokio::test]
async fn nothing_runs_while_the_mode_is_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    set_mode(&pool, "off").await;

    run(&pool).await;

    assert_eq!(attempts(&pool).await, (0, 0), "nothing stored");
}

/// The handler succeeds with nothing to learn and retries a lost database.
#[tokio::test]
async fn the_handler_reports_its_outcome() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 3,
    };

    let ran = handle_train(app_state(&pool), attempt, json!({})).await;
    assert_eq!(ran, Ok(()), "an empty log is a success");

    let failed = handle_train(broken_state().await, attempt, json!({})).await;
    assert!(matches!(failed, Err(JobError::Retry(_))), "{failed:?}");
}

/// The job is registered and scheduled daily on the Connected queue.
#[test]
fn the_job_is_registered_and_scheduled() {
    let job = periodic_jobs()
        .into_iter()
        .find(|job| job.kind == KIND_TRAIN)
        .expect("the job is periodic");

    assert_eq!(job.queue, QUEUE_CONNECTED, "the low-priority lane");
    assert_eq!(job.every, Duration::from_hours(24), "every day");
    assert!(
        crate::job_registry(&crate::config::Config::for_tests())
            .get(KIND_TRAIN)
            .is_some(),
        "a handler is registered"
    );
}
