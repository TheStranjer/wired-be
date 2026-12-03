//! Tests of which joins and invite rejections are made here and which go through another server.

use std::{slice, sync::Arc};

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{
    Signed,
    joining::{call, make_room, path_of, room_action},
    membership, quiet_state,
    restricted::copy_membership,
    signed,
};
use crate::{
    config::Toggle,
    matrix::{
        events::{
            check::Verdict,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        federation::remote_join::{
            join_remote,
            tests::support::{
                ALICE, FakeRoom, Mock, REMOTE, ROOM, Rig, Spec, VERSION, id_of, rig_with,
                signed as sign_event, start_mock,
            },
        },
    },
    models::{
        matrix_event::{self, NewMatrixEvent},
        matrix_invite_room_state::{self, RemoteInvite},
        matrix_partial_state,
        matrix_room_state::{self, StateChange},
    },
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// A federating rig without a rate limit, and its local user Bob, signed in.
async fn world() -> (Rig, Signed) {
    let rig = rig_with(|config| config.rate_limit.enabled = Toggle::new(false)).await;
    let bob = signed(rig.db.pool(), &rig.state, "bob").await;
    (rig, bob)
}

/// Joins Bob to the fake room through a mock that answers `answer`; the mock and the join's ID.
async fn bob_is_in(rig: &Rig, answer: Value) -> (Arc<Mock>, String) {
    let mock = rig.serving(answer).await;
    let joined = join_remote(&rig.state, rig.wish(&[&mock.destination])).await;
    assert_eq!(joined.expect("Bob joins"), ROOM, "the first join");
    let sent = mock
        .seen_with("/send_join/")
        .into_iter()
        .find_map(|seen| seen.body)
        .expect("the join was sent");
    (mock, id_of(&sent))
}

/// Stores the stub of an invite, as an inbound `PUT /v2/invite` keeps it.
async fn keep_stub(rig: &Rig, user_id: &str, sender: &str, event_id: &str) {
    let stub = RemoteInvite {
        room_id: ROOM.to_owned(),
        user_id: user_id.to_owned(),
        sender: sender.to_owned(),
        event_id: event_id.to_owned(),
        invite_room_state: json!([]),
    };
    matrix_invite_room_state::upsert(rig.db.pool(), &stub)
        .await
        .expect("the stub stores");
}

/// Stores an invite of `user_id` by a user of `server` as an outlier, with its stub.
async fn outlier_invite(rig: &Rig, user_id: &str, server: &str) {
    let sender = format!("@host:{server}");
    let event_id = format!("$invite{}", user_id.replace(['@', ':', '.'], "_"));
    let pdu = json!({
        "type": MEMBER,
        "state_key": user_id,
        "sender": sender,
        "room_id": ROOM,
        "content": {"membership": "invite"},
        "origin_server_ts": 1000,
        "depth": 7,
        "prev_events": [],
        "auth_events": [],
    });
    let mut conn = rig.db.pool().acquire().await.expect("a connection");
    let stored = matrix_event::insert(
        &mut conn,
        &NewMatrixEvent {
            event_id: &event_id,
            room_id: ROOM,
            kind: MEMBER,
            state_key: Some(user_id),
            sender: &sender,
            origin_server_ts: 1000,
            depth: 7,
            topological_ordering: 7,
            json: &pdu,
            outlier: true,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        },
    )
    .await
    .expect("the invite stores");
    assert!(stored.is_some(), "the invite is a new event");
    let slot = StateChange {
        kind: MEMBER,
        state_key: user_id,
        event_id: Some(&event_id),
    };
    matrix_room_state::apply_current_state_delta(&mut conn, ROOM, &[slot])
        .await
        .expect("the invite is current");
    drop(conn);
    keep_stub(rig, user_id, &sender, &event_id).await;
}

/// Persists a member event of the founder about `target` after `prev`; returns its ID.
///
/// `target_member` is the target's member event so far, if any.
async fn founder_sets(
    rig: &Rig,
    target: &str,
    membership_value: &str,
    prev: &str,
    target_member: Option<&str>,
) -> String {
    let room = &rig.room;
    let mut auth = vec![
        id_of(&room.create),
        id_of(&room.levels),
        id_of(&room.founder),
    ];
    if membership_value == "invite" {
        auth.push(id_of(&room.rules));
    }
    auth.extend(target_member.map(str::to_owned));
    let prev = prev.to_owned();
    let spec = Spec {
        kind: MEMBER,
        state_key: target,
        sender: ALICE,
        content: json!({"membership": membership_value}),
        depth: 7,
        prev: slice::from_ref(&prev),
        auth: &auth,
    };
    founder_persists(rig, &spec).await
}

/// Signs and persists the founder's event `spec`, which must be accepted; returns its ID.
async fn founder_persists(rig: &Rig, spec: &Spec<'_>) -> String {
    let raw = sign_event(spec, &rig.room.key);
    let pdu = rig
        .matrix()
        .fetcher()
        .verify_pdus(&[raw], VERSION)
        .await
        .expect("the verifier runs")
        .pop()
        .expect("one result")
        .expect("the event verifies");
    let outcome = persist_event(&rig.state, VERSION, &pdu, PersistOptions::default())
        .await
        .expect("the event persists");
    assert!(
        matches!(
            outcome,
            PersistOutcome::Persisted {
                verdict: Verdict::Accepted,
                ..
            }
        ),
        "accepted: {outcome:?}"
    );
    pdu.event_id
}

/// A mock that takes the join of `user_id` after `prev`, answering `answer`.
async fn taking_join(rig: &Rig, user_id: &str, prev: &str, answer: Value) -> Arc<Mock> {
    let mock = start_mock().await;
    let mut template = rig.room.template(user_id);
    template["event"]["prev_events"] = json!([prev]);
    mock.answer_make_join(200, template);
    mock.answer_send_join(200, answer);
    mock
}

/// Makes `mock` take the leave of `user_id`.
fn taking_leave(mock: &Mock, user_id: &str) {
    let template = json!({
        "room_version": "11",
        "event": {
            "room_id": ROOM,
            "type": MEMBER,
            "state_key": user_id,
            "sender": user_id,
            "content": {"membership": "leave"},
            "depth": 8,
            "prev_events": [],
            "auth_events": [],
        },
    });
    mock.answer_path("/make_leave/", 200, template);
    mock.answer_path("/send_leave/", 200, json!({}));
}

/// `POST /rooms/{ROOM}/{verb}` as `who`, which must answer 200.
async fn succeeds(rig: &Rig, verb: &str, who: &Signed) {
    let uri = format!("/v3/rooms/{}/{verb}", path_of(ROOM));
    let (status, answer) = call(&rig.state, "POST", &uri, &who.bearer, &json!({})).await;
    assert_eq!(status, StatusCode::OK, "{verb} answers: {answer}");
}

/// Asserts the membership of `user_id` in the fake room.
async fn assert_membership(rig: &Rig, user_id: &str, expected: &str) {
    assert_eq!(
        membership(&rig.state, ROOM, user_id).await.as_deref(),
        Some(expected),
        "the membership of {user_id}"
    );
}

/// Whether the fake room's state is partial.
async fn is_partial(rig: &Rig) -> bool {
    matrix_partial_state::is_partial(rig.db.pool(), ROOM)
        .await
        .expect("the flag reads")
}

#[tokio::test]
async fn a_banned_user_invited_again_after_the_server_left_joins_through_the_inviter() {
    let (rig, bob) = world().await;
    let (_first, joined) = bob_is_in(&rig, rig.room.good_answer()).await;
    let ban = founder_sets(&rig, &bob.user_id, "ban", &joined, Some(&joined)).await;
    let inviter = taking_join(&rig, &bob.user_id, &ban, rig.room.good_answer()).await;
    outlier_invite(&rig, &bob.user_id, &inviter.destination).await;

    succeeds(&rig, "join", &bob).await;

    assert_eq!(inviter.seen_with("/make_join/").len(), 1, "make_join");
    assert_eq!(inviter.seen_with("/send_join/").len(), 1, "send_join");
    assert_membership(&rig, &bob.user_id, "join").await;
}

#[tokio::test]
async fn in_a_partial_room_an_invited_user_joins_and_rejects_through_the_inviter() {
    let (rig, bob) = world().await;
    let carol = signed(rig.db.pool(), &rig.state, "carol").await;
    let dave = signed(rig.db.pool(), &rig.state, "dave").await;
    let partial = rig.room.partial_answer(&[REMOTE]);
    let (_first, joined) = bob_is_in(&rig, partial.clone()).await;
    let inviter = taking_join(&rig, &carol.user_id, &joined, partial).await;
    taking_leave(&inviter, &dave.user_id);
    outlier_invite(&rig, &carol.user_id, &inviter.destination).await;
    outlier_invite(&rig, &dave.user_id, &inviter.destination).await;

    succeeds(&rig, "leave", &dave).await;
    succeeds(&rig, "join", &carol).await;

    assert_eq!(inviter.seen_with("/send_leave/").len(), 1, "send_leave");
    assert_eq!(inviter.seen_with("/send_join/").len(), 1, "send_join");
    assert_membership(&rig, &dave.user_id, "leave").await;
    assert_membership(&rig, &carol.user_id, "join").await;
    assert_membership(&rig, &bob.user_id, "join").await;
    assert!(is_partial(&rig).await, "the resync is still to run");
}

#[tokio::test]
async fn an_outlier_invite_goes_remote_and_a_complete_room_stays_complete() {
    let (rig, bob) = world().await;
    let carol = signed(rig.db.pool(), &rig.state, "carol").await;
    let dave = signed(rig.db.pool(), &rig.state, "dave").await;
    let (_first, joined) = bob_is_in(&rig, rig.room.good_answer()).await;
    let partial = rig.room.partial_answer(&[REMOTE]);
    let inviter = taking_join(&rig, &carol.user_id, &joined, partial).await;
    taking_leave(&inviter, &dave.user_id);
    outlier_invite(&rig, &carol.user_id, &inviter.destination).await;
    outlier_invite(&rig, &dave.user_id, &inviter.destination).await;

    succeeds(&rig, "leave", &dave).await;
    succeeds(&rig, "join", &carol).await;

    assert_eq!(inviter.seen_with("/send_leave/").len(), 1, "send_leave");
    assert_eq!(inviter.seen_with("/send_join/").len(), 1, "send_join");
    assert_membership(&rig, &carol.user_id, "join").await;
    assert_membership(&rig, &bob.user_id, "join").await;
    assert!(!is_partial(&rig).await, "the state was complete already");
}

/// An invite of `user_id` by the founder, and the template of the join it allows after `prev`.
fn invitation(rig: &Rig, user_id: &str, prev: &str) -> (Value, Value) {
    let room = &rig.room;
    let mut auth = room.join_auth();
    auth.push(id_of(&room.founder));
    let invite = sign_event(
        &Spec {
            kind: MEMBER,
            state_key: user_id,
            sender: ALICE,
            content: json!({"membership": "invite"}),
            depth: 5,
            prev: &[id_of(&room.rules)],
            auth: &auth,
        },
        &room.key,
    );
    let mut join_auth = room.join_auth();
    join_auth.push(id_of(&invite));
    let mut template = room.template(user_id);
    template["event"]["auth_events"] = json!(join_auth);
    template["event"]["prev_events"] = json!([prev]);
    (invite, template)
}

/// A partial answer whose auth chain, but not its state, has `invite`.
fn partial_with_invite(rig: &Rig, invite: &Value) -> Value {
    let mut chain = rig.room.chain();
    chain.push(invite.clone());
    let mut answer = rig.room.partial_answer(&[REMOTE]);
    answer["auth_chain"] = json!(chain);
    answer
}

#[tokio::test]
async fn a_complete_room_takes_a_join_its_auth_events_allow_when_members_are_omitted() {
    let (mut rig, _bob) = world().await;
    rig.room = FakeRoom::with_join_rule("invite");
    let carol = signed(rig.db.pool(), &rig.state, "carol").await;
    let (allowing, template) = invitation(&rig, &rig.user(), &id_of(&rig.room.rules));
    let first = rig.serving(partial_with_invite(&rig, &allowing)).await;
    first.answer_make_join(200, template);
    let joined = join_remote(&rig.state, rig.wish(&[&first.destination])).await;
    assert_eq!(joined.expect("Bob joins"), ROOM, "the first join");
    let bob_join = matrix_room_state::membership_of(rig.db.pool(), ROOM, &rig.user())
        .await
        .expect("reads")
        .expect("a membership")
        .event_id;
    let mut conn = rig.db.pool().acquire().await.expect("a connection");
    matrix_partial_state::finish(&mut conn, ROOM)
        .await
        .expect("the state is complete");
    drop(conn);
    let (carol_invite, carol_template) = invitation(&rig, &carol.user_id, &bob_join);
    let inviter = start_mock().await;
    inviter.answer_make_join(200, carol_template);
    inviter.answer_send_join(200, partial_with_invite(&rig, &carol_invite));
    outlier_invite(&rig, &carol.user_id, &inviter.destination).await;

    succeeds(&rig, "join", &carol).await;

    assert_eq!(inviter.seen_with("/send_join/").len(), 1, "send_join");
    assert_membership(&rig, &carol.user_id, "join").await;
    assert!(!is_partial(&rig).await, "the state was complete already");
}

#[tokio::test]
async fn with_full_state_and_the_invite_in_the_room_join_and_reject_stay_local() {
    let (rig, _bob) = world().await;
    let carol = signed(rig.db.pool(), &rig.state, "carol").await;
    let dave = signed(rig.db.pool(), &rig.state, "dave").await;
    let (resident, joined) = bob_is_in(&rig, rig.room.good_answer()).await;
    let first = founder_sets(&rig, &carol.user_id, "invite", &joined, None).await;
    let second = founder_sets(&rig, &dave.user_id, "invite", &first, None).await;
    keep_stub(&rig, &carol.user_id, ALICE, &first).await;
    keep_stub(&rig, &dave.user_id, ALICE, &second).await;
    let asked = resident.seen().len();

    succeeds(&rig, "join", &carol).await;
    succeeds(&rig, "leave", &dave).await;

    assert_eq!(resident.seen().len(), asked, "no server was asked");
    assert_membership(&rig, &carol.user_id, "join").await;
    assert_membership(&rig, &dave.user_id, "leave").await;
    let left = matrix_room_state::membership_of(rig.db.pool(), ROOM, &dave.user_id)
        .await
        .expect("reads")
        .expect("a membership");
    let event = matrix_event::get(rig.db.pool(), &left.event_id)
        .await
        .expect("reads")
        .expect("the leave is stored");
    assert!(!event.outlier, "the leave is in the room");
}

/// The room the restricted rules of these tests allow.
const SPACE: &str = "!space:remote.example";

/// The founder sets the `kind` state event to `content` after `prev`; returns its ID.
///
/// `levels` is the ID of the power levels in force.
async fn founder_states(
    rig: &Rig,
    (kind, content): (&str, Value),
    levels: &str,
    prev: &str,
) -> String {
    let auth = [
        id_of(&rig.room.create),
        levels.to_owned(),
        id_of(&rig.room.founder),
    ];
    let prev = prev.to_owned();
    let spec = Spec {
        kind,
        state_key: "",
        sender: ALICE,
        content,
        depth: 7,
        prev: slice::from_ref(&prev),
        auth: &auth,
    };
    founder_persists(rig, &spec).await
}

/// Join rules that restrict the room to the members of [`SPACE`].
fn restricted_rules() -> (&'static str, Value) {
    let content = json!({
        "join_rule": "restricted",
        "allow": [{"type": "m.room_membership", "room_id": SPACE}],
    });
    ("m.room.join_rules", content)
}

/// A mock that refuses every join, so a test sees only that it was asked.
async fn refusing_mock() -> Arc<Mock> {
    let mock = start_mock().await;
    mock.answer_make_join(403, json!({"errcode": "M_FORBIDDEN", "error": "no"}));
    mock
}

/// Complement `TestRestrictedRoomsRemoteJoin`: invited again after every local user left.
#[tokio::test]
async fn a_restricted_room_this_server_left_is_joined_through_the_new_inviter() {
    let (rig, bob) = world().await;
    let (_first, joined) = bob_is_in(&rig, rig.room.good_answer()).await;
    let levels = id_of(&rig.room.levels);
    let rules = founder_states(&rig, restricted_rules(), &levels, &joined).await;
    let _kick = founder_sets(&rig, &bob.user_id, "leave", &rules, Some(&joined)).await;
    let inviter = refusing_mock().await;
    outlier_invite(&rig, &bob.user_id, &inviter.destination).await;

    let (status, answer) = room_action(&rig.state, "join", ROOM, &bob).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "the mock refuses: {answer}");
    assert_eq!(inviter.seen_with("/make_join/").len(), 1, "make_join");
}

/// Complement `TestRestrictedRoomsRemoteJoinLocalUser`: only another server can authorise.
#[tokio::test]
async fn a_restricted_join_no_local_user_can_authorise_goes_to_an_inviters_server() {
    let (rig, _bob) = world().await;
    let carol = signed(rig.db.pool(), &rig.state, "carol").await;
    let (_first, joined) = bob_is_in(&rig, rig.room.good_answer()).await;
    let resident = refusing_mock().await;
    let host = format!("@host:{}", resident.destination);
    let content = json!({
        "users": {ALICE: 100, host.as_str(): 100},
        "state_default": 50,
        "invite": 50,
    });
    let old_levels = id_of(&rig.room.levels);
    let change = ("m.room.power_levels", content);
    let levels = founder_states(&rig, change, &old_levels, &joined).await;
    let _rules = founder_states(&rig, restricted_rules(), &levels, &levels).await;
    // The founder's server cannot be reached by a test: only the host may invite.
    sqlx::query("UPDATE matrix_memberships SET membership = 'leave' WHERE user_id = $1")
        .bind(ALICE)
        .execute(rig.db.pool())
        .await
        .map(drop)
        .expect("the founder leaves our copy");
    copy_membership(&rig.state, ROOM, &host).await;
    copy_membership(&rig.state, SPACE, &carol.user_id).await;
    let uri = format!(
        "/v3/rooms/{}/state/m.room.member/{}",
        path_of(ROOM),
        path_of(&carol.user_id)
    );
    let join = json!({"membership": "join"});

    let (put, put_answer) = call(&rig.state, "PUT", &uri, &carol.bearer, &join).await;
    assert_eq!(put, StatusCode::FORBIDDEN, "no remote join: {put_answer}");
    assert!(resident.seen().is_empty(), "nobody was asked");
    let (status, answer) = room_action(&rig.state, "join", ROOM, &carol).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "the mock refuses: {answer}");
    assert_eq!(resident.seen_with("/make_join/").len(), 1, "make_join");
}

#[tokio::test]
async fn a_room_hosted_here_alone_is_joined_and_left_here_after_the_inviter_left() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "res_alone_a").await;
    let bob = signed(db.pool(), &state, "res_alone_b").await;
    let carol = signed(db.pool(), &state, "res_alone_c").await;
    let body = json!({"invite": [bob.user_id, carol.user_id]});
    let room = make_room(&state, &alice, &body).await;
    let (left, parting) = room_action(&state, "leave", &room, &alice).await;
    assert_eq!(left, StatusCode::OK, "the inviter leaves: {parting}");

    let (rejected, refusal) = room_action(&state, "leave", &room, &carol).await;
    assert_eq!(rejected, StatusCode::OK, "carol rejects: {refusal}");
    let (joined, entry) = room_action(&state, "join", &room, &bob).await;

    assert_eq!(joined, StatusCode::OK, "bob joins: {entry}");
    assert_eq!(
        membership(&state, &room, &bob.user_id).await.as_deref(),
        Some("join"),
        "bob is in"
    );
}
