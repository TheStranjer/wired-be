//! Tests of sending: batching, deletion, retries, expiry and the concurrency cap.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use futures::future::join_all;
use serde_json::json;
use tokio::sync::mpsc;

use super::{Gate, Mock, Received, edu, event_id, rig, rig_with, store_events};
use crate::{
    matrix::federation::{
        client::FederationError,
        sender::{EDU_MAX_AGE_MS, Outcome},
    },
    models::matrix_federation_outbox::{self as outbox, KIND_EDU},
};

/// Waits for the next request to reach a gated mock.
async fn arrival(arrivals: &mut mpsc::UnboundedReceiver<String>) -> String {
    tokio::time::timeout(Duration::from_secs(20), arrivals.recv())
        .await
        .expect("a request arrives in time")
        .expect("the gate stays open")
}

/// Whether `txn_id` has the shape `<ms>-<16 hex digits>`.
fn is_txn_id(txn_id: &str) -> bool {
    txn_id.split_once('-').is_some_and(|(ms, random)| {
        !ms.is_empty()
            && ms.chars().all(|c| c.is_ascii_digit())
            && random.len() == 16
            && random.chars().all(|c| c.is_ascii_hexdigit())
    })
}

/// A transaction takes at most 50 PDUs and 100 EDUs, oldest first, and the loop sends them all.
#[tokio::test]
async fn transactions_are_limited_to_50_pdus_and_100_edus() {
    let rig = rig().await;
    let sender = rig.sender();
    let destination = rig.mock.destination.clone();
    store_events(rig.pool(), 120).await;
    for n in 1..=120 {
        sender
            .queue_pdu(std::slice::from_ref(&destination), &event_id(n))
            .await
            .expect("a PDU is queued");
    }
    for n in 1..=250 {
        sender
            .queue_edu(&destination, &edu(n))
            .await
            .expect("an EDU is queued");
    }

    let outcome = sender.send_queued(&destination).await.expect("sends");

    assert_eq!(
        outcome,
        Outcome::Drained,
        "the loop runs until the queue is empty"
    );
    let seen = rig.mock.received();
    let sizes: Vec<(usize, usize)> = seen
        .iter()
        .map(|txn| (txn.count("pdus"), txn.count("edus")))
        .collect();
    assert_eq!(
        sizes,
        [(50, 100), (50, 100), (20, 50)],
        "the limits, then the rest"
    );
    let sent_pdus: Vec<String> = seen.iter().flat_map(Received::event_ids).collect();
    let in_order: Vec<String> = (1..=120).map(event_id).collect();
    assert_eq!(sent_pdus, in_order, "every PDU, oldest first");
    let sent_numbers: Vec<i64> = seen.iter().flat_map(Received::edu_numbers).collect();
    assert_eq!(
        sent_numbers,
        (1..=250).collect::<Vec<i64>>(),
        "every EDU, oldest first"
    );
    let ids: BTreeSet<&str> = seen.iter().map(|txn| txn.txn_id.as_str()).collect();
    assert_eq!(ids.len(), 3, "a transaction ID for each transaction");
    assert!(
        seen.iter().all(|txn| is_txn_id(&txn.txn_id)),
        "<ms>-<random>: {ids:?}"
    );
    assert_eq!(rig.queued(&destination).await, 0, "everything was deleted");
}

/// A transaction carries the origin, the time and the stored event JSON.
#[tokio::test]
async fn a_transaction_carries_the_origin_and_the_events() {
    let rig = rig().await;
    let destination = rig.mock.destination.clone();
    store_events(rig.pool(), 1).await;
    rig.sender()
        .queue_pdu(std::slice::from_ref(&destination), &event_id(1))
        .await
        .expect("queued");

    let outcome = rig.sender().send_queued(&destination).await.expect("sends");

    assert_eq!(outcome, Outcome::Drained, "sent");
    let [txn] = rig.mock.received().try_into().expect("one transaction");
    assert_eq!(txn.body["origin"], rig.client.server_name(), "our name");
    assert_eq!(
        txn.body["origin_server_ts"].as_i64(),
        Some(rig.client.now_ms()),
        "the clock's time"
    );
    assert_eq!(
        txn.body["pdus"],
        json!([{"event_id": event_id(1), "type": "m.room.message"}]),
        "the stored event"
    );
    assert_eq!(txn.body["edus"], json!([]), "no EDUs");
}

/// A PDU the destination refuses is not retried, and the rows go all the same.
#[tokio::test]
async fn a_refused_pdu_is_not_retried() {
    let rig = rig().await;
    let destination = rig.mock.destination.clone();
    store_events(rig.pool(), 2).await;
    for n in 1..=2 {
        rig.sender()
            .queue_pdu(std::slice::from_ref(&destination), &event_id(n))
            .await
            .expect("queued");
    }
    let results: serde_json::Map<String, serde_json::Value> = [
        (event_id(1), json!({"error": "not allowed"})),
        (event_id(2), json!({})),
    ]
    .into_iter()
    .collect();
    rig.mock.succeed_with(json!({ "pdus": results }));

    let outcome = rig.sender().send_queued(&destination).await.expect("sends");

    assert_eq!(
        outcome,
        Outcome::Drained,
        "a per-PDU error is not a failure"
    );
    assert_eq!(rig.mock.received().len(), 1, "sent once, never again");
    assert_eq!(rig.queued(&destination).await, 0, "the rows are gone");
}

/// A failure keeps the rows and says when to come back; the client's back-off holds the next try until then.
#[tokio::test]
async fn a_failed_transaction_is_retried_when_the_backoff_ends() {
    let rig = rig().await;
    let destination = rig.mock.destination.clone();
    store_events(rig.pool(), 2).await;
    for n in 1..=2 {
        rig.sender()
            .queue_pdu(std::slice::from_ref(&destination), &event_id(n))
            .await
            .expect("queued");
    }
    rig.mock.fail_with(500);

    let failed = rig.sender().send_queued(&destination).await.expect("runs");

    let Outcome::Failed {
        retry_in: Some(wait),
        error,
    } = failed
    else {
        panic!("expected a failure with a back-off, got {failed:?}");
    };
    assert!(
        matches!(error, FederationError::Remote { status: 500, .. }),
        "the error: {error:?}"
    );
    assert!(
        wait >= Duration::from_mins(10) && wait < Duration::from_mins(15),
        "the first back-off is 10 to 15 minutes, was {wait:?}"
    );
    assert_eq!(rig.queued(&destination).await, 2, "the rows are kept");

    rig.mock.succeed_with(json!({"pdus": {}}));
    let waiting = rig.sender().send_queued(&destination).await.expect("runs");
    assert_eq!(
        waiting,
        Outcome::Backoff(wait),
        "nothing is sent inside the window"
    );
    assert_eq!(
        rig.mock.received().len(),
        1,
        "the mock saw no second request"
    );

    rig.clock.advance(wait + Duration::from_millis(1));
    let done = rig.sender().send_queued(&destination).await.expect("runs");

    assert_eq!(done, Outcome::Drained, "sent after the window");
    let seen = rig.mock.received();
    assert_eq!(seen.len(), 2, "the retry is a second transaction");
    assert_eq!(
        seen[1].event_ids(),
        [event_id(1), event_id(2)],
        "the same PDUs"
    );
    assert_ne!(seen[0].txn_id, seen[1].txn_id, "under a new transaction ID");
    assert_eq!(rig.queued(&destination).await, 0, "the rows are gone");
    assert!(
        !rig.client.is_backing_off(&destination).await,
        "the success ended the back-off"
    );
}

/// An answer that is the server's refusal, not an outage, leaves the retry to the job queue.
#[tokio::test]
async fn a_client_error_is_retried_by_the_job_queue() {
    let rig = rig().await;
    let destination = rig.mock.destination.clone();
    rig.sender()
        .queue_edu(&destination, &edu(1))
        .await
        .expect("queued");
    rig.mock.fail_with(403);

    let failed = rig.sender().send_queued(&destination).await.expect("runs");

    assert!(
        matches!(
            failed,
            Outcome::Failed {
                retry_in: None,
                error: FederationError::Remote { status: 403, .. }
            }
        ),
        "no back-off window, got {failed:?}"
    );
    assert_eq!(rig.queued(&destination).await, 1, "the row is kept");
}

/// An EDU older than an hour is dropped, not sent; the PDU and the fresh EDU go.
#[tokio::test]
async fn old_edus_are_dropped_instead_of_sent() {
    let rig = rig().await;
    let destination = rig.mock.destination.clone();
    store_events(rig.pool(), 1).await;
    let sender = rig.sender();
    sender
        .queue_pdu(std::slice::from_ref(&destination), &event_id(1))
        .await
        .expect("a PDU");
    for n in 1..=3 {
        sender
            .queue_edu(&destination, &edu(n))
            .await
            .expect("an EDU");
    }
    sqlx::query(
        "UPDATE matrix_federation_outbox SET inserted_at = now() - interval '61 minutes'
          WHERE kind = $1 AND payload->'content'->>'n' IN ('1', '2')",
    )
    .bind(KIND_EDU)
    .execute(rig.pool())
    .await
    .map(drop)
    .expect("back-dated");

    let outcome = sender.send_queued(&destination).await.expect("sends");

    assert_eq!(outcome, Outcome::Drained, "sent");
    let [txn] = rig.mock.received().try_into().expect("one transaction");
    assert_eq!(txn.event_ids(), [event_id(1)], "the PDU is sent");
    assert_eq!(txn.edu_numbers(), [3], "only the fresh EDU is");
    assert_eq!(
        rig.queued(&destination).await,
        0,
        "the stale ones are gone too"
    );
}

/// EDUs expire by the injected clock: an EDU queued now is stale an hour on.
#[tokio::test]
async fn an_edu_expires_when_the_clock_passes_an_hour() {
    let rig = rig().await;
    let destination = rig.mock.destination.clone();
    rig.sender()
        .queue_edu(&destination, &edu(1))
        .await
        .expect("an EDU");
    let hour = Duration::from_millis(u64::try_from(EDU_MAX_AGE_MS).expect("a positive age"));
    rig.clock.advance(hour + Duration::from_secs(60));

    let outcome = rig.sender().send_queued(&destination).await.expect("runs");

    assert_eq!(outcome, Outcome::Drained, "nothing left to send");
    assert!(
        rig.mock.received().is_empty(),
        "no empty transaction is sent"
    );
    assert_eq!(rig.queued(&destination).await, 0, "the EDU was dropped");
}

/// A PDU row whose event is not stored is dropped and nothing is sent for it.
#[tokio::test]
async fn a_pdu_that_is_not_stored_is_dropped() {
    let rig = rig().await;
    let destination = rig.mock.destination.clone();
    rig.sender()
        .queue_pdu(std::slice::from_ref(&destination), "$ghost:x.test")
        .await
        .expect("queued");

    let outcome = rig.sender().send_queued(&destination).await.expect("runs");

    assert_eq!(outcome, Outcome::Drained, "done");
    assert!(rig.mock.received().is_empty(), "nothing was sent");
    assert_eq!(rig.queued(&destination).await, 0, "the row is gone");
}

/// Rows for this server are discarded, and rows are kept while federation is off.
#[tokio::test]
async fn unsendable_destinations_are_refused() {
    let rig = rig().await;
    let own = rig.client.server_name().to_owned();
    outbox::insert_edu(rig.pool(), &own, &edu(1))
        .await
        .expect("a row");

    let outcome = rig.sender().send_queued(&own).await.expect("runs");

    assert_eq!(
        outcome,
        Outcome::Refused(FederationError::OwnServer),
        "this server is never sent to"
    );
    assert_eq!(rig.queued(&own).await, 0, "its rows are dropped");

    let off = rig_with(1, |config| config.federation = false.into()).await;
    outbox::insert_edu(off.pool(), "a.test", &edu(1))
        .await
        .expect("a row");
    let refused = off.sender().send_queued("a.test").await.expect("runs");
    assert_eq!(
        refused,
        Outcome::Refused(FederationError::Disabled),
        "nothing is sent while federation is off"
    );
    assert_eq!(
        off.queued("a.test").await,
        1,
        "the row waits for it to be on"
    );
}

/// No more destinations than there are permits are sent to at once.
#[tokio::test]
async fn at_most_the_permitted_destinations_are_sent_to_at_once() {
    let (tx, mut arrivals) = mpsc::unbounded_channel();
    let gate = Arc::new(Gate::new(tx));
    let rig = rig_with(2, |_| ()).await;
    let mut mocks = Vec::new();
    for _ in 0..4 {
        mocks.push(Mock::start(Some(Arc::clone(&gate))).await);
    }
    for mock in &mocks {
        rig.sender()
            .queue_edu(&mock.destination, &edu(1))
            .await
            .expect("queued");
    }
    let sender = rig.sender();
    let sends = join_all(
        mocks
            .iter()
            .map(|mock| sender.send_queued(&mock.destination)),
    );
    let driver = async {
        for _ in 0..2 {
            let _first = arrival(&mut arrivals).await;
        }
        assert_eq!(
            rig.permits.available_permits(),
            0,
            "both permits are in use"
        );
        assert_eq!(
            gate.in_flight.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "two held"
        );
        for _ in 0..2 {
            gate.release.add_permits(1);
            let _next = arrival(&mut arrivals).await;
        }
        gate.release.add_permits(2);
    };

    let (results, ()) = tokio::join!(sends, driver);

    for result in results {
        assert_eq!(
            result.expect("sent"),
            Outcome::Drained,
            "every queue drains"
        );
    }
    let peak = gate.max_in_flight.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(peak, 2, "never more than the two permits at once");
    assert_eq!(rig.permits.available_permits(), 2, "the permits are back");
    for mock in &mocks {
        assert_eq!(mock.received().len(), 1, "one transaction each");
    }
}

/// The outcomes map to what the job queue is told.
#[test]
fn outcomes_map_to_job_results() {
    use crate::jobs::JobError;

    let remote = FederationError::Remote {
        status: 500,
        errcode: "M_UNKNOWN".to_owned(),
        error: String::new(),
    };
    let wait = Duration::from_secs(90);

    assert_eq!(Outcome::Drained.into_job_result("a.test"), Ok(()), "done");
    assert!(
        matches!(
            Outcome::Backoff(wait).into_job_result("a.test"),
            Err(JobError::RetryAfter(after, _)) if after == wait
        ),
        "a back-off runs the job again when it ends"
    );
    let with_window = Outcome::Failed {
        retry_in: Some(wait),
        error: remote.clone(),
    };
    assert!(
        matches!(
            with_window.into_job_result("a.test"),
            Err(JobError::RetryAfter(after, _)) if after == wait
        ),
        "a failure with a window runs the job again when it ends"
    );
    let without = Outcome::Failed {
        retry_in: None,
        error: remote,
    };
    assert!(
        matches!(without.into_job_result("a.test"), Err(JobError::Retry(_))),
        "a failure without one uses the queue's back-off"
    );
    assert!(
        matches!(
            Outcome::Refused(FederationError::OwnServer).into_job_result("a.test"),
            Err(JobError::Discard(_))
        ),
        "a refused destination is discarded"
    );
}
