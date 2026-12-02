//! Tests of waking send jobs early: a destination that contacts us, and a server that starts.

use sqlx::PgPool;

use super::{Rig, edu, rig, rig_with};
use crate::{
    matrix::federation::sender::KIND_SEND,
    models::{
        job,
        matrix_destination::{self, Failure},
        matrix_federation_outbox as outbox,
    },
};

/// Backs `destination` off for ten minutes, by the rig's clock.
async fn back_off(rig: &Rig, destination: &str) {
    let failure = Failure {
        at_ms: rig.client.now_ms(),
        retry_interval_ms: 10 * 60 * 1000,
    };
    matrix_destination::record_failure(rig.pool(), destination, failure)
        .await
        .expect("a failure is recorded");
}

/// The `(state, due within a minute)` of each send job, by destination.
async fn jobs(pool: &PgPool) -> Vec<(String, String, bool)> {
    sqlx::query_as(
        "SELECT args->>'destination', state, run_at < now() + interval '1 minute'
           FROM jobs WHERE kind = $1 ORDER BY 1",
    )
    .bind(KIND_SEND)
    .fetch_all(pool)
    .await
    .expect("the jobs")
}

/// A destination that is backing off is let off, and its waiting job is due now.
#[tokio::test]
async fn a_destination_that_contacts_us_is_woken() {
    let rig = rig().await;
    back_off(&rig, "slow.test").await;
    rig.sender()
        .queue_edu("slow.test", &edu(1))
        .await
        .expect("queued");
    assert_eq!(
        jobs(rig.pool()).await,
        [("slow.test".to_owned(), "available".to_owned(), false)],
        "the job waits out the back-off"
    );

    let woken = rig
        .sender()
        .destination_is_up("slow.test")
        .await
        .expect("woken");

    assert!(woken, "it was backing off");
    assert!(
        !rig.client.is_backing_off("slow.test").await,
        "the back-off ended"
    );
    assert_eq!(
        jobs(rig.pool()).await,
        [("slow.test".to_owned(), "available".to_owned(), true)],
        "the same job, due now"
    );
    assert_eq!(rig.queued("slow.test").await, 1, "the EDU is still queued");
}

/// A destination that is not backing off is left as it is.
#[tokio::test]
async fn a_healthy_destination_is_left_alone() {
    let rig = rig().await;
    rig.sender()
        .queue_edu("fine.test", &edu(1))
        .await
        .expect("queued");
    sqlx::query("UPDATE jobs SET run_at = now() + interval '1 hour'")
        .execute(rig.pool())
        .await
        .map(drop)
        .expect("the job is put off");

    let woken = rig
        .sender()
        .destination_is_up("fine.test")
        .await
        .expect("runs");

    assert!(!woken, "it was not backing off");
    assert_eq!(
        jobs(rig.pool()).await,
        [("fine.test".to_owned(), "available".to_owned(), false)],
        "the job was not moved"
    );
}

/// A backed-off destination with no job gets one, due now.
#[tokio::test]
async fn a_woken_destination_without_a_job_gets_one() {
    let rig = rig().await;
    back_off(&rig, "slow.test").await;
    assert!(jobs(rig.pool()).await.is_empty(), "no job yet");

    let woken = rig
        .sender()
        .destination_is_up("slow.test")
        .await
        .expect("woken");

    assert!(woken, "it was backing off");
    assert_eq!(
        jobs(rig.pool()).await,
        [("slow.test".to_owned(), "available".to_owned(), true)],
        "a job, due now"
    );
}

/// A destination in catch-up mode stays in it when it is woken, and stops backing off.
#[tokio::test]
async fn waking_keeps_the_catch_up_mode() {
    let rig = rig().await;
    back_off(&rig, "slow.test").await;
    matrix_destination::enter_catch_up(rig.pool(), "slow.test", rig.client.now_ms())
        .await
        .expect("catch-up mode");

    let woken = rig
        .sender()
        .destination_is_up("slow.test")
        .await
        .expect("woken");

    assert!(woken, "it was backing off");
    assert!(
        matrix_destination::is_catching_up(rig.pool(), "slow.test")
            .await
            .expect("the mode"),
        "still catching up"
    );
    assert!(
        !rig.client.is_backing_off("slow.test").await,
        "no longer backing off"
    );
}

/// Starting schedules a job for each destination that holds rows, and no other.
#[tokio::test]
async fn startup_schedules_the_destinations_that_hold_rows() {
    let rig = rig().await;
    for destination in ["a.test", "b.test"] {
        outbox::insert_edu(rig.pool(), destination, &edu(1))
            .await
            .expect("a row");
    }
    outbox::insert_edu(rig.pool(), "b.test", &edu(2))
        .await
        .expect("another row");
    assert!(jobs(rig.pool()).await.is_empty(), "no jobs yet");

    let scheduled = rig.sender().resume().await.expect("resumed");

    assert_eq!(scheduled, 2, "two destinations hold rows");
    assert_eq!(
        jobs(rig.pool()).await,
        [
            ("a.test".to_owned(), "available".to_owned(), true),
            ("b.test".to_owned(), "available".to_owned(), true)
        ],
        "a job each, due now"
    );
    let again = rig.sender().resume().await.expect("resumed again");
    assert_eq!(again, 2, "resuming twice is harmless");
    assert_eq!(jobs(rig.pool()).await.len(), 2, "still one job each");
}

/// A destination that is still backing off keeps its window across the restart.
#[tokio::test]
async fn startup_respects_a_backoff() {
    let rig = rig().await;
    back_off(&rig, "slow.test").await;
    outbox::insert_edu(rig.pool(), "slow.test", &edu(1))
        .await
        .expect("a row");

    let scheduled = rig.sender().resume().await.expect("resumed");

    assert_eq!(scheduled, 1, "the destination is scheduled");
    assert_eq!(
        jobs(rig.pool()).await,
        [("slow.test".to_owned(), "available".to_owned(), false)],
        "but not before its window ends"
    );
}

/// A send job a stopped process left executing is released, so the destination is sent to.
#[tokio::test]
async fn startup_releases_a_job_the_last_process_left_executing() {
    let rig = rig().await;
    outbox::insert_edu(rig.pool(), "a.test", &edu(1))
        .await
        .expect("a row");
    rig.sender()
        .queue_edu("a.test", &edu(2))
        .await
        .expect("queued, with a job");
    let claimed = job::claim_next(rig.pool(), &["matrix_federation_out"])
        .await
        .expect("claims")
        .expect("the send job");
    assert_eq!(claimed.state, "executing", "the job is running");

    let scheduled = rig.sender().resume().await.expect("resumed");

    assert_eq!(scheduled, 1, "one destination holds rows");
    assert_eq!(
        jobs(rig.pool()).await,
        [("a.test".to_owned(), "retryable".to_owned(), true)],
        "the same job, back in the queue and due"
    );
    let reclaimed = job::claim_next(rig.pool(), &["matrix_federation_out"])
        .await
        .expect("claims")
        .expect("it can be claimed again");
    assert_eq!(reclaimed.id, claimed.id, "a worker can take it");
}

/// Nothing is scheduled for this server, or while federation is off.
#[tokio::test]
async fn startup_skips_destinations_that_cannot_be_sent_to() {
    let rig = rig_with(1, |config| config.federation = false.into()).await;
    outbox::insert_edu(rig.pool(), "a.test", &edu(1))
        .await
        .expect("a row");

    let scheduled = rig.sender().resume().await.expect("resumed");

    assert_eq!(scheduled, 0, "federation is off");
    assert!(jobs(rig.pool()).await.is_empty(), "no jobs");
    assert_eq!(rig.queued("a.test").await, 1, "the row waits");
}

/// Nothing is scheduled when no destination holds a row.
#[tokio::test]
async fn startup_with_an_empty_queue_schedules_nothing() {
    let rig = rig().await;

    let scheduled = rig.sender().resume().await.expect("resumed");

    assert_eq!(scheduled, 0, "nothing queued");
    assert!(jobs(rig.pool()).await.is_empty(), "no jobs");
}
