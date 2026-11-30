//! Tests of the ephemeral events of a sync (typing and receipts) and of the wait for them.

use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use serde_json::{Value, json};
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::support::{Room, User, filter_query, joined, next_batch, ok_sync, sync, world};
use crate::{
    matrix::{
        client::ephemeral::router,
        ephemeral::receipts::{ReceiptRequest, set_receipt},
        sync::token::StreamToken,
    },
    state::AppState,
};

/// The real-time ceiling on a test that waits for a wakeup to arrive.
const FAILSAFE: Duration = Duration::from_secs(10);

/// `PUT /rooms/{room}/typing/{user}` as `who`, who starts or stops typing.
async fn put_typing(state: &AppState, who: &User, room: &Room, typing: bool) {
    let app = Router::new()
        .nest("/_matrix/client", router())
        .with_state(state.clone());
    let request = Request::put(format!(
        "/_matrix/client/v3/rooms/{}/typing/{}",
        room.id, who.mxid
    ))
    .header(AUTHORIZATION, format!("Bearer {}", who.token))
    .header(CONTENT_TYPE, "application/json")
    .body(Body::from(
        json!({"typing": typing, "timeout": 30_000}).to_string(),
    ))
    .expect("the request is valid");
    let response = app.oneshot(request).await.expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK, "the typing state is set");
}

/// Has `who` send a receipt of `receipt_type` for `event_id` in `room`.
async fn read(state: &AppState, who: &User, room: &Room, receipt_type: &str, event_id: &str) {
    set_receipt(
        state,
        &ReceiptRequest {
            room_id: &room.id,
            user_id: &who.mxid,
            receipt_type,
            event_id,
            thread_id: None,
        },
    )
    .await
    .expect("the receipt is set");
}

/// The ephemeral events of `room` in the answer; none when the room is not in it.
fn ephemeral(body: &Value, room: &Room) -> Vec<Value> {
    joined(body, room)["ephemeral"]["events"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// The `m.typing` event naming `users`.
fn typing_event(users: &[&str]) -> Value {
    json!({"type": "m.typing", "content": {"user_ids": users}})
}

/// The stream token of an answer.
fn token(body: &Value) -> StreamToken {
    next_batch(body).parse().expect("next_batch is a token")
}

#[tokio::test]
async fn typing_is_sent_when_it_changes() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let quiet = ok_sync(&world.state, &world.alice, None, "").await;
    assert!(
        ephemeral(&quiet, &room).is_empty(),
        "an initial sync without typers has no m.typing"
    );

    put_typing(&world.state, &world.alice, &room, true).await;
    let started = ok_sync(&world.state, &world.alice, Some(&next_batch(&quiet)), "").await;
    assert_eq!(
        ephemeral(&started, &room),
        vec![typing_event(&[alice.as_str()])],
        "the incremental sync names the typer"
    );
    assert!(
        token(&started).typing > token(&quiet).typing,
        "the typing position advanced"
    );
    let initial = ok_sync(&world.state, &world.alice, None, "").await;
    assert_eq!(
        ephemeral(&initial, &room),
        vec![typing_event(&[alice.as_str()])],
        "an initial sync names who is typing"
    );

    put_typing(&world.state, &world.alice, &room, false).await;
    let stopped = ok_sync(&world.state, &world.alice, Some(&next_batch(&started)), "").await;
    assert_eq!(
        ephemeral(&stopped, &room),
        vec![typing_event(&[])],
        "the incremental sync says nobody types any more"
    );
    let fresh = ok_sync(&world.state, &world.alice, None, "").await;
    assert!(
        ephemeral(&fresh, &room).is_empty(),
        "an initial sync has no m.typing when nobody types"
    );
    let unchanged = ok_sync(&world.state, &world.alice, Some(&next_batch(&stopped)), "").await;
    assert!(
        ephemeral(&unchanged, &room).is_empty(),
        "an unchanged room sends nothing"
    );
}

#[tokio::test]
async fn receipts_are_shared_except_private_ones() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _joined = world.join(&room, &world.bob.mxid).await;
    let hello = world.message(&room, &alice, "hello").await;
    let alice_start = ok_sync(&world.state, &world.alice, None, "").await;
    let bob_start = ok_sync(&world.state, &world.bob, None, "").await;
    assert!(
        ephemeral(&alice_start, &room).is_empty(),
        "nobody has read anything yet"
    );

    read(&world.state, &world.alice, &room, "m.read", &hello).await;
    let alice_shared = ok_sync(
        &world.state,
        &world.alice,
        Some(&next_batch(&alice_start)),
        "",
    )
    .await;
    let bob_shared = ok_sync(&world.state, &world.bob, Some(&next_batch(&bob_start)), "").await;
    for (name, body) in [("alice", &alice_shared), ("bob", &bob_shared)] {
        let events = ephemeral(body, &room);
        assert_eq!(events.len(), 1, "{name} gets one event");
        let first = events.first().expect("an event");
        assert_eq!(first["type"], json!("m.receipt"), "{name}: the type");
        assert!(
            first["content"][&hello]["m.read"][&alice]["ts"].is_number(),
            "{name}: the receipt is in the spec's shape: {first}"
        );
    }
    assert!(
        token(&alice_shared).receipts > token(&alice_start).receipts,
        "the receipts position advanced"
    );

    read(&world.state, &world.alice, &room, "m.read.private", &hello).await;
    let alice_private = ok_sync(
        &world.state,
        &world.alice,
        Some(&next_batch(&alice_shared)),
        "",
    )
    .await;
    let bob_private = ok_sync(&world.state, &world.bob, Some(&next_batch(&bob_shared)), "").await;
    let own = ephemeral(&alice_private, &room);
    assert!(
        own.first().is_some_and(|event| {
            event["content"][&hello]["m.read.private"][&alice]["ts"].is_number()
        }),
        "the owner sees the private receipt: {own:?}"
    );
    assert!(
        ephemeral(&bob_private, &room).is_empty(),
        "another user does not see it"
    );

    let initial = ok_sync(&world.state, &world.alice, None, "").await;
    let events = ephemeral(&initial, &room);
    let content = &events.first().expect("an m.receipt event")["content"][&hello];
    assert!(
        content["m.read"][&alice].is_object() && content["m.read.private"][&alice].is_object(),
        "an initial sync has every receipt: {content}"
    );
}

#[tokio::test]
async fn a_long_poll_is_woken_by_typing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _joined = world.join(&room, &bob).await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let request = {
        let state = world.state.clone();
        let user = world.alice.clone();
        let query = format!("timeout=30000&since={since}");
        tokio::spawn(async move { sync(&state, &user, &query).await })
    };

    put_typing(&world.state, &world.bob, &room, true).await;

    let (status, body) = timeout(FAILSAFE, request)
        .await
        .expect("the request answered once Bob typed")
        .expect("the request task finished");
    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(
        ephemeral(&body, &room),
        vec![typing_event(&[bob.as_str()])],
        "the answer names the typer"
    );
}

#[tokio::test]
async fn a_long_poll_is_woken_by_a_receipt() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _joined = world.join(&room, &world.bob.mxid).await;
    let hello = world.message(&room, &alice, "hello").await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let request = {
        let state = world.state.clone();
        let user = world.alice.clone();
        let query = format!("timeout=30000&since={since}");
        tokio::spawn(async move { sync(&state, &user, &query).await })
    };

    read(&world.state, &world.bob, &room, "m.read", &hello).await;

    let (status, body) = timeout(FAILSAFE, request)
        .await
        .expect("the request answered once Bob read")
        .expect("the request task finished");
    assert_eq!(status, StatusCode::OK, "answered {body}");
    let events = ephemeral(&body, &room);
    assert!(
        events.first().is_some_and(|event| {
            event["content"][&hello]["m.read"][&world.bob.mxid]["ts"].is_number()
        }),
        "the answer carries Bob's receipt: {events:?}"
    );
}

#[tokio::test]
async fn the_ephemeral_filter_excludes_event_types() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let hello = world.message(&room, &alice, "hello").await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    put_typing(&world.state, &world.alice, &room, true).await;
    read(&world.state, &world.alice, &room, "m.read", &hello).await;

    let all = ok_sync(&world.state, &world.alice, Some(&since), "").await;
    let kinds = |body: &Value| -> Vec<String> {
        ephemeral(body, &room)
            .iter()
            .map(|event| event["type"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    assert_eq!(kinds(&all), ["m.typing", "m.receipt"], "unfiltered");

    for (excluded, kept) in [("m.typing", "m.receipt"), ("m.receipt", "m.typing")] {
        let filter = filter_query(&json!({"room": {"ephemeral": {"not_types": [excluded]}}}));
        let body = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;
        assert_eq!(kinds(&body), [kept], "{excluded} is excluded");
    }
    let none = filter_query(&json!({"room": {"ephemeral": {"types": []}}}));
    let body = ok_sync(&world.state, &world.alice, Some(&since), &none).await;
    assert!(
        joined(&body, &room).is_null(),
        "a room with nothing left to send is omitted"
    );
}

#[tokio::test]
async fn typing_and_receipts_of_ignored_users_are_hidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (alice, bob) = (world.alice.mxid.clone(), world.bob.mxid.clone());
    let room = world.room().await;
    let _join = world.join(&room, &bob).await;
    let message = world.message(&room, &bob, "read me").await;
    super::ignored::ignore(&world, &alice, &[bob.as_str()]).await;
    let before = ok_sync(&world.state, &world.alice, None, "").await;

    put_typing(&world.state, &world.bob, &room, true).await;
    read(&world.state, &world.bob, &room, "m.read", &message).await;
    let after = ok_sync(&world.state, &world.alice, Some(&next_batch(&before)), "").await;
    let events = ephemeral(&after, &room);
    assert!(
        events
            .iter()
            .all(|event| event["type"] != "m.receipt"
                && event["content"]["user_ids"] != json!([bob])),
        "neither Bob's typing nor his receipt reaches Alice: {events:?}"
    );

    let bobs = ok_sync(&world.state, &world.bob, None, "").await;
    assert!(
        !ephemeral(&bobs, &room).is_empty(),
        "the list only changes Alice's view"
    );
}
