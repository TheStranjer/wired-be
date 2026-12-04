//! Tests of how a gap before a received PDU is asked for.
//!
//! A pushed PDU gets one `get_missing_events` and is refused when its prevs
//! stay missing; an event that call returns gets the room state at its own
//! missing prevs.

use ruma::events::StateEventType;
use serde_json::json;

use super::{
    MEMBER, state_before,
    support::{ALICE, BOB, MESSAGE, Rig, Spec, event, persist_accepted, raw},
};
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

/// How many requests the mock saw whose path holds `part`.
fn requests_to(rig: &Rig, part: &str) -> usize {
    rig.mock
        .seen()
        .iter()
        .filter(|seen| seen.uri.contains(part))
        .count()
}

/// The event the state before `pdu` holds for `kind` and `state_key`.
async fn held(rig: &Rig, pdu: &Pdu, kind: StateEventType, state_key: &str) -> Option<String> {
    let before = state_before(rig, pdu).await.expect("a state is stored");
    before
        .get(&(kind, state_key.to_owned()))
        .map(|id| id.as_str().to_owned())
}

/// Asserts that `pdu` is stored as a regular event that is not rejected.
async fn assert_accepted(rig: &Rig, pdu: &Pdu) {
    let row = rig.row(&pdu.event_id).await.expect("stored");
    assert!(!row.outlier, "{} is a regular event", pdu.event_id);
    assert!(
        row.rejected_reason.is_none(),
        "{} is not rejected",
        pdu.event_id
    );
}

/// Pushes Alice's message after `pulled`, which `get_missing_events` answers, and returns it.
///
/// The pushed message is answered `{}`, however it ends.
async fn push_after(rig: &Rig, pulled: &Pdu) -> Pdu {
    let pushed = rig.message("pushed", &[pulled]);
    rig.serve_missing(&[pulled]);
    let outcome = rig.handle(&pushed).await;
    assert_eq!(outcome.result, Ok(()), "the pushed PDU is answered {{}}");
    pushed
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
        ["POST", "GET", "GET"],
        "one get_missing_events, then the state and prev of the fetched event"
    );
    for pdu in [&first, &third] {
        assert_accepted(&rig, pdu).await;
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

    assert_eq!(outcome.result, Ok(()), "refused after the checks: {{}}");
    assert!(
        rig.row(&pdu.event_id).await.is_none(),
        "nothing was fetched"
    );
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

/// A pushed PDU after a dropped bad event is refused, with no state asked for, and answered `{}`.
#[tokio::test]
async fn a_pdu_after_a_dropped_bad_event_is_refused_without_the_state() {
    let rig = Rig::new().await;
    let lost = rig.message("lost", &[&rig.room.bob_join]);
    let top = rig.message("top", &[&lost]);
    let mut bad = raw(&lost);
    bad["content"]["bad_val"] = json!(1.1);
    rig.serve_missing_raw(&[bad]);
    rig.serve_state_ids(&lost, &setup_state(&rig), &[]);
    rig.serve_state(&lost, &setup_state(&rig));

    let outcome = rig.handle(&top).await;

    assert_eq!(outcome.result, Ok(()), "refused after the checks: {{}}");
    assert!(
        rig.row(&lost.event_id).await.is_none(),
        "the bad event is not stored"
    );
    assert!(
        rig.row(&top.event_id).await.is_none(),
        "the PDU is not stored"
    );
    assert_eq!(methods(&rig), ["POST"], "get_missing_events alone");
    assert_eq!(requests_to(&rig, "/state"), 0, "no state was asked for");
    assert_eq!(
        rig.extremities().await,
        vec![rig.room.bob_join.event_id.clone()],
        "the room did not move"
    );
}

/// A pushed PDU after a fetched event that cannot be persisted is refused, with no state of its own.
#[tokio::test]
async fn a_pdu_after_an_event_that_cannot_be_persisted_is_refused() {
    let rig = Rig::new().await;
    let lost = rig.message("lost", &[&rig.room.bob_join]);
    let pulled = rig.message("pulled", &[&lost]);
    let top = rig.message("top", &[&pulled]);
    rig.serve_missing(&[&pulled]);
    rig.serve_state_ids(&pulled, &setup_state(&rig), &[]);

    let outcome = rig.handle(&top).await;

    assert_eq!(outcome.result, Ok(()), "refused after the checks: {{}}");
    assert!(
        rig.row(&pulled.event_id).await.is_none(),
        "the fetched event had no state, so it is not stored"
    );
    assert!(
        rig.row(&top.event_id).await.is_none(),
        "the PDU is not stored"
    );
    assert_eq!(
        methods(&rig),
        ["POST", "GET"],
        "missing events, then the state the fetched event could not get"
    );
    assert_eq!(
        requests_to(&rig, "/state_ids/"),
        1,
        "the state is asked for once, for the fetched event"
    );
}

/// A missing prev of a fetched event that is a state event is part of the state before it.
#[tokio::test]
async fn the_missing_prev_itself_is_part_of_the_state() {
    let rig = Rig::new().await;
    let r = &rig.room;
    let renamed = event(
        &rig.remote,
        &Spec::new(
            ALICE,
            MEMBER,
            Some(ALICE),
            json!({"membership": "join", "displayname": "A"}),
        )
        .after(&[&r.bob_join])
        .authorised_by(&[&r.create, &r.levels, &r.rules, &r.alice_join]),
    );
    let content = json!({"msgtype": "m.text", "body": "hi"});
    let top = event(
        &rig.remote,
        &Spec::new(ALICE, MESSAGE, None, content)
            .after(&[&renamed])
            .authorised_by(&[&r.create, &r.levels, &renamed]),
    );
    rig.serve_state_ids(&renamed, &setup_state(&rig), &[]);
    rig.serve_event(&renamed);

    let _pushed = push_after(&rig, &top).await;

    assert_accepted(&rig, &top).await;
    let prev = rig
        .row(&renamed.event_id)
        .await
        .expect("the prev is stored");
    assert!(prev.outlier, "as an outlier");
    assert_eq!(
        held(&rig, &top, StateEventType::RoomMember, ALICE).await,
        Some(renamed.event_id.clone()),
        "the state before the fetched event is the state after its prev"
    );
}

/// Two profile changes of `user`, the second authorised by the first, whose join is `joined`.
fn renames(rig: &Rig, user: &str, joined: &Pdu) -> (Pdu, Pdu) {
    let r = &rig.room;
    let rename = |name: &str, previous: &Pdu| {
        let content = json!({"membership": "join", "displayname": name});
        event(
            &rig.remote,
            &Spec::new(user, MEMBER, Some(user), content)
                .after(&[previous])
                .authorised_by(&[&r.create, &r.levels, &r.rules, previous]),
        )
    };
    let first = rename("one", joined);
    let second = rename("two", &first);
    (first, second)
}

/// An auth event that cannot be fetched leaves out what depends on it, not the fetched event.
#[tokio::test]
async fn a_failed_auth_event_drops_its_dependents_and_the_event_is_judged_on_the_rest() {
    let rig = Rig::new().await;
    let r = &rig.room;
    let (first, second) = renames(&rig, BOB, &r.bob_join);
    let lost = rig.message("lost", &[&second]);
    let top = rig.message("top", &[&lost]);
    let state = [
        &r.create,
        &r.alice_join,
        &r.levels,
        &r.rules,
        &r.local_join,
        &second,
    ];
    rig.serve_state_ids(&lost, &state, &[&first]);
    rig.serve_event(&second);

    let pushed = push_after(&rig, &top).await;

    assert_accepted(&rig, &top).await;
    assert_accepted(&rig, &pushed).await;
    for pdu in [&first, &second] {
        assert!(
            rig.row(&pdu.event_id).await.is_none(),
            "{} is not stored, not even as a rejected outlier",
            pdu.event_id
        );
    }
    assert_eq!(
        held(&rig, &top, StateEventType::RoomMember, BOB).await,
        None,
        "the dropped event is not in the state"
    );
}

/// A fetched event whose sender's membership was dropped from the fetched state is rejected.
#[tokio::test]
async fn an_event_the_remaining_state_does_not_allow_is_rejected() {
    let rig = Rig::new().await;
    let r = &rig.room;
    let (first, second) = renames(&rig, ALICE, &r.alice_join);
    let lost = rig.message("lost", &[&second]);
    let top = rig.message("top", &[&lost]);
    let state = [
        &r.create,
        &second,
        &r.levels,
        &r.rules,
        &r.local_join,
        &r.bob_join,
    ];
    rig.serve_state_ids(&lost, &state, &[&first]);
    rig.serve_event(&second);

    let pushed = push_after(&rig, &top).await;

    let row = rig.row(&top.event_id).await.expect("stored");
    assert!(row.rejected_reason.is_some(), "as rejected");
    assert!(
        rig.row(&second.event_id).await.is_none(),
        "the dependent event is not stored"
    );
    assert!(
        rig.row(&pushed.event_id)
            .await
            .is_none_or(|stored| stored.rejected_reason.is_some()),
        "the pushed PDU after it is not let in either"
    );
}

/// A fetched state event whose auth event is unknown is not stored and is left out of the state.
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
    rig.serve_state_ids(&lost, &state, &[]);
    rig.serve_event(&topic);

    let pushed = push_after(&rig, &top).await;

    assert_accepted(&rig, &top).await;
    assert_accepted(&rig, &pushed).await;
    assert!(
        rig.row(&topic.event_id).await.is_none(),
        "the event is not stored, not even as a rejected outlier"
    );
    assert_eq!(
        held(&rig, &top, StateEventType::RoomTopic, "").await,
        None,
        "the state has no topic"
    );
}

/// With many unknown events the whole state is fetched at once, and the prev on its own.
#[tokio::test]
async fn a_big_state_comes_in_one_call_and_the_prev_on_its_own() {
    let rig = Rig::new().await;
    let items: Vec<Pdu> = (0..51)
        .map(|number: u32| {
            let key = number.to_string();
            let spec = rig.alice(
                "org.test.item",
                Some(&key),
                json!({}),
                &[&rig.room.bob_join],
            );
            event(&rig.remote, &spec)
        })
        .collect();
    let lost = rig.message("lost", &[&rig.room.bob_join]);
    let top = rig.message("top", &[&lost]);
    let mut state = setup_state(&rig).to_vec();
    state.extend(items.iter());
    rig.serve_state_ids(&lost, &state, &[]);
    rig.serve_state(&lost, &state);
    rig.serve_event(&lost);

    let pushed = push_after(&rig, &top).await;

    assert_accepted(&rig, &top).await;
    assert_accepted(&rig, &pushed).await;
    assert_eq!(
        methods(&rig),
        ["POST", "GET", "GET", "GET"],
        "missing events, state ids, the state, the prev"
    );
    let prev = rig.row(&lost.event_id).await.expect("the prev is stored");
    assert!(prev.outlier, "as an outlier");
    let newest = items.last().expect("an item");
    assert_eq!(
        held(&rig, &top, StateEventType::from("org.test.item"), "50").await,
        Some(newest.event_id.clone()),
        "the state has the fetched events"
    );
}
