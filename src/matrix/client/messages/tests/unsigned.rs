//! Tests of `unsigned.prev_content`, `replaces_state` and `membership` in the history endpoints.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::support::{ROOM, Spec, encoded, get, scene};

/// The event `$name` of the `chunk` of a `/messages` answer.
fn in_chunk<'a>(body: &'a Value, name: &str) -> &'a Value {
    let wanted = format!("${name}");
    body["chunk"]
        .as_array()
        .expect("a chunk")
        .iter()
        .find(|event| event["event_id"] == wanted.as_str())
        .expect("the event is in the chunk")
}

#[tokio::test]
async fn messages_carries_the_replaced_state_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let _rename = scene
        .timeline
        .state(&Spec {
            name: "alice_rename",
            kind: "m.room.member",
            state_key: Some(&alice),
            sender: &alice,
            content: json!({"membership": "join", "displayname": "Alicia"}),
        })
        .await;
    let _hello = scene.timeline.message("hello", &alice).await;

    let answer = get(
        &scene.state,
        &format!("/v3/rooms/{}/messages?dir=b&limit=50", encoded(ROOM)),
        Some(&scene.alice.token),
    )
    .await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let renamed = &in_chunk(&answer.1, "alice_rename")["unsigned"];
    assert_eq!(
        renamed["prev_content"],
        json!({"membership": "join"}),
        "the content of the replaced join"
    );
    assert_eq!(renamed["replaces_state"], "$alice_join", "the replaced id");
    assert_eq!(renamed["prev_sender"], alice, "the replaced sender");
    let first = &in_chunk(&answer.1, "create")["unsigned"];
    assert!(
        first.get("replaces_state").is_none(),
        "the create event replaced nothing"
    );
    assert_eq!(
        in_chunk(&answer.1, "hello")["unsigned"]["membership"],
        "join",
        "Alice is joined at a later message"
    );
    assert_eq!(
        first["membership"], "leave",
        "Alice had not joined at the create event"
    );
}

#[tokio::test]
async fn messages_shows_the_membership_of_the_requester_at_each_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let bob = scene.bob.mxid.clone();
    let _early = scene.timeline.message("early", &alice).await;
    let _join = scene.timeline.member("bob_join", &bob, "join").await;
    let _late = scene.timeline.message("late", &alice).await;

    let answer = get(
        &scene.state,
        &format!("/v3/rooms/{}/messages?dir=b&limit=50", encoded(ROOM)),
        Some(&scene.alice.token),
    )
    .await;
    let as_bob = get(
        &scene.state,
        &format!("/v3/rooms/{}/messages?dir=b&limit=50", encoded(ROOM)),
        Some(&scene.bob.token),
    )
    .await;

    for (name, expected) in [("early", "join"), ("late", "join"), ("bob_join", "join")] {
        assert_eq!(
            in_chunk(&answer.1, name)["unsigned"]["membership"],
            expected,
            "Alice's membership at {name}"
        );
    }
    assert_eq!(as_bob.0, StatusCode::OK, "{}", as_bob.1);
    for (name, expected) in [("early", "leave"), ("bob_join", "join"), ("late", "join")] {
        assert_eq!(
            in_chunk(&as_bob.1, name)["unsigned"]["membership"],
            expected,
            "Bob's membership at {name}"
        );
    }
}
