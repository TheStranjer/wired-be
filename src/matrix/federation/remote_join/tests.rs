//! Tests of joining a room on other servers, against mock resident servers.

mod alias;
mod authorised;
mod chain;
mod invited;
mod partial;
mod partial_sync;
mod restricted;
mod retry;
pub(in crate::matrix) mod support;
mod versions;

use std::{collections::BTreeSet, time::Duration};

use serde_json::{Value, json};

use self::support::{
    ALICE, CAROL, FakeRoom, REMOTE, ROOM, Rig, id_of, key_of, rig, rig_with, start_mock,
};
use super::{RemoteJoin, ResolvedAlias, join_remote_within, resolve_alias};
use crate::{
    matrix::{error::MatrixError, federation::fetch::encode},
    models::{matrix_event, matrix_room_state},
};

/// The longest a test waits for a join: a failsafe, never a delay.
const PATIENT: Duration = Duration::from_secs(30);

/// Joins the rig's user through `via`, waiting up to [`PATIENT`].
async fn join(rig: &Rig, via: &[&String]) -> Result<String, MatrixError> {
    join_remote_within(&rig.state, rig.wish(via), PATIENT).await
}

/// How many rows `table` has: `matrix_rooms` or, for any other name, `matrix_events`.
async fn count(rig: &Rig, table: &str) -> i64 {
    let sql = if table == "matrix_rooms" {
        "SELECT count(*) FROM matrix_rooms"
    } else {
        "SELECT count(*) FROM matrix_events"
    };
    sqlx::query_scalar::<_, i64>(sql)
        .fetch_one(rig.db.pool())
        .await
        .expect("the rows count")
}

/// The room's current state as (type, state key, event ID).
async fn current_state(rig: &Rig) -> BTreeSet<(String, String, String)> {
    matrix_room_state::current_state_entries(rig.db.pool(), ROOM)
        .await
        .expect("the current state reads")
        .into_iter()
        .collect()
}

/// A slot of the current state.
fn slot(kind: &str, state_key: &str, event: &Value) -> (String, String, String) {
    (kind.to_owned(), state_key.to_owned(), id_of(event))
}

/// The one `send_join` request of `mock`.
fn only_send_join(mock: &support::Mock) -> support::Seen {
    let mut sent = mock.seen_with("/send_join/");
    assert_eq!(sent.len(), 1, "one send_join");
    sent.remove(0)
}

/// Checks the two requests the mock got, and returns the join event that was sent.
fn assert_requests(rig: &Rig, mock: &support::Mock) -> Value {
    let makes = mock.seen_with("/make_join/");
    assert_eq!(makes.len(), 1, "one make_join");
    assert!(
        makes.iter().all(|seen| seen.method == "GET"
            && seen.uri.ends_with(&format!(
                "/make_join/{}/{}?ver=3&ver=4&ver=5&ver=6&ver=7&ver=8&ver=9&ver=10&ver=11&ver=12",
                encode(ROOM),
                encode(&rig.user())
            ))),
        "make_join offers every version we run: {makes:?}"
    );
    let request = only_send_join(mock);
    let sent = request.body.clone().expect("the join is the body");
    assert_eq!(request.method, "PUT", "send_join is a PUT");
    assert!(
        request.uri.ends_with(&format!(
            "/send_join/{}/{}?omit_members=true",
            encode(ROOM),
            encode(&id_of(&sent))
        )),
        "the path names the room and the event, and asks to omit the members: {}",
        request.uri
    );
    assert_eq!(sent["sender"], json!(rig.user()), "the user joins");
    assert_eq!(
        sent["origin"],
        json!(rig.matrix().signing_key.server_name),
        "from us"
    );
    assert_eq!(
        sent["content"],
        json!({"membership": "join", "displayname": "Bob"}),
        "with the user's profile"
    );
    assert_eq!(
        sent["signatures"][&rig.matrix().signing_key.server_name]
            .as_object()
            .map(serde_json::Map::len),
        Some(1),
        "signed by us"
    );
    sent
}

/// Checks that the room's events are stored as accepted outliers and the join as an ordinary event.
async fn assert_events_stored(rig: &Rig, join_id: &str) {
    for event in rig.room.state() {
        let stored = matrix_event::get(rig.db.pool(), &id_of(&event))
            .await
            .expect("reads")
            .expect("the room's event is stored");
        assert!(stored.outlier, "{} is an outlier", stored.kind);
        assert_eq!(stored.rejected_reason, None, "{} is accepted", stored.kind);
    }
    let stored_join = matrix_event::get(rig.db.pool(), join_id)
        .await
        .expect("reads")
        .expect("the join is stored");
    assert!(!stored_join.outlier, "the join is an ordinary event");
    assert_eq!(stored_join.rejected_reason, None, "and accepted");
}

#[tokio::test]
async fn a_join_stores_the_room_and_makes_the_returned_state_current() {
    let rig = rig().await;
    let mock = rig.serving(rig.room.good_answer()).await;

    let joined = join(&rig, &[&mock.destination]).await.expect("the join");

    assert_eq!(joined, ROOM, "the room ID comes back");
    let sent = assert_requests(&rig, &mock);
    let join_id = id_of(&sent);
    let room = &rig.room;
    let expected: BTreeSet<(String, String, String)> = BTreeSet::from([
        slot("m.room.create", "", &room.create),
        slot("m.room.member", ALICE, &room.founder),
        slot("m.room.power_levels", "", &room.levels),
        slot("m.room.join_rules", "", &room.rules),
        slot("m.room.member", &rig.user(), &sent),
    ]);
    assert_eq!(
        current_state(&rig).await,
        expected,
        "the room's state is the returned state plus the join"
    );
    assert_eq!(
        matrix_room_state::room_version(rig.db.pool(), ROOM)
            .await
            .expect("reads"),
        Some("11".to_owned()),
        "the room is recorded with its version"
    );
    assert!(
        matrix_room_state::is_joined(rig.db.pool(), ROOM, &rig.user())
            .await
            .expect("reads"),
        "the user is joined"
    );
    assert_events_stored(&rig, &join_id).await;
}

#[tokio::test]
async fn our_own_join_is_not_queued_for_the_resident_server() {
    let rig = rig().await;
    let mock = rig.serving(rig.room.good_answer()).await;

    let _joined = join(&rig, &[&mock.destination]).await.expect("the join");

    let queued = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_federation_outbox")
        .fetch_one(rig.db.pool())
        .await
        .expect("the outbox counts");
    assert_eq!(queued, 0, "the resident server sends our join on, not us");
}

#[tokio::test]
async fn a_second_server_is_tried_when_the_first_has_nothing() {
    let rig = rig().await;
    let nothing = start_mock().await;
    let serving = rig.serving(rig.room.good_answer()).await;

    let joined = join(&rig, &[&nothing.destination, &serving.destination])
        .await
        .expect("the second server gives the room");

    assert_eq!(joined, ROOM, "joined");
    assert_eq!(
        nothing.seen().len(),
        1,
        "the first was asked once, for make_join"
    );
    assert_eq!(
        serving.seen_with("/send_join/").len(),
        1,
        "the second took the join"
    );
}

#[tokio::test]
async fn a_server_that_sends_unusable_state_is_skipped() {
    let rig = rig().await;
    let broken = rig
        .serving(json!({"origin": REMOTE, "state": "nonsense"}))
        .await;
    let serving = rig.serving(rig.room.good_answer()).await;

    let joined = join(&rig, &[&broken.destination, &serving.destination])
        .await
        .expect("the second server gives the room");

    assert_eq!(joined, ROOM, "joined");
    assert_eq!(
        broken.seen_with("/send_join/").len(),
        1,
        "the first was tried"
    );
}

#[tokio::test]
async fn an_unsupported_room_version_is_told_to_the_client_at_once() {
    let rig = rig().await;
    let answers = [
        (200, json!({"room_version": "2", "event": {}})),
        (
            400,
            json!({
                "errcode": "M_INCOMPATIBLE_ROOM_VERSION",
                "error": "Your homeserver does not support the features required to join this room",
                "room_version": "2",
            }),
        ),
    ];
    for (status, answer) in answers {
        let old = start_mock().await;
        old.answer_make_join(status, answer);
        let later = rig.serving(rig.room.good_answer()).await;

        let error = join(&rig, &[&old.destination, &later.destination])
            .await
            .expect_err("a room of an unknown version cannot be joined");

        assert_eq!(
            error.errcode, "M_UNSUPPORTED_ROOM_VERSION",
            "errcode for {status}"
        );
        assert_eq!(error.status.as_u16(), 400, "status for {status}");
        assert!(
            later.seen().is_empty(),
            "no other server is asked: the room is the same"
        );
    }
    assert_eq!(count(&rig, "matrix_rooms").await, 0, "nothing is stored");
}

#[tokio::test]
async fn a_refusal_by_the_server_is_told_to_the_client_at_once() {
    let rig = rig().await;
    let strict = start_mock().await;
    strict.answer_make_join(
        403,
        json!({"errcode": "M_FORBIDDEN", "error": "You are not invited to this room"}),
    );
    let later = rig.serving(rig.room.good_answer()).await;

    let error = join(&rig, &[&strict.destination, &later.destination])
        .await
        .expect_err("the server refuses");

    assert_eq!(error.errcode, "M_FORBIDDEN", "errcode");
    assert_eq!(
        error.error, "You are not invited to this room",
        "the server's words"
    );
    assert!(later.seen().is_empty(), "the others would say the same");
}

#[tokio::test]
async fn a_room_over_the_member_cap_is_refused_before_anything_is_stored() {
    let rig = rig_with(|config| config.matrix.max_join_members = 1).await;
    let carol = rig.room.member(CAROL, &rig.room.key);
    let mut state = rig.room.state();
    state.push(carol);
    let mock = rig
        .serving(FakeRoom::answer(&state, &rig.room.chain()))
        .await;

    let error = join(&rig, &[&mock.destination])
        .await
        .expect_err("two members are over a cap of one");

    assert_eq!(error.errcode, "M_FORBIDDEN", "errcode");
    assert_eq!(error.error, "room too large to join", "the reason");
    assert_eq!(count(&rig, "matrix_rooms").await, 0, "no room");
    assert_eq!(count(&rig, "matrix_events").await, 0, "no event");
}

#[tokio::test]
async fn a_room_at_the_member_cap_is_joined() {
    let rig = rig_with(|config| config.matrix.max_join_members = 1).await;
    let mock = rig.serving(rig.room.good_answer()).await;

    let joined = join(&rig, &[&mock.destination])
        .await
        .expect("one member fits");

    assert_eq!(joined, ROOM, "joined");
}

#[tokio::test]
async fn a_forged_state_event_is_dropped_and_the_rest_is_kept() {
    let rig = rig().await;
    let forged = rig.room.topic(&key_of(REMOTE, 9));
    let mut state = rig.room.state();
    state.push(forged.clone());
    let mock = rig
        .serving(FakeRoom::answer(&state, &rig.room.chain()))
        .await;

    let joined = join(&rig, &[&mock.destination]).await.expect("the join");

    assert_eq!(joined, ROOM, "joined");
    let kept = matrix_event::get(rig.db.pool(), &id_of(&forged))
        .await
        .expect("reads");
    assert!(kept.is_none(), "the forged event is not stored");
    assert!(
        current_state(&rig)
            .await
            .iter()
            .all(|(kind, _, _)| kind != "m.room.topic"),
        "and not in the room's state"
    );
    assert_eq!(
        count(&rig, "matrix_events").await,
        5,
        "the four events and the join"
    );
}

#[tokio::test]
async fn a_create_event_that_does_not_verify_aborts_the_join() {
    let rig = rig().await;
    let mut create = rig.room.create.clone();
    create["signatures"] = json!({});
    let state = vec![
        create.clone(),
        rig.room.founder.clone(),
        rig.room.levels.clone(),
        rig.room.rules.clone(),
    ];
    let chain = vec![create, rig.room.founder.clone(), rig.room.levels.clone()];
    let mock = rig.serving(FakeRoom::answer(&state, &chain)).await;

    let error = join(&rig, &[&mock.destination])
        .await
        .expect_err("a room without a verified create event is not joined");

    assert_eq!(error.errcode, "M_NOT_FOUND", "no server gave the room");
    assert_eq!(only_send_join(&mock).method, "PUT", "the join was sent");
    assert_eq!(count(&rig, "matrix_rooms").await, 0, "no room");
    assert_eq!(count(&rig, "matrix_events").await, 0, "no event");
}

#[tokio::test]
async fn a_state_with_no_create_event_aborts_the_join() {
    let rig = rig().await;
    let state = vec![rig.room.founder.clone(), rig.room.levels.clone()];
    let mock = rig.serving(FakeRoom::answer(&state, &[])).await;

    let error = join(&rig, &[&mock.destination])
        .await
        .expect_err("no create");

    assert_eq!(error.errcode, "M_NOT_FOUND", "no server gave the room");
    assert_eq!(count(&rig, "matrix_events").await, 0, "no event");
}

#[tokio::test]
async fn an_event_in_the_answer_that_is_not_our_join_aborts_the_join() {
    let rig = rig().await;
    let mut answer = rig.room.good_answer();
    answer["event"] = rig.room.topic(&rig.room.key);
    let mock = rig.serving(answer).await;

    let error = join(&rig, &[&mock.destination])
        .await
        .expect_err("not our join");

    assert_eq!(error.errcode, "M_NOT_FOUND", "no server gave the room");
    assert_eq!(count(&rig, "matrix_events").await, 0, "no event");
}

#[tokio::test]
async fn the_join_a_server_sends_back_is_the_one_stored() {
    let rig = rig().await;
    let mock = rig.serving(rig.room.good_answer()).await;
    mock.echo_the_join();

    let joined = join(&rig, &[&mock.destination]).await.expect("the join");

    assert_eq!(joined, ROOM, "joined");
    let sent = only_send_join(&mock).body.expect("a body");
    let stored = matrix_event::get(rig.db.pool(), &id_of(&sent))
        .await
        .expect("reads")
        .expect("the join is stored");
    assert_eq!(stored.json, sent, "the echoed event, which has our ID");
}

#[tokio::test]
async fn a_join_the_room_rules_refuse_is_forbidden() {
    let mut rig = rig().await;
    rig.room = FakeRoom::with_join_rule("invite");
    let mock = rig.serving(rig.room.good_answer()).await;

    let error = join(&rig, &[&mock.destination])
        .await
        .expect_err("an invite-only room needs an invite");

    assert_eq!(error.errcode, "M_FORBIDDEN", "errcode");
    assert!(
        !matrix_room_state::is_joined(rig.db.pool(), ROOM, &rig.user())
            .await
            .expect("reads"),
        "the user is not joined"
    );
}

#[tokio::test]
async fn joining_again_is_not_an_error() {
    let rig = rig().await;
    let mock = rig.serving(rig.room.good_answer()).await;
    let first = join(&rig, &[&mock.destination]).await.expect("the join");
    let events = count(&rig, "matrix_events").await;

    let second = join(&rig, &[&mock.destination])
        .await
        .expect("the join again");

    assert_eq!(
        (first, second),
        (ROOM.to_owned(), ROOM.to_owned()),
        "joined twice"
    );
    assert_eq!(
        count(&rig, "matrix_events").await,
        events,
        "nothing is stored twice"
    );
}

#[tokio::test]
async fn no_server_with_the_room_is_not_found() {
    let rig = rig().await;
    let first = start_mock().await;
    let second = start_mock().await;

    let error = join(&rig, &[&first.destination, &second.destination])
        .await
        .expect_err("nobody has the room");

    assert_eq!(error.status.as_u16(), 404, "status");
    assert_eq!(error.errcode, "M_NOT_FOUND", "errcode");
    assert_eq!(
        first.seen().len() + second.seen().len(),
        2,
        "each was asked once"
    );
}

#[tokio::test]
async fn nothing_is_sent_while_federation_is_off() {
    let rig = rig_with(|config| config.matrix.federation = false.into()).await;
    let mock = rig.serving(rig.room.good_answer()).await;

    let error = join(&rig, &[&mock.destination])
        .await
        .expect_err("federation is off");

    assert_eq!(error.errcode, "M_NOT_FOUND", "the room cannot be found");
    assert!(mock.seen().is_empty(), "nothing was sent");
}

#[tokio::test]
async fn a_join_that_outlasts_the_wait_goes_on_as_a_job_and_a_retry_shares_it() {
    let rig = rig().await;
    let mock = rig.serving(rig.room.good_answer()).await;

    let early = join_remote_within(&rig.state, rig.wish(&[&mock.destination]), Duration::ZERO)
        .await
        .expect_err("a join does not end in no time");
    let retry = join(&rig, &[&mock.destination])
        .await
        .expect("the retry waits for the job");

    assert_eq!(early.errcode, "M_UNKNOWN", "errcode");
    assert_eq!(
        early.error, "join still in progress, try again",
        "the message"
    );
    assert_eq!(retry, ROOM, "the retry gets the room");
    assert_eq!(
        mock.seen_with("/make_join/").len(),
        1,
        "one job served both"
    );
}

#[tokio::test]
async fn an_alias_is_looked_up_on_its_server() {
    let rig = rig().await;
    let mock = start_mock().await;
    mock.answer_directory(
        200,
        json!({"room_id": ROOM, "servers": [REMOTE, "other.example", 7]}),
    );

    let resolved = resolve_alias(rig.matrix(), "#room:remote.example", &mock.destination)
        .await
        .expect("the alias resolves");

    assert_eq!(
        resolved,
        ResolvedAlias {
            room_id: ROOM.to_owned(),
            servers: vec![REMOTE.to_owned(), "other.example".to_owned()],
        },
        "the room and the servers that are names"
    );
    let asked = mock.seen_with("/query/directory");
    assert_eq!(asked.len(), 1, "one query");
    assert!(
        asked.iter().all(|seen| seen.method == "GET"
            && seen.uri.ends_with("?room_alias=%23room%3Aremote.example")),
        "the alias is in the query: {asked:?}"
    );
}

#[tokio::test]
async fn an_alias_nobody_holds_or_that_names_no_room_is_not_found() {
    let rig = rig().await;
    let mock = start_mock().await;

    let unknown = resolve_alias(rig.matrix(), "#gone:remote.example", &mock.destination)
        .await
        .expect_err("the server has no such alias");
    mock.answer_directory(200, json!({"room_id": "not a room id", "servers": []}));
    let nonsense = resolve_alias(rig.matrix(), "#odd:remote.example", &mock.destination)
        .await
        .expect_err("the answer names no room");

    assert_eq!(unknown.errcode, "M_NOT_FOUND", "unknown alias");
    assert_eq!(nonsense.errcode, "M_NOT_FOUND", "unusable answer");
}

/// A wish with the given `via`, alias server and room ID.
fn wish_for(via: &[&str], alias_server: Option<&str>, room_id: &str) -> RemoteJoin {
    RemoteJoin {
        user_id: "@bob:ours.test".to_owned(),
        room_id: room_id.to_owned(),
        via: via.iter().map(|server| (*server).to_owned()).collect(),
        alias_server: alias_server.map(str::to_owned),
        named_by_client: false,
        content: serde_json::Map::new(),
    }
}

#[test]
fn candidates_are_via_then_the_alias_server_then_the_room_server() {
    let wish = wish_for(&["a.test", "b.test"], Some("alias.test"), "!room:room.test");

    assert_eq!(
        wish.candidate_servers("ours.test"),
        ["a.test", "b.test", "alias.test", "room.test"],
        "in that order"
    );
}

#[test]
fn candidates_have_no_repeats_no_blanks_and_not_our_own_server() {
    let wish = wish_for(
        &["a.test", "ours.test", "", "a.test"],
        Some("a.test"),
        "!room:ours.test",
    );

    assert_eq!(
        wish.candidate_servers("ours.test"),
        ["a.test"],
        "only a.test"
    );
}

#[test]
fn a_room_id_without_a_server_adds_no_candidate() {
    let wish = wish_for(&["a.test"], None, "!oMeWhAtHaShLiKe");

    assert_eq!(wish.candidate_servers("ours.test"), ["a.test"], "just via");
}
