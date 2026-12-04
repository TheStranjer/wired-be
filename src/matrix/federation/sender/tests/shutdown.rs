//! Tests of a shutdown that cuts the retries of a send short.
//!
//! The client pauses an hour between attempts, so a test that waited out a
//! pause would hit its timeout: each one ends only because the shutdown
//! signal fires.

use std::{slice::from_ref, sync::Arc, time::Duration};

use serde_json::json;
use sqlx::PgPool;
use tokio::{sync::mpsc, time::timeout};

use super::{
    Gate, Mock, Rig,
    catch_up::{ev, join, set_extremities, store_event},
    edu, event_id, rig, store_events,
};
use crate::{
    jobs::{JobError, QUEUE_MATRIX_FEDERATION_OUT},
    matrix::federation::sender::{KIND_SEND, Outcome},
    models::{job, matrix_destination, matrix_destination_room as rooms},
    util::shutdown::Shutdown,
};

/// A pause between attempts that no test waits out.
const NEVER: Duration = Duration::from_hours(1);
/// The failsafe bound on anything a test awaits.
const BOUND: Duration = Duration::from_secs(20);

/// A rig whose destination answers every request 503 and whose client stops at `shutdown`.
///
/// The client pauses [`NEVER`] between its attempts. The receiver is told of
/// each request the destination gets, as it arrives.
async fn down_rig(shutdown: &Shutdown) -> (Rig, mpsc::UnboundedReceiver<String>) {
    let (tx, arrivals) = mpsc::unbounded_channel();
    let gate = Arc::new(Gate::new(tx));
    gate.release.add_permits(1_000);
    let mut rig = rig().await;
    rig.mock = Mock::start(Some(gate)).await;
    rig.mock.fail_with(503);
    rig.client = rig
        .client
        .with_send_retry_delays(&[NEVER; 5])
        .with_shutdown(shutdown.clone());
    (rig, arrivals)
}

/// Sends `destination`'s queue, firing `shutdown` once the first attempt has reached it.
async fn send_until_shutdown(
    rig: &Rig,
    arrivals: &mut mpsc::UnboundedReceiver<String>,
    shutdown: &Shutdown,
    destination: &str,
) -> Outcome {
    let sender = rig.sender();
    let driver = async {
        let _first = timeout(BOUND, arrivals.recv())
            .await
            .expect("the first attempt arrives in time")
            .expect("the gate stays open");
        shutdown.trigger();
    };
    let (outcome, ()) = timeout(BOUND, async {
        tokio::join!(sender.send_queued(destination), driver)
    })
    .await
    .expect("the send stops without waiting out its retries");
    outcome.expect("runs")
}

/// The `(destination, state, due within a minute)` of each send job.
async fn send_jobs(pool: &PgPool) -> Vec<(String, String, bool)> {
    sqlx::query_as(
        "SELECT args->>'destination', state, run_at < now() + interval '1 minute'
           FROM jobs WHERE kind = $1 ORDER BY 1",
    )
    .bind(KIND_SEND)
    .fetch_all(pool)
    .await
    .expect("the jobs")
}

/// A shutdown during the pause after a failure ends the send at once, recording nothing.
#[tokio::test]
async fn a_shutdown_between_attempts_interrupts_the_send() {
    let shutdown = Shutdown::default();
    let (rig, mut arrivals) = down_rig(&shutdown).await;
    let destination = rig.mock.destination.clone();
    store_events(rig.pool(), 1).await;
    rig.sender()
        .queue_pdu(from_ref(&destination), &event_id(1))
        .await
        .expect("a PDU");
    rig.sender()
        .queue_edu(&destination, &edu(1))
        .await
        .expect("an EDU");

    let outcome = send_until_shutdown(&rig, &mut arrivals, &shutdown, &destination).await;

    assert_eq!(outcome, Outcome::Interrupted, "the shutdown ended the run");
    assert_eq!(
        rig.mock.received().len(),
        1,
        "no attempt follows the shutdown"
    );
    assert_eq!(
        matrix_destination::get(rig.pool(), &destination)
            .await
            .expect("health"),
        None,
        "no failure is recorded"
    );
    assert_eq!(
        rig.client.backoff_remaining(&destination).await,
        None,
        "the destination is not backing off"
    );
    assert_eq!(
        rig.queued(&destination).await,
        2,
        "the PDU and the EDU are kept"
    );
}

/// The interrupted job is due again at once, and a restart sends without a back-off window.
#[tokio::test]
async fn an_interrupted_job_is_due_at_once_and_resumed_at_startup() {
    let shutdown = Shutdown::default();
    let (rig, mut arrivals) = down_rig(&shutdown).await;
    let destination = rig.mock.destination.clone();
    rig.sender()
        .queue_edu(&destination, &edu(1))
        .await
        .expect("an EDU");
    let claimed = job::claim_next(rig.pool(), &[QUEUE_MATRIX_FEDERATION_OUT])
        .await
        .expect("claims")
        .expect("the send job is due");

    let outcome = send_until_shutdown(&rig, &mut arrivals, &shutdown, &destination).await;
    let Err(JobError::RetryAfter(delay, detail)) = outcome.into_job_result(&destination) else {
        panic!("an interrupted run is retried after a delay");
    };
    let recorded = job::fail(
        rig.pool(),
        claimed.id,
        claimed.attempts,
        &detail,
        Some(delay),
    )
    .await
    .expect("the outcome is recorded");

    assert!(recorded, "the claim still held the job");
    assert_eq!(
        send_jobs(rig.pool()).await,
        [(destination.clone(), "retryable".to_owned(), true)],
        "the job is due at once"
    );

    let resumed = rig.sender().resume().await.expect("resumes");

    assert_eq!(resumed, 1, "the destination still holds a row");
    assert_eq!(
        send_jobs(rig.pool()).await,
        [(destination.clone(), "retryable".to_owned(), true)],
        "the same job, due now rather than at the end of a back-off"
    );
    assert_eq!(rig.queued(&destination).await, 1, "the EDU waits for it");
}

/// An interrupted run tells the job queue to run the job again at once.
#[test]
fn an_interrupted_run_is_retried_at_once() {
    let result = Outcome::Interrupted.into_job_result("a.test");

    assert!(
        matches!(
            &result,
            Err(JobError::RetryAfter(delay, detail))
                if delay.is_zero() && detail.contains("interrupted by shutdown")
        ),
        "got {result:?}"
    );
}

/// Once shutdown has begun an attempt is still made and may succeed, but a failure is not retried.
#[tokio::test]
async fn after_shutdown_one_attempt_is_made_and_not_retried() {
    let shutdown = Shutdown::default();
    shutdown.trigger();
    let (rig, _arrivals) = down_rig(&shutdown).await;
    let destination = rig.mock.destination.clone();
    rig.sender()
        .queue_edu(&destination, &edu(1))
        .await
        .expect("an EDU");

    let failed = timeout(BOUND, rig.sender().send_queued(&destination))
        .await
        .expect("no pause is waited out")
        .expect("runs");

    assert_eq!(failed, Outcome::Interrupted, "the failure is not retried");
    assert_eq!(rig.mock.received().len(), 1, "one attempt was made");
    assert_eq!(
        rig.client.backoff_remaining(&destination).await,
        None,
        "the destination is not backing off"
    );
    assert_eq!(rig.queued(&destination).await, 1, "the EDU is kept");

    rig.mock.succeed_with(json!({"pdus": {}}));
    let sent = timeout(BOUND, rig.sender().send_queued(&destination))
        .await
        .expect("the send ends")
        .expect("runs");

    assert_eq!(sent, Outcome::Drained, "an attempt that works still counts");
    assert_eq!(rig.queued(&destination).await, 0, "the EDU was delivered");
}

/// A catch-up transaction is interrupted the same way, leaving the destination in catch-up mode.
#[tokio::test]
async fn a_shutdown_interrupts_a_catch_up_transaction() {
    let shutdown = Shutdown::default();
    let (rig, mut arrivals) = down_rig(&shutdown).await;
    let pool = rig.pool();
    let destination = rig.mock.destination.clone();
    let me = format!("@me:{}", rig.client.server_name());
    join(pool, "!a:x.test", &format!("@bob:{destination}")).await;
    let _ordering = store_event(pool, "!a:x.test", 1, &me).await;
    set_extremities(pool, "!a:x.test", &[ev(1)]).await;
    rooms::track_event_room(pool, from_ref(&destination), &ev(1))
        .await
        .expect("listed");
    matrix_destination::enter_catch_up(pool, &destination, rig.client.now_ms())
        .await
        .expect("switched");
    let before = matrix_destination::get(pool, &destination)
        .await
        .expect("health");

    let outcome = send_until_shutdown(&rig, &mut arrivals, &shutdown, &destination).await;

    assert_eq!(outcome, Outcome::Interrupted, "the shutdown ended the run");
    assert_eq!(
        rig.mock.received().first().map(super::Received::event_ids),
        Some(vec![ev(1)]),
        "the catch-up transaction was tried once"
    );
    assert_eq!(rig.mock.received().len(), 1, "and not again");
    assert_eq!(
        matrix_destination::get(pool, &destination)
            .await
            .expect("health"),
        before,
        "the destination's health is as it was"
    );
    assert!(
        matrix_destination::is_catching_up(pool, &destination)
            .await
            .expect("the mode"),
        "still catching up"
    );
}
