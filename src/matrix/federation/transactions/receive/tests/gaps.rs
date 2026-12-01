//! Tests of how a gap before a received PDU is asked for: events in between, then the state.

use serde_json::json;

use super::support::{Rig, event, persist_accepted, raw};
use crate::matrix::events::builder::Pdu;

/// The events of the room's setup, which is the state at its first message.
const fn setup_state(rig: &Rig) -> [&Pdu; 6] {
    let room = &rig.room;
    [
        &room.create,
        &room.alice_join,
        &room.levels,
        &room.rules,
        &room.local_join,
        &room.bob_join,
    ]
}

/// The methods of the requests the mock saw, in order.
fn methods(rig: &Rig) -> Vec<String> {
    rig.mock
        .seen()
        .into_iter()
        .map(|seen| seen.method)
        .collect()
}

/// `get_missing_events` names the PDU alone as the latest event, whatever the fetched events need.
#[tokio::test]
async fn the_request_for_missing_events_names_only_the_pdu_as_latest() {
    let rig = Rig::new().await;
    let lost = rig.message("lost", &[&rig.room.bob_join]);
    let first = rig.message("one", &[&lost]);
    let third = rig.message("three", &[&first]);
    rig.serve_missing(&[&first]);
    rig.serve_state_ids(&lost, &setup_state(&rig), &[]);

    let outcome = rig.handle(&third).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
    let seen = rig.mock.seen();
    let request = seen.first().expect("a request");
    let body = request.body.clone().expect("a body");
    assert_eq!(
        body["latest_events"],
        json!([third.event_id]),
        "the PDU, and nothing else"
    );
    assert_eq!(body["limit"], json!(10), "ten events at most");
    assert_eq!(
        methods(&rig),
        ["POST", "GET"],
        "one get_missing_events, then the state for the fetched event: not a second get_missing_events"
    );
    for pdu in [&first, &third] {
        let row = rig.row(&pdu.event_id).await.expect("stored");
        assert!(!row.outlier, "{} is a regular event", pdu.event_id);
        assert!(row.rejected_reason.is_none(), "not rejected");
    }
    assert!(
        rig.row(&lost.event_id).await.is_none(),
        "the prev before the fetched event stays missing"
    );
}

/// The events this server has are named as `earliest_events`, its extremities first.
#[tokio::test]
async fn the_request_names_the_extremities_and_the_prevs_this_server_has() {
    let rig = Rig::new().await;
    let newer = rig.message("newer", &[&rig.room.bob_join]);
    persist_accepted(&rig.state, &newer).await;
    let lost = rig.message("lost", &[&rig.room.bob_join]);
    let pdu = rig.message("pdu", &[&rig.room.bob_join, &lost]);

    let outcome = rig.handle(&pdu).await;

    assert!(outcome.result.is_err(), "nothing could be fetched");
    let seen = rig.mock.seen();
    let body = seen
        .first()
        .and_then(|request| request.body.clone())
        .expect("a body");
    assert_eq!(
        body["earliest_events"],
        json!([newer.event_id, rig.room.bob_join.event_id]),
        "the extremity, then the prev this server has"
    );
    assert_eq!(
        body["latest_events"],
        json!([pdu.event_id]),
        "up to the PDU"
    );
}

/// A missing event with bad JSON is dropped, and the state is not asked for because of it.
#[tokio::test]
async fn a_missing_event_with_bad_json_is_dropped_and_the_state_is_not_asked_for() {
    let rig = Rig::new().await;
    let lost = rig.message("lost", &[&rig.room.bob_join]);
    let top = rig.message("top", &[&lost]);
    let mut bad = raw(&lost);
    bad["content"]["bad_val"] = json!(1.1);
    rig.serve_missing_raw(&[bad]);
    rig.serve_state_ids(&lost, &setup_state(&rig), &[]);

    let outcome = rig.handle(&top).await;

    let reason = outcome.result.expect_err("the prev is unavailable");
    assert!(reason.contains("unavailable"), "the reason: {reason}");
    assert!(
        rig.row(&top.event_id).await.is_none(),
        "the PDU is not stored"
    );
    assert!(
        rig.row(&lost.event_id).await.is_none(),
        "the bad event is not stored"
    );
    assert_eq!(methods(&rig), ["POST"], "only get_missing_events was asked");
}

/// A PDU after an event that could not be persisted is refused without asking for the state at it.
#[tokio::test]
async fn a_pdu_that_depends_on_a_dropped_event_is_refused_and_nothing_after_it_is_stored() {
    let rig = Rig::new().await;
    let r = &rig.room;
    let lost = rig.message("lost", &[&r.bob_join]);
    let topic = event(
        &rig.remote,
        &rig.alice(
            "m.room.topic",
            Some(""),
            json!({"topic": "news"}),
            &[&r.bob_join],
        ),
    );
    let pulled = rig.message("pulled", &[&lost]);
    let top = rig.message("top", &[&pulled]);
    let mut state = setup_state(&rig).to_vec();
    state.push(&topic);
    rig.serve_missing(&[&pulled]);
    rig.serve_state_ids(&lost, &state, &[]);

    let outcome = rig.handle(&top).await;

    assert!(outcome.result.is_err(), "refused");
    for pdu in [&pulled, &top, &topic] {
        assert!(
            rig.row(&pdu.event_id).await.is_none(),
            "{} is not stored",
            pdu.event_id
        );
    }
    let seen = rig.mock.seen();
    assert_eq!(
        methods(&rig),
        ["POST", "GET", "GET"],
        "missing events, the state at the lost prev, the topic that is not served"
    );
    assert!(
        seen.get(1)
            .is_some_and(|request| request.uri.contains("state_ids")),
        "the state was asked for once, at the prev of the fetched event"
    );
    assert!(
        seen.get(2)
            .is_some_and(|request| request.uri.contains("/event/")),
        "then the topic"
    );
}

/// A fetched state event whose auth event is unknown is not stored, so the state is unavailable.
#[tokio::test]
async fn a_fetched_event_with_a_missing_auth_event_is_not_persisted() {
    let rig = Rig::new().await;
    let r = &rig.room;
    let unknown = event(
        &rig.remote,
        &rig.alice(
            "m.room.topic",
            Some(""),
            json!({"topic": "old"}),
            &[&r.bob_join],
        ),
    );
    let topic = event(
        &rig.remote,
        &rig.alice(
            "m.room.topic",
            Some(""),
            json!({"topic": "new"}),
            &[&unknown],
        )
        .authorised_by(&[&r.create, &r.levels, &r.alice_join, &unknown]),
    );
    let lost = rig.message("lost", &[&r.bob_join]);
    let top = rig.message("top", &[&lost]);
    let mut state = setup_state(&rig).to_vec();
    state.push(&topic);
    rig.serve_missing(&[]);
    rig.serve_state_ids(&lost, &state, &[]);
    rig.serve_event(&topic);

    let outcome = rig.handle(&top).await;

    assert!(outcome.result.is_err(), "the state cannot be built");
    assert!(
        rig.row(&topic.event_id).await.is_none(),
        "the event is not stored, not even as a rejected outlier"
    );
    assert!(
        rig.row(&top.event_id).await.is_none(),
        "the PDU is not stored"
    );
}
