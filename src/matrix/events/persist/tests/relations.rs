//! Tests of the relation index [`persist_event`] keeps.

use super::*;
use crate::models::matrix_event_relation::{self, EventRelation};

/// The relation recorded for `pdu`, if any.
async fn relation_of(room: &Room, pdu: &Pdu) -> Option<EventRelation> {
    matrix_event_relation::get(&room.state.db, &pdu.event_id)
        .await
        .expect("the relation reads")
}

/// The content of an event that relates to `parent` by `rel_type`.
fn relating(parent: &str, rel_type: &str, key: Option<&str>) -> Value {
    let mut relates = json!({"rel_type": rel_type, "event_id": parent});
    if let (Some(key), Some(object)) = (key, relates.as_object_mut()) {
        drop(object.insert("key".to_owned(), json!(key)));
    }
    json!({"body": "child", "m.relates_to": relates})
}

/// The room with a message `parent` persisted in it.
async fn with_parent(pool: &PgPool) -> (Room, Pdu) {
    let room = Room::new(pool).await;
    let parent = room.message(ALICE, "parent").await;
    room.accept(&parent).await;
    (room, parent)
}

#[tokio::test]
async fn every_relation_type_is_indexed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (room, parent) = with_parent(db.pool()).await;
    let cases = [
        ("m.room.message", "m.thread", None),
        ("m.room.message", "m.replace", None),
        ("m.reaction", "m.annotation", Some("👍")),
        ("m.room.message", "m.reference", None),
        ("m.room.encrypted", "m.thread", None),
        ("m.room.message", "org.example.custom", None),
    ];
    for (kind, rel_type, key) in cases {
        let content = relating(&parent.event_id, rel_type, key);
        let child = room.send(ALICE, kind, None, &content).await;
        room.accept(&child).await;

        let relation = relation_of(&room, &child).await;

        assert_eq!(
            relation,
            Some(EventRelation {
                event_id: child.event_id.clone(),
                relates_to_id: parent.event_id.clone(),
                rel_type: rel_type.to_owned(),
                aggregation_key: key.map(str::to_owned),
                room_id: room.id.clone(),
            }),
            "{kind} by {rel_type}"
        );
    }
}

#[tokio::test]
async fn an_event_without_a_valid_relation_is_not_indexed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (room, parent) = with_parent(db.pool()).await;
    let contents = [
        json!({"body": "plain"}),
        json!({"body": "reply", "m.relates_to": {"m.in_reply_to": {"event_id": parent.event_id}}}),
        json!({"body": "typeless", "m.relates_to": {"event_id": parent.event_id}}),
        json!({"body": "no parent", "m.relates_to": {"rel_type": "m.thread"}}),
        json!({"body": "bad parent", "m.relates_to": {"rel_type": "m.thread", "event_id": "nope"}}),
    ];
    for content in contents {
        let child = room.send(ALICE, "m.room.message", None, &content).await;
        room.accept(&child).await;

        assert_eq!(relation_of(&room, &child).await, None, "{content}");
    }
}

#[tokio::test]
async fn a_relation_to_an_event_of_another_room_is_ignored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (room, parent) = with_parent(db.pool()).await;
    let create = build_create_event(&key(), &CLOCK, SupportedRoomVersion::V11, BOB, &json!({}))
        .expect("the create event builds");
    let other = Room {
        state: room.state.clone(),
        id: create.room_id.clone(),
        alice_join: String::new(),
    };
    other.accept(&create).await;
    let join = other
        .send(
            BOB,
            "m.room.member",
            Some(BOB),
            &json!({"membership": "join"}),
        )
        .await;
    other.accept(&join).await;
    let content = relating(&parent.event_id, "m.thread", None);
    let stray = other.send(BOB, "m.room.message", None, &content).await;
    other.accept(&stray).await;
    let own = room.send(ALICE, "m.room.message", None, &content).await;
    room.accept(&own).await;

    assert_ne!(room.id, other.id, "two rooms");
    assert_eq!(relation_of(&room, &stray).await, None, "not indexed");
    assert!(
        relation_of(&room, &own).await.is_some(),
        "the same relation inside the room is"
    );
}

#[tokio::test]
async fn a_relation_to_an_unknown_event_is_kept() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = Room::new(db.pool()).await;
    let content = relating("$not_here_yet", "m.thread", None);
    let child = room.send(ALICE, "m.room.message", None, &content).await;
    room.accept(&child).await;

    let relation = relation_of(&room, &child).await.expect("indexed");

    assert_eq!(relation.relates_to_id, "$not_here_yet", "the parent");
}

#[tokio::test]
async fn a_rejected_event_is_not_indexed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (room, parent) = with_parent(db.pool()).await;
    let content = relating(&parent.event_id, "m.thread", None);
    let child = room.send(CAROL, "m.room.message", None, &content).await;

    let (_position, verdict) = stored(persist(&room.state, &child).await);

    assert!(
        matches!(verdict, Verdict::Rejected { .. }),
        "Carol never joined: {verdict:?}"
    );
    assert_eq!(relation_of(&room, &child).await, None, "not indexed");
}

#[tokio::test]
async fn an_outlier_is_indexed_once_it_is_promoted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (room, parent) = with_parent(db.pool()).await;
    let content = relating(&parent.event_id, "m.thread", None);
    let child = room.send(ALICE, "m.room.message", None, &content).await;
    let outlier = PersistOptions {
        outlier: true,
        ..PersistOptions::default()
    };
    let _held = stored(persist_with(&room.state, &child, outlier).await);
    let held = relation_of(&room, &child).await;

    room.accept(&child).await;
    let promoted = relation_of(&room, &child).await;

    assert_eq!(held, None, "an outlier has no place in the graph");
    assert!(promoted.is_some(), "indexed on promotion");
}

#[tokio::test]
async fn a_backfilled_event_is_indexed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (room, parent) = with_parent(db.pool()).await;
    let content = relating(&parent.event_id, "m.reference", None);
    let child = room.send(ALICE, "m.room.message", None, &content).await;
    let opts = PersistOptions {
        backfilled: true,
        ..PersistOptions::default()
    };

    let (position, verdict) = stored(persist_with(&room.state, &child, opts).await);

    assert_eq!(verdict, Verdict::Accepted, "checked and accepted");
    assert!(position < 0, "backfilled: {position}");
    assert!(relation_of(&room, &child).await.is_some(), "indexed");
}
