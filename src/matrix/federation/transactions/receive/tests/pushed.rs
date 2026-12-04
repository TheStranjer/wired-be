//! Tests of what the sender of a pushed PDU is told once the PDU got past the checks.
//!
//! As in Synapse, an ending after the signatures verified (missing prevs or
//! auth events, rejection) is logged and answered `{}`.

use serde_json::json;

use super::{
    MEMBER,
    support::{ALICE, BOB, MESSAGE, ROOM, Rig, Spec, event},
};
use crate::{matrix::events::builder::Pdu, models::matrix_room_state};

/// How many requests the mock saw whose path holds `part`.
fn requests_to(rig: &Rig, part: &str) -> usize {
    rig.mock
        .seen()
        .iter()
        .filter(|seen| seen.uri.contains(part))
        .count()
}

/// A pushed PDU whose auth event cannot be fetched is not stored, and is answered `{}`.
#[tokio::test]
async fn a_pdu_whose_auth_events_cannot_be_fetched_is_answered_empty() {
    let rig = Rig::new().await;
    let r = &rig.room;
    let renamed = event(
        &rig.remote,
        &Spec::new(
            ALICE,
            MEMBER,
            Some(ALICE),
            json!({"membership": "join", "displayname": "Alice"}),
        )
        .after(&[&r.bob_join])
        .authorised_by(&[&r.create, &r.levels, &r.rules, &r.alice_join]),
    );
    let message = event(
        &rig.remote,
        &Spec::new(
            ALICE,
            MESSAGE,
            None,
            json!({"msgtype": "m.text", "body": "hi"}),
        )
        .after(&[&r.bob_join])
        .authorised_by(&[&r.create, &r.levels, &renamed]),
    );

    let outcome = rig.handle(&message).await;

    assert_eq!(outcome.result, Ok(()), "refused after the checks: {{}}");
    assert!(rig.row(&message.event_id).await.is_none(), "not stored");
    assert!(
        rig.row(&renamed.event_id).await.is_none(),
        "the auth event is not stored"
    );
    assert_eq!(
        requests_to(&rig, "/event_auth/"),
        1,
        "the auth chain was asked for"
    );
}

/// Bob's profile change `name`, following and authorised by `previous`.
fn rename(rig: &Rig, name: &str, previous: &Pdu) -> Pdu {
    let r = &rig.room;
    let content = json!({"membership": "join", "displayname": name});
    event(
        &rig.remote,
        &Spec::new(BOB, MEMBER, Some(BOB), content)
            .after(&[previous])
            .authorised_by(&[&r.create, &r.levels, &r.rules, previous]),
    )
}

/// Bob's message `body`, following `prev` and authorised by his membership `member`.
fn bob_says(rig: &Rig, body: &str, prev: &Pdu, member: &Pdu) -> Pdu {
    let r = &rig.room;
    let content = json!({"msgtype": "m.text", "body": body});
    event(
        &rig.remote,
        &Spec::new(BOB, MESSAGE, None, content)
            .after(&[prev])
            .authorised_by(&[&r.create, &r.levels, member]),
    )
}

/// Complement's `TestCorruptedAuthChain`: a broken auth chain stores nothing that depends on it.
///
/// Bob's profile changes A to E each authorise the next; the origin cannot
/// give B. The pushed PDU follows the event `get_missing_events` gives, which
/// follows the one the state is asked at. A is stored; C, D and E are not,
/// nor the events that cite E; the state is asked for once, and the pushed
/// PDU is answered `{}`.
#[tokio::test]
async fn a_corrupted_auth_chain_stores_nothing_that_depends_on_it() {
    let rig = Rig::new().await;
    let r = &rig.room;
    let alpha = rename(&rig, "A", &r.bob_join);
    let bravo = rename(&rig, "B", &alpha);
    let charlie = rename(&rig, "C", &bravo);
    let delta = rename(&rig, "D", &charlie);
    let echo = rename(&rig, "E", &delta);
    let state_ids_event = bob_says(&rig, "for /state_ids", &echo, &echo);
    let gme_event = bob_says(&rig, "for /get_missing_events", &state_ids_event, &echo);
    let send_event = bob_says(&rig, "for /send", &gme_event, &echo);
    rig.serve_missing(&[&gme_event]);
    let state = [
        &r.create,
        &r.alice_join,
        &r.levels,
        &r.rules,
        &r.local_join,
        &echo,
    ];
    let chain = [&alpha, &bravo, &charlie, &delta];
    rig.serve_state_ids(&state_ids_event, &state, &chain);
    let shared = [&alpha, &charlie, &delta, &echo, &state_ids_event];
    for pdu in shared.into_iter().chain([&gme_event, &send_event]) {
        rig.serve_event(pdu);
    }

    let outcome = rig.handle(&send_event).await;

    assert_eq!(outcome.result, Ok(()), "answered {{}}");
    let stored = rig.row(&alpha.event_id).await.expect("A is stored");
    assert!(stored.outlier, "A came in as an outlier");
    for (name, pdu) in [
        ("B", &bravo),
        ("C", &charlie),
        ("D", &delta),
        ("E", &echo),
        ("the /state_ids event", &state_ids_event),
        ("the /get_missing_events event", &gme_event),
        ("the pushed event", &send_event),
    ] {
        assert!(
            rig.row(&pdu.event_id).await.is_none(),
            "{name} is not stored"
        );
    }
    assert_eq!(
        requests_to(&rig, "/state_ids/"),
        1,
        "the state is asked for once, at the fetched event's prev"
    );
    assert_eq!(
        requests_to(&rig, "/state/"),
        0,
        "the whole state is not asked for"
    );
    let bob = matrix_room_state::membership_of(&rig.state.db, ROOM, BOB)
        .await
        .expect("the membership reads")
        .expect("Bob is a member");
    assert_eq!(
        bob.event_id, r.bob_join.event_id,
        "Bob's current membership is unchanged"
    );
    assert_eq!(
        rig.extremities().await,
        vec![r.bob_join.event_id.clone()],
        "the room did not move"
    );
}
