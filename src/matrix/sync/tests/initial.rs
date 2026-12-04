//! Tests of an initial sync (no `since`).

use axum::http::StatusCode;
use serde_json::json;

use super::support::{
    Slot, User, filter_query, joined, next_batch, ok_sync, sorted, state_ids, sync, timeline_ids,
    world,
};
use crate::{matrix::sync::token::StreamToken, models::matrix_event};

#[tokio::test]
async fn an_initial_sync_lists_every_joined_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let first = world.room().await;
    let second = world.room().await;
    let hello = world.message(&first, &alice, "hello").await;
    let bye = world.message(&second, &alice, "bye").await;

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    let rooms = body["rooms"]["join"].as_object().expect("joined rooms");
    assert_eq!(rooms.len(), 2, "both rooms are listed");
    for (room, last) in [(&first, &hello), (&second, &bye)] {
        let mut expected = room.setup.clone();
        expected.push(last.clone());
        assert_eq!(
            timeline_ids(&body, room),
            expected,
            "the whole room is the timeline, oldest first"
        );
        assert_eq!(
            joined(&body, room)["timeline"]["limited"],
            json!(false),
            "nothing older exists"
        );
        assert!(
            state_ids(&body, room).is_empty(),
            "the state before the first event is empty"
        );
        assert_eq!(joined(&body, room)["ephemeral"], json!({"events": []}));
    }
    let token: StreamToken = next_batch(&body).parse().expect("next_batch is a token");
    assert!(token.rooms > 0, "the rooms position moved");
    assert_eq!(body["rooms"]["invite"], json!({}), "no invites");
    assert_eq!(body["rooms"]["leave"], json!({}), "no left rooms");
}

#[tokio::test]
async fn a_user_in_no_room_gets_an_empty_initial_sync() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let _room = world.room().await;

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    assert_eq!(body["rooms"]["join"], json!({}), "Bob is in no room");
    assert!(body["next_batch"].is_string(), "there is a next_batch");
}

#[tokio::test]
async fn a_limited_initial_timeline_has_a_prev_batch_and_the_state_before_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _one = world.message(&room, &alice, "one").await;
    let two = world.message(&room, &alice, "two").await;
    let three = world.message(&room, &alice, "three").await;
    let filter = filter_query(&json!({"room": {"timeline": {"limit": 2}}}));

    let body = ok_sync(&world.state, &world.alice, None, &filter).await;

    assert_eq!(
        timeline_ids(&body, &room),
        vec![two.clone(), three],
        "the newest two events"
    );
    let entry = joined(&body, &room);
    assert_eq!(
        entry["timeline"]["limited"],
        json!(true),
        "older events exist"
    );
    let first = matrix_event::get(&world.state.db, &two)
        .await
        .expect("the event reads")
        .expect("the event is stored");
    let prev: StreamToken = entry["timeline"]["prev_batch"]
        .as_str()
        .expect("a prev_batch")
        .parse()
        .expect("a stream token");
    let next: StreamToken = next_batch(&body).parse().expect("next_batch is a token");
    assert_eq!(
        i64::try_from(prev.rooms),
        Ok(first.stream_ordering - 1),
        "prev_batch is the stream position just before the first event of the timeline"
    );
    assert_eq!(
        StreamToken { rooms: 0, ..prev },
        StreamToken {
            rooms: 0,
            to_device: prev.to_device,
            ..next
        },
        "its other positions are those of next_batch"
    );
    assert_eq!(
        state_ids(&body, &room),
        sorted(room.setup.clone()),
        "the state at the start of the timeline holds the setup events"
    );
}

#[tokio::test]
async fn history_hidden_from_a_late_joiner_is_not_synced() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _hidden = world
        .send(
            &room,
            &alice,
            Slot::state("m.room.history_visibility", ""),
            &json!({"history_visibility": "joined"}),
        )
        .await;
    let before = world.message(&room, &alice, "before bob").await;
    let join = world.join(&room, &bob).await;
    let after = world.message(&room, &alice, "after bob").await;

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    let seen = timeline_ids(&body, &room);
    assert!(
        !seen.contains(&before),
        "the message from before Bob joined is hidden"
    );
    assert_eq!(
        &seen[seen.len().saturating_sub(2)..],
        [join, after],
        "Bob's join and the message after it are shown"
    );
}

#[tokio::test]
async fn sync_needs_a_token_and_a_readable_since() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (status, _body) = sync(&world.state, &world.alice, "since=garbage").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a garbage since token");

    let anonymous = User {
        token: "not-a-token".to_owned(),
        ..world.alice.clone()
    };
    let (denied, body) = sync(&world.state, &anonymous, "").await;
    assert_eq!(denied, StatusCode::UNAUTHORIZED, "an unknown token");
    assert_eq!(body["errcode"], "M_UNKNOWN_TOKEN", "the Matrix error");
}
