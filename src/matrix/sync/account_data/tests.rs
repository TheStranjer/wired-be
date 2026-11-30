//! Tests of account data storage, tags and the `/sync` change stream.

use std::{sync::Arc, time::Duration};

use tokio::time::timeout;

use super::*;
use crate::{
    config::Config,
    matrix::{
        state_handle::MatrixState,
        sync::{
            notifier::WakeReason,
            token::{StreamPositions, StreamToken},
        },
    },
    test_support::app_state,
};

/// The user the tests write for.
const ALICE: &str = "@alice:test";
/// Another user, whose data must stay out of Alice's.
const BOB: &str = "@bob:test";
/// A room the tests write in.
const ROOM: &str = "!room:test";
/// A second room.
const OTHER_ROOM: &str = "!other:test";
/// The wait a waiter that should be woken is given: a failsafe only.
const LONG: Duration = Duration::from_secs(60);
/// The real-time ceiling on a test that waits for a wakeup to arrive.
const FAILSAFE: Duration = Duration::from_secs(30);

/// A state over `pool` that runs Matrix, so writes notify.
async fn matrix_app(pool: &PgPool) -> AppState {
    let config = Config::for_tests();
    let http = app_state(pool).http_client;
    let matrix = MatrixState::load(pool, &config.matrix, &http)
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..app_state(pool)
    }
}

/// The key of `user`'s global entry of `event_type`.
const fn global<'a>(user: &'a str, event_type: &'a str) -> AccountDataKey<'a> {
    AccountDataKey {
        user_id: user,
        room_id: None,
        event_type,
    }
}

/// The key of `user`'s entry of `event_type` in `room`.
const fn in_room<'a>(user: &'a str, room: &'a str, event_type: &'a str) -> AccountDataKey<'a> {
    AccountDataKey {
        user_id: user,
        room_id: Some(room),
        event_type,
    }
}

/// An account data event as `/sync` carries it.
fn event(event_type: &str, content: &Value) -> Value {
    json!({ "type": event_type, "content": content })
}

/// Parks a wait for `ALICE` on the state's notifier and returns once it waits.
async fn parked(state: &AppState) -> tokio::task::JoinHandle<WakeReason> {
    let notifier = state
        .matrix
        .as_ref()
        .expect("the state runs Matrix")
        .notifier
        .clone();
    let waiter = tokio::spawn(async move { notifier.wait_for_change(ALICE, &[], LONG).await });
    tokio::task::yield_now().await;
    waiter
}

#[tokio::test]
async fn an_entry_is_stored_and_read_back() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let key = global(ALICE, "m.direct");

    let before = stored_content(db.pool(), &key).await.unwrap();
    assert_eq!(before, None, "nothing is stored before the first write");

    let content = json!({ "@bob:test": ["!room:test"] });
    set_account_data(&state, &key, &content).await.unwrap();

    let after = stored_content(db.pool(), &key).await.unwrap();
    assert_eq!(after, Some(content), "the content is read back");
}

#[tokio::test]
async fn a_second_write_replaces_the_content() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let key = global(ALICE, "org.example.setting");

    set_account_data(&state, &key, &json!({ "a": 1 }))
        .await
        .unwrap();
    set_account_data(&state, &key, &json!({ "b": 2 }))
        .await
        .unwrap();

    let stored = stored_content(db.pool(), &key).await.unwrap();
    assert_eq!(stored, Some(json!({ "b": 2 })), "the newest write wins");
}

#[tokio::test]
async fn global_room_and_user_entries_are_separate() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let event_type = "org.example.shared";
    let entries = [
        (global(ALICE, event_type), json!({ "where": "global" })),
        (in_room(ALICE, ROOM, event_type), json!({ "where": "room" })),
        (
            in_room(ALICE, OTHER_ROOM, event_type),
            json!({ "where": "other room" }),
        ),
        (global(BOB, event_type), json!({ "where": "bob" })),
    ];
    for (key, content) in &entries {
        set_account_data(&state, key, content).await.unwrap();
    }

    for (key, content) in &entries {
        let stored = stored_content(db.pool(), key).await.unwrap();
        assert_eq!(stored.as_ref(), Some(content), "entry {key:?}");
    }
}

#[tokio::test]
async fn changes_since_a_position_are_split_into_global_and_rooms() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let direct = json!({ "@bob:test": [ROOM] });
    let fully = json!({ "event_id": "$read" });
    let note = json!({ "note": true });
    set_account_data(&state, &global(ALICE, "m.direct"), &direct)
        .await
        .unwrap();
    set_account_data(&state, &in_room(ALICE, ROOM, "m.fully_read"), &fully)
        .await
        .unwrap();
    set_account_data(&state, &in_room(ALICE, ROOM, "org.example.note"), &note)
        .await
        .unwrap();
    set_account_data(&state, &global(BOB, "m.direct"), &json!({}))
        .await
        .unwrap();

    let changes = account_data_since(db.pool(), ALICE, 0).await.unwrap();

    assert_eq!(
        changes.global,
        vec![event("m.direct", &direct)],
        "global events"
    );
    let in_order = [
        event("m.fully_read", &fully),
        event("org.example.note", &note),
    ];
    assert_eq!(
        changes.per_room.get(ROOM).map(Vec::as_slice),
        Some(in_order.as_slice()),
        "the room's events, oldest first"
    );
    assert_eq!(changes.per_room.len(), 1, "only rooms with changes appear");
    assert!(changes.position > 0, "the position is a real stream id");
}

#[tokio::test]
async fn only_newer_changes_are_returned() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let first = json!({ "n": 1 });
    set_account_data(&state, &global(ALICE, "org.example.one"), &first)
        .await
        .unwrap();
    set_account_data(
        &state,
        &global(ALICE, "org.example.two"),
        &json!({ "n": 2 }),
    )
    .await
    .unwrap();
    let seen = account_data_since(db.pool(), ALICE, 0).await.unwrap();

    let quiet = account_data_since(db.pool(), ALICE, seen.position)
        .await
        .unwrap();
    assert!(
        quiet.global.is_empty(),
        "nothing changed after the position"
    );
    assert!(quiet.per_room.is_empty(), "no room changed either");
    assert_eq!(quiet.position, seen.position, "the position holds still");

    let updated = json!({ "n": 3 });
    set_account_data(&state, &global(ALICE, "org.example.two"), &updated)
        .await
        .unwrap();
    let room_note = json!({ "r": 1 });
    set_account_data(&state, &in_room(ALICE, ROOM, "org.example.r"), &room_note)
        .await
        .unwrap();
    let news = account_data_since(db.pool(), ALICE, seen.position)
        .await
        .unwrap();

    assert_eq!(
        news.global,
        vec![event("org.example.two", &updated)],
        "only the rewritten entry, with its new content"
    );
    let new_room = [event("org.example.r", &room_note)];
    assert_eq!(
        news.per_room.get(ROOM).map(Vec::as_slice),
        Some(new_room.as_slice()),
        "and the new room entry"
    );
    assert!(news.position > seen.position, "the position advanced");
}

#[tokio::test]
async fn a_huge_since_returns_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    set_account_data(&state, &global(ALICE, "m.direct"), &json!({}))
        .await
        .unwrap();

    let changes = account_data_since(db.pool(), ALICE, u64::MAX)
        .await
        .unwrap();

    assert!(changes.global.is_empty(), "nothing is that new");
    assert_eq!(changes.position, u64::MAX, "the position is the one given");
}

#[tokio::test]
async fn the_stream_position_comes_from_account_data() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let empty = StreamPositions::current(db.pool()).await.unwrap();
    assert_eq!(empty, StreamToken::default(), "no data, no position");

    set_account_data(&state, &global(ALICE, "m.direct"), &json!({}))
        .await
        .unwrap();
    set_account_data(&state, &global(BOB, "m.direct"), &json!({}))
        .await
        .unwrap();

    let current = StreamPositions::current(db.pool()).await.unwrap();
    let bob = account_data_since(db.pool(), BOB, 0).await.unwrap();
    assert_eq!(
        current.account_data, bob.position,
        "the stream position is the newest entry's"
    );
    assert_eq!(
        StreamToken {
            account_data: 0,
            ..current
        },
        StreamToken::default(),
        "no other stream moved"
    );
}

#[tokio::test]
async fn a_write_wakes_the_users_waiter() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let waiter = parked(&state).await;

    set_account_data(&state, &global(ALICE, "m.direct"), &json!({}))
        .await
        .unwrap();

    let reason = timeout(FAILSAFE, waiter).await.unwrap().unwrap();
    assert_eq!(reason, WakeReason::Woken, "the write woke the waiter");
}

#[tokio::test]
async fn a_tag_change_wakes_the_users_waiter() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let waiter = parked(&state).await;

    update_tags(&state, ALICE, ROOM, |tags| {
        let _previous = tags.insert("m.favourite".to_owned(), json!({}));
    })
    .await
    .unwrap();

    let reason = timeout(FAILSAFE, waiter).await.unwrap().unwrap();
    assert_eq!(reason, WakeReason::Woken, "the tag change woke the waiter");
}

#[tokio::test]
async fn tags_are_stored_as_the_rooms_m_tag_entry() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    update_tags(&state, ALICE, ROOM, |tags| {
        let _previous = tags.insert("u.work".to_owned(), json!({ "order": 0.25 }));
    })
    .await
    .unwrap();

    let stored = stored_content(db.pool(), &in_room(ALICE, ROOM, TAG_TYPE))
        .await
        .unwrap();
    assert_eq!(
        stored,
        Some(json!({ "tags": { "u.work": { "order": 0.25 } } })),
        "the tag is the room's m.tag content"
    );
}

#[tokio::test]
async fn tags_accumulate_and_are_removed_one_by_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    update_tags(&state, ALICE, ROOM, |tags| {
        let _previous = tags.insert("m.favourite".to_owned(), json!({}));
    })
    .await
    .unwrap();
    update_tags(&state, ALICE, ROOM, |tags| {
        let _previous = tags.insert("u.work".to_owned(), json!({ "order": 0.5 }));
    })
    .await
    .unwrap();

    update_tags(&state, ALICE, ROOM, |tags| {
        let _removed = tags.remove("m.favourite");
    })
    .await
    .unwrap();

    let stored = stored_content(db.pool(), &in_room(ALICE, ROOM, TAG_TYPE))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored,
        json!({ "tags": { "u.work": { "order": 0.5 } } }),
        "only the removed tag is gone"
    );
}

#[tokio::test]
async fn concurrent_tag_changes_both_survive() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let (left, right) = tokio::join!(
        update_tags(&state, ALICE, ROOM, |tags| {
            let _previous = tags.insert("u.left".to_owned(), json!({}));
        }),
        update_tags(&state, ALICE, ROOM, |tags| {
            let _previous = tags.insert("u.right".to_owned(), json!({}));
        }),
    );
    left.unwrap();
    right.unwrap();

    let stored = stored_content(db.pool(), &in_room(ALICE, ROOM, TAG_TYPE))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tags_of(&stored).len(),
        2,
        "neither client's tag was lost: {stored}"
    );
}

#[test]
fn tags_of_reads_only_an_object_of_tags() {
    assert!(tags_of(&json!({})).is_empty(), "no tags key");
    assert!(
        tags_of(&json!({ "tags": "nope" })).is_empty(),
        "a tags value that is not an object"
    );
    assert_eq!(tags_of(&json!({ "tags": { "a": {} } })).len(), 1, "one tag");
}
