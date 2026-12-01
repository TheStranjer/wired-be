//! Tests of the `unsigned` fields read from the state groups.

use ruma::{EventId, events::StateEventType};

use super::*;
use crate::{
    matrix::state::StateMap,
    models::matrix_state_group::{set_event_state, store_delta},
};

/// The viewer of most tests.
const ALICE: &str = "@alice:example.test";
/// The user who joins after some events.
const BOB: &str = "@bob:example.test";

/// The ID of the event named `name`.
fn id(name: &str) -> String {
    format!("${name}:example.test")
}

/// Stores the event `name` of `ROOM` and returns its row.
async fn insert(
    pool: &PgPool,
    name: &str,
    kind: &str,
    state_key: Option<&str>,
    content: Value,
) -> MatrixEvent {
    let event_id = id(name);
    let pdu = json!({
        "type": kind,
        "room_id": ROOM,
        "sender": ALICE,
        "state_key": state_key,
        "origin_server_ts": 1_700_000_000_000_i64,
        "content": content,
    });
    let new = NewMatrixEvent {
        event_id: &event_id,
        room_id: ROOM,
        kind,
        state_key,
        sender: ALICE,
        origin_server_ts: 1_700_000_000_000,
        depth: 1,
        topological_ordering: 1,
        json: &pdu,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut conn = pool.acquire().await.expect("a connection");
    matrix_event::insert(&mut conn, &new)
        .await
        .expect("the event inserts")
        .expect("the event is new")
}

/// Stores the group that adds the member events `members` (user, event name) to `prev`.
async fn group(pool: &PgPool, prev: Option<i64>, members: &[(&str, &str)]) -> i64 {
    let changes: StateMap = members
        .iter()
        .map(|(user, name)| {
            (
                (StateEventType::RoomMember, (*user).to_owned()),
                EventId::parse(id(name)).expect("a valid event id"),
            )
        })
        .collect();
    let mut conn = pool.acquire().await.expect("a connection");
    store_delta(&mut conn, ROOM, prev, &changes)
        .await
        .expect("the group stores")
}

/// Records the groups around the event `name`.
async fn record(pool: &PgPool, name: &str, before: i64, after: i64) {
    set_event_state(pool, &id(name), before, after)
        .await
        .expect("state records");
}

/// The member event content of a join, with `displayname`.
fn joined(displayname: &str) -> Value {
    json!({"membership": "join", "displayname": displayname})
}

/// The `unsigned` of the rendered event `name`.
fn unsigned<'a>(rendered: &'a [Value], name: &str) -> &'a Value {
    let wanted = id(name);
    &rendered
        .iter()
        .find(|event| event["event_id"] == wanted.as_str())
        .expect("the event is rendered")["unsigned"]
}

#[tokio::test]
async fn a_renamed_member_carries_the_replaced_member_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    room(db.pool(), ROOM, "11").await;
    let join = insert(
        db.pool(),
        "join",
        "m.room.member",
        Some(ALICE),
        joined("Alice"),
    )
    .await;
    let rename = insert(
        db.pool(),
        "rename",
        "m.room.member",
        Some(ALICE),
        joined("Alicia"),
    )
    .await;
    let empty = group(db.pool(), None, &[]).await;
    let joined_state = group(db.pool(), Some(empty), &[(ALICE, "join")]).await;
    let renamed_state = group(db.pool(), Some(joined_state), &[(ALICE, "rename")]).await;
    record(db.pool(), "join", empty, joined_state).await;
    record(db.pool(), "rename", joined_state, renamed_state).await;
    let mut conn = db.pool().acquire().await.expect("a connection");

    let rendered = render_events(&mut conn, viewer(None), &[join, rename], NOW)
        .await
        .expect("renders");

    let first = unsigned(&rendered, "join");
    assert!(first.get("prev_content").is_none(), "nothing was replaced");
    assert!(
        first.get("replaces_state").is_none(),
        "nothing was replaced"
    );
    assert!(first.get("prev_sender").is_none(), "nothing was replaced");
    let second = unsigned(&rendered, "rename");
    assert_eq!(
        second["prev_content"],
        joined("Alice"),
        "the content of the replaced member event"
    );
    assert_eq!(second["prev_sender"], ALICE, "the replaced event's sender");
    assert_eq!(
        second["replaces_state"],
        id("join").as_str(),
        "the replaced event's id"
    );
}

#[tokio::test]
async fn a_user_who_joins_later_sees_leave_then_join() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    room(db.pool(), ROOM, "11").await;
    let created = insert(
        db.pool(),
        "ajoin",
        "m.room.member",
        Some(ALICE),
        joined("Alice"),
    )
    .await;
    let before_join = insert(db.pool(), "early", "m.room.message", None, json!({})).await;
    let bob_join = insert(
        db.pool(),
        "bjoin",
        "m.room.member",
        Some(BOB),
        joined("Bob"),
    )
    .await;
    let after_join = insert(db.pool(), "late", "m.room.message", None, json!({})).await;
    let empty = group(db.pool(), None, &[]).await;
    let alice_in = group(db.pool(), Some(empty), &[(ALICE, "ajoin")]).await;
    let both_in = group(db.pool(), Some(alice_in), &[(BOB, "bjoin")]).await;
    record(db.pool(), "ajoin", empty, alice_in).await;
    record(db.pool(), "early", alice_in, alice_in).await;
    record(db.pool(), "bjoin", alice_in, both_in).await;
    record(db.pool(), "late", both_in, both_in).await;
    let viewer_bob = Viewer {
        user_id: BOB,
        device_id: None,
    };
    let mut conn = db.pool().acquire().await.expect("a connection");

    let rendered = render_events(
        &mut conn,
        viewer_bob,
        &[created, before_join, bob_join, after_join],
        NOW,
    )
    .await
    .expect("renders");

    assert_eq!(
        unsigned(&rendered, "ajoin")["membership"],
        "leave",
        "the state before Alice's join has no member event of Bob"
    );
    assert_eq!(
        unsigned(&rendered, "early")["membership"],
        "leave",
        "before"
    );
    assert_eq!(
        unsigned(&rendered, "bjoin")["membership"],
        "join",
        "the user's own member event shows the state after it"
    );
    assert_eq!(unsigned(&rendered, "late")["membership"], "join", "after");
}

#[tokio::test]
async fn an_event_without_recorded_state_has_neither_membership_nor_previous() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    room(db.pool(), ROOM, "11").await;
    let topic = insert(
        db.pool(),
        "topic",
        "m.room.topic",
        Some(""),
        json!({"topic": "t"}),
    )
    .await;
    let mut conn = db.pool().acquire().await.expect("a connection");

    let rendered = render_events(&mut conn, viewer(None), &[topic], NOW)
        .await
        .expect("renders");

    let shown = unsigned(&rendered, "topic");
    assert!(shown.get("membership").is_none(), "no state, no membership");
    assert!(
        shown.get("replaces_state").is_none(),
        "no state, no previous"
    );
}

#[tokio::test]
async fn a_redacted_state_event_keeps_membership_and_a_redacted_prev_content() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    room(db.pool(), ROOM, "11").await;
    let join = insert(
        db.pool(),
        "join",
        "m.room.member",
        Some(ALICE),
        joined("Alice"),
    )
    .await;
    let mut rename = insert(
        db.pool(),
        "rename",
        "m.room.member",
        Some(ALICE),
        joined("Alicia"),
    )
    .await;
    let _redaction = redaction(db.pool(), ROOM, "$redaction").await;
    rename.redacted_by = Some("$redaction".to_owned());
    let empty = group(db.pool(), None, &[]).await;
    let joined_state = group(db.pool(), Some(empty), &[(ALICE, "join")]).await;
    let renamed_state = group(db.pool(), Some(joined_state), &[(ALICE, "rename")]).await;
    record(db.pool(), "join", empty, joined_state).await;
    record(db.pool(), "rename", joined_state, renamed_state).await;
    let mut conn = db.pool().acquire().await.expect("a connection");

    let rendered = render_events(&mut conn, viewer(None), &[join, rename], NOW)
        .await
        .expect("renders");

    let shown = unsigned(&rendered, "rename");
    assert_eq!(shown["membership"], "join", "the membership is kept");
    assert_eq!(
        shown["prev_content"],
        json!({"membership": "join"}),
        "the replaced content is redacted as the event is"
    );
    assert_eq!(
        shown["replaces_state"],
        id("join").as_str(),
        "the replaced event's id is kept"
    );
    assert_eq!(
        shown["redacted_because"]["event_id"], "$redaction",
        "the redaction is named"
    );
}
