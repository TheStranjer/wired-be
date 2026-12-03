//! Tests of how a gap before a received PDU is asked for: events in between, then the state.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use ruma::events::StateEventType;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{
    MEMBER, state_before,
    support::{ALICE, BOB, MESSAGE, ROOM, Rig, Spec, event, persist_accepted, raw},
};
use crate::{
    matrix::{client::sync::router, events::builder::Pdu},
    models::{
        matrix_account, matrix_device,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    test_fixtures::local_user,
};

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

/// The event the state before `pdu` holds for `kind` and `state_key`.
async fn held(rig: &Rig, pdu: &Pdu, kind: StateEventType, state_key: &str) -> Option<String> {
    let before = state_before(rig, pdu).await.expect("a state is stored");
    before
        .get(&(kind, state_key.to_owned()))
        .map(|id| id.as_str().to_owned())
}

/// The answer of an initial `/sync` of the room's local user.
async fn sync_of_local(rig: &Rig) -> Value {
    let pool = &rig.state.db;
    let account = local_user(pool, "local").await;
    let wrote = matrix_account::insert_new(pool, account.id, "local")
        .await
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
    let app = create_app(
        pool,
        &NewOauthApp {
            client_name: "matrix-client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("the app inserts");
    let token = create_token(
        pool,
        &NewToken {
            user_id: Some(account.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("the token inserts");
    let _device = matrix_device::upsert(pool, account.id, "DEVICE1", None)
        .await
        .expect("the device inserts");
    let bound = matrix_device::bind_token(pool, account.id, "DEVICE1", token.id)
        .await
        .expect("the token binds");
    assert!(bound, "the token was bound");
    let request = Request::get("/_matrix/client/v3/sync")
        .header(AUTHORIZATION, format!("Bearer {}", token.token))
        .body(Body::empty())
        .expect("the request is valid");
    let response = Router::new()
        .nest("/_matrix/client", router())
        .with_state(rig.state.clone())
        .oneshot(request)
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK, "sync answers");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body collects")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("the answer is JSON")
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

/// A missing event with bad JSON is dropped, and the PDU is accepted on the fetched state.
#[tokio::test]
async fn a_pdu_after_a_dropped_bad_event_is_accepted_and_synced() {
    let rig = Rig::new().await;
    let lost = rig.message("lost", &[&rig.room.bob_join]);
    let top = rig.message("top", &[&lost]);
    let mut bad = raw(&lost);
    bad["content"]["bad_val"] = json!(1.1);
    rig.serve_missing_raw(&[bad]);
    rig.serve_state_ids(&lost, &setup_state(&rig), &[]);

    let outcome = rig.handle(&top).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
    assert!(
        rig.row(&lost.event_id).await.is_none(),
        "the bad event is not stored"
    );
    assert_eq!(
        methods(&rig),
        ["POST", "GET", "GET"],
        "missing events, state ids, the prev"
    );
    let synced = sync_of_local(&rig).await;
    let timeline = synced["rooms"]["join"][ROOM]["timeline"]["events"]
        .as_array()
        .expect("a timeline");
    assert!(
        timeline
            .iter()
            .any(|item| item["event_id"] == json!(top.event_id)),
        "the PDU is in /sync: {synced}"
    );
}

/// A missing event that cannot be persisted does not stop the state being asked for.
#[tokio::test]
async fn a_pdu_after_an_event_that_cannot_be_persisted_gets_the_state() {
    let rig = Rig::new().await;
    let lost = rig.message("lost", &[&rig.room.bob_join]);
    let pulled = rig.message("pulled", &[&lost]);
    let top = rig.message("top", &[&pulled]);
    rig.serve_missing(&[&pulled]);
    rig.serve_state_ids(&pulled, &setup_state(&rig), &[]);

    let outcome = rig.handle(&top).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
    assert!(
        rig.row(&pulled.event_id).await.is_none(),
        "the fetched event had no state, so it is not stored"
    );
    assert!(rig.row(&top.event_id).await.is_some(), "the PDU is stored");
    assert_eq!(
        methods(&rig),
        ["POST", "GET", "GET", "GET"],
        "missing events, the refused state, the state at the PDU's prev, that prev"
    );
}

/// A PDU is refused when the state at its missing prev cannot be fetched.
#[tokio::test]
async fn a_pdu_whose_state_cannot_be_fetched_is_refused() {
    let rig = Rig::new().await;
    let lost = rig.message("lost", &[&rig.room.bob_join]);
    let top = rig.message("top", &[&lost]);
    let mut bad = raw(&lost);
    bad["content"]["bad_val"] = json!(1.1);
    rig.serve_missing_raw(&[bad]);

    let outcome = rig.handle(&top).await;

    let reason = outcome.result.expect_err("there is no state");
    assert!(
        reason.contains("could not fetch the room state"),
        "the reason: {reason}"
    );
    assert!(
        rig.row(&top.event_id).await.is_none(),
        "the PDU is not stored"
    );
    assert_eq!(methods(&rig), ["POST", "GET"], "state ids was asked for");
}

/// A missing prev that is a state event is fetched and is part of the state before the PDU.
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
    rig.serve_missing(&[]);
    rig.serve_state_ids(&renamed, &setup_state(&rig), &[]);
    rig.serve_event(&renamed);

    let outcome = rig.handle(&top).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
    let prev = rig
        .row(&renamed.event_id)
        .await
        .expect("the prev is stored");
    assert!(prev.outlier, "as an outlier");
    assert_eq!(
        held(&rig, &top, StateEventType::RoomMember, ALICE).await,
        Some(renamed.event_id.clone()),
        "the state before the PDU is the state after its prev"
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

/// An auth event that cannot be fetched leaves out what depends on it, not the PDU.
#[tokio::test]
async fn a_failed_auth_event_drops_its_dependents_and_the_pdu_is_judged_on_the_rest() {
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
    rig.serve_missing(&[]);
    rig.serve_state_ids(&lost, &state, &[&first]);
    rig.serve_event(&second);

    let outcome = rig.handle(&top).await;

    assert_eq!(outcome.result, Ok(()), "accepted: Alice is still joined");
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

/// A PDU whose sender's membership was dropped from the fetched state is rejected.
#[tokio::test]
async fn a_pdu_the_remaining_state_does_not_allow_is_rejected() {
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
    rig.serve_missing(&[]);
    rig.serve_state_ids(&lost, &state, &[&first]);
    rig.serve_event(&second);

    let outcome = rig.handle(&top).await;

    assert!(outcome.result.is_err(), "Alice is not in the state");
    let row = rig.row(&top.event_id).await.expect("stored");
    assert!(row.rejected_reason.is_some(), "as rejected");
    assert!(
        rig.row(&second.event_id).await.is_none(),
        "the dependent event is not stored"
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
    rig.serve_missing(&[]);
    rig.serve_state_ids(&lost, &state, &[]);
    rig.serve_event(&topic);

    let outcome = rig.handle(&top).await;

    assert_eq!(outcome.result, Ok(()), "accepted without the topic");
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
    rig.serve_missing(&[]);
    rig.serve_state_ids(&lost, &state, &[]);
    rig.serve_state(&lost, &state);
    rig.serve_event(&lost);

    let outcome = rig.handle(&top).await;

    assert_eq!(outcome.result, Ok(()), "accepted");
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
