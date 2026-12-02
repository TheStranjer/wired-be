//! Tests of the retries within one send: a destination that is down for a moment is not backed off.

use std::time::Duration;

use super::{Received, edu, event_id, rig_retrying, store_events};
use crate::{
    matrix::federation::{client::FederationError, sender::Outcome},
    models::{
        matrix_destination,
        matrix_federation_outbox::{self as outbox, KIND_EDU},
    },
};

/// A destination that fails twice and then answers is sent to in the same run, with no back-off.
#[tokio::test]
async fn a_destination_that_comes_back_within_the_retries_is_sent_to() {
    let rig = rig_retrying(5).await;
    let destination = rig.mock.destination.clone();
    store_events(rig.pool(), 1).await;
    rig.sender()
        .queue_pdu(std::slice::from_ref(&destination), &event_id(1))
        .await
        .expect("a PDU");
    rig.sender()
        .queue_edu(&destination, &edu(1))
        .await
        .expect("an EDU");
    rig.mock.fail_next(2);

    let outcome = rig.sender().send_queued(&destination).await.expect("runs");

    assert_eq!(outcome, Outcome::Drained, "delivered in this run");
    let seen = rig.mock.received();
    assert_eq!(seen.len(), 3, "two failed attempts and the one that worked");
    assert_eq!(
        seen[2].event_ids(),
        [event_id(1)],
        "the PDU arrived in the last attempt"
    );
    assert_eq!(seen[2].edu_numbers(), [1], "and the EDU with it");
    assert_eq!(rig.queued(&destination).await, 0, "the rows are gone");
    assert!(
        !rig.client.is_backing_off(&destination).await,
        "the destination was never put into back-off"
    );
}

/// A destination that stays down is backed off only once the retries are spent, and keeps its rows.
#[tokio::test]
async fn a_destination_that_stays_down_is_backed_off_after_the_retries() {
    let rig = rig_retrying(2).await;
    let destination = rig.mock.destination.clone();
    rig.sender()
        .queue_edu(&destination, &edu(1))
        .await
        .expect("an EDU");
    rig.mock.fail_with(503);

    let outcome = rig.sender().send_queued(&destination).await.expect("runs");

    let Outcome::Failed {
        retry_in: Some(wait),
        error,
    } = outcome
    else {
        panic!("expected a failure with a back-off, got {outcome:?}");
    };
    assert!(
        matches!(error, FederationError::Remote { status: 503, .. }),
        "the last attempt's error: {error:?}"
    );
    assert!(
        wait >= Duration::from_mins(10),
        "the first back-off, was {wait:?}"
    );
    assert_eq!(
        rig.mock.received().len(),
        3,
        "the first attempt and two retries"
    );
    assert_eq!(rig.queued(&destination).await, 1, "the EDU is kept");
    let kept = outbox::next_batch(rig.pool(), &destination, 10, 10)
        .await
        .expect("the batch");
    assert_eq!(
        kept.iter().map(|row| row.kind.as_str()).collect::<Vec<_>>(),
        [KIND_EDU],
        "the kept row is the EDU"
    );
}

/// An answer that is the server's refusal is not retried.
#[tokio::test]
async fn a_client_error_is_not_retried() {
    let rig = rig_retrying(5).await;
    let destination = rig.mock.destination.clone();
    rig.sender()
        .queue_edu(&destination, &edu(1))
        .await
        .expect("an EDU");
    rig.mock.fail_with(403);

    let outcome = rig.sender().send_queued(&destination).await.expect("runs");

    assert!(
        matches!(
            outcome,
            Outcome::Failed {
                retry_in: None,
                error: FederationError::Remote { status: 403, .. }
            }
        ),
        "got {outcome:?}"
    );
    assert_eq!(rig.mock.received().len(), 1, "one attempt only");
}

/// Retrying does not change the transaction sizes: the 50 PDU and 100 EDU limits hold.
#[tokio::test]
async fn retries_keep_the_transaction_limits() {
    let rig = rig_retrying(3).await;
    let destination = rig.mock.destination.clone();
    store_events(rig.pool(), 60).await;
    for n in 1..=60 {
        rig.sender()
            .queue_pdu(std::slice::from_ref(&destination), &event_id(n))
            .await
            .expect("a PDU");
    }
    for n in 1..=120 {
        rig.sender()
            .queue_edu(&destination, &edu(n))
            .await
            .expect("an EDU");
    }
    rig.mock.fail_next(1);

    let outcome = rig.sender().send_queued(&destination).await.expect("runs");

    assert_eq!(outcome, Outcome::Drained, "all sent");
    let sizes: Vec<(usize, usize)> = rig
        .mock
        .received()
        .iter()
        .map(|txn| (txn.count("pdus"), txn.count("edus")))
        .collect();
    assert_eq!(
        sizes,
        [(50, 100), (50, 100), (10, 20)],
        "the failed attempt, its retry, then the rest"
    );
}

/// A destination in catch-up mode is retried too, and its EDUs survive the switch.
#[tokio::test]
async fn a_catching_up_destination_is_retried_and_keeps_its_edus() {
    let rig = rig_retrying(3).await;
    let destination = rig.mock.destination.clone();
    store_events(rig.pool(), 1).await;
    rig.sender()
        .queue_pdu(std::slice::from_ref(&destination), &event_id(1))
        .await
        .expect("a PDU");
    rig.sender()
        .queue_edu(&destination, &edu(7))
        .await
        .expect("an EDU");
    matrix_destination::enter_catch_up(rig.pool(), &destination, rig.client.now_ms())
        .await
        .expect("catch-up mode");
    let dropped = outbox::drop_pdus(rig.pool(), &destination)
        .await
        .expect("the PDUs go");
    assert_eq!(dropped, 1, "the PDU row is dropped");
    rig.mock.fail_next(1);

    let outcome = rig.sender().send_queued(&destination).await.expect("runs");

    assert_eq!(outcome, Outcome::Drained, "done");
    let attempts: Vec<Vec<i64>> = rig
        .mock
        .received()
        .iter()
        .map(Received::edu_numbers)
        .collect();
    assert_eq!(
        attempts,
        [vec![7], vec![7]],
        "the failed attempt and its retry both carried the EDU"
    );
    assert_eq!(rig.queued(&destination).await, 0, "nothing is left");
}
