//! Tests of queueing: rows, and one send job per destination.

use super::{Rig, edu, event_id, rig, rig_with};
use crate::{
    matrix::federation::sender::{KIND_SEND, MAX_ATTEMPTS},
    models::matrix_destination::{self, Failure},
};

/// The destinations of the live send jobs, sorted.
async fn job_destinations(rig: &Rig) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT args->>'destination' FROM jobs WHERE kind = $1 ORDER BY 1",
    )
    .bind(KIND_SEND)
    .fetch_all(rig.pool())
    .await
    .expect("the jobs")
}

/// A PDU is queued once for each destination, however often it is named.
#[tokio::test]
async fn a_pdu_is_queued_once_for_each_destination() {
    let rig = rig().await;
    let destinations = ["a.test", "b.test", "a.test"].map(str::to_owned);

    rig.sender()
        .queue_pdu(&destinations, &event_id(1))
        .await
        .expect("queued");

    assert_eq!(rig.queued("a.test").await, 1, "one row for a.test");
    assert_eq!(rig.queued("b.test").await, 1, "one row for b.test");
}

/// However much is queued, each destination has one send job.
#[tokio::test]
async fn there_is_one_job_per_destination() {
    let rig = rig().await;
    let sender = rig.sender();
    let both = ["a.test", "b.test"].map(str::to_owned);

    sender
        .queue_pdu(&both, &event_id(1))
        .await
        .expect("a PDU for both");
    sender
        .queue_pdu(&both, &event_id(2))
        .await
        .expect("another PDU for both");
    sender
        .queue_edu("a.test", &edu(1))
        .await
        .expect("an EDU for a.test");
    sender
        .queue_edu("b.test", &edu(2))
        .await
        .expect("an EDU for b.test");

    assert_eq!(
        job_destinations(&rig).await,
        ["a.test", "b.test"],
        "two jobs, one for each destination"
    );
    assert_eq!(rig.queued("a.test").await, 3, "all of a.test's rows");
    assert_eq!(rig.queued("b.test").await, 3, "all of b.test's rows");
}

/// The job is on the Matrix federation queue, with its own attempt budget.
#[tokio::test]
async fn the_job_is_on_the_federation_queue() {
    let rig = rig().await;

    rig.sender()
        .queue_edu("a.test", &edu(1))
        .await
        .expect("queued");

    let (queue, max_attempts, key): (String, i32, Option<String>) =
        sqlx::query_as("SELECT queue, max_attempts, unique_key FROM jobs WHERE kind = $1")
            .bind(KIND_SEND)
            .fetch_one(rig.pool())
            .await
            .expect("the job");
    assert_eq!(queue, "matrix_federation_out", "the queue");
    assert_eq!(max_attempts, MAX_ATTEMPTS, "a large budget");
    assert_eq!(
        key.as_deref(),
        Some("matrix.federation_send:a.test"),
        "keyed by destination"
    );
}

/// Nothing is queued for this server, in any case.
#[tokio::test]
async fn nothing_is_queued_for_the_own_server() {
    let rig = rig().await;
    let own = rig.client.server_name().to_owned();

    rig.sender()
        .queue_pdu(&[own.clone(), own.to_uppercase()], &event_id(1))
        .await
        .expect("a PDU");
    rig.sender().queue_edu(&own, &edu(1)).await.expect("an EDU");

    assert_eq!(rig.queued(&own).await, 0, "no rows");
    assert!(job_destinations(&rig).await.is_empty(), "no jobs");
}

/// Nothing is queued while federation is off.
#[tokio::test]
async fn nothing_is_queued_while_federation_is_off() {
    let rig = rig_with(1, |config| config.federation = false.into()).await;

    rig.sender()
        .queue_pdu(&["a.test".to_owned()], &event_id(1))
        .await
        .expect("a PDU");
    rig.sender()
        .queue_edu("a.test", &edu(1))
        .await
        .expect("an EDU");

    assert_eq!(rig.queued("a.test").await, 0, "no rows");
    assert!(job_destinations(&rig).await.is_empty(), "no jobs");
}

/// A destination that is backing off gets a job due when the window ends; others, one due now.
#[tokio::test]
async fn a_job_waits_for_the_backoff_of_its_destination() {
    let rig = rig().await;
    let failure = Failure {
        at_ms: rig.client.now_ms(),
        retry_interval_ms: 10 * 60 * 1000,
    };
    matrix_destination::record_failure(rig.pool(), "slow.test", failure)
        .await
        .expect("a failure is recorded");

    rig.sender()
        .queue_pdu(
            &["slow.test".to_owned(), "fine.test".to_owned()],
            &event_id(1),
        )
        .await
        .expect("queued");

    let waits: Vec<(String, bool)> = sqlx::query_as(
        "SELECT args->>'destination', run_at > now() + interval '9 minutes'
           FROM jobs WHERE kind = $1 ORDER BY 1",
    )
    .bind(KIND_SEND)
    .fetch_all(rig.pool())
    .await
    .expect("the jobs");
    assert_eq!(
        waits,
        [
            ("fine.test".to_owned(), false),
            ("slow.test".to_owned(), true)
        ],
        "slow.test waits about ten minutes, fine.test does not"
    );
}
