//! Tests of the bundled aggregations in served events.

use std::collections::HashMap;

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::support::{Caller, ROOM, Scene, Spec, encoded, get, scene};
use crate::{
    matrix::events::aggregations::{Viewer, bundled_for},
    models::{
        matrix_event::MatrixEvent,
        matrix_event_relation::{self, NewRelation},
    },
};

/// The clock the tests inject.
const NOW: i64 = 1_700_000_100_000;

/// A child event of a test: its name, sender, type and how it relates.
#[derive(Clone, Copy)]
struct Child<'a> {
    /// The event's name, its ID without the `$`.
    name: &'a str,
    /// The sender's user ID.
    sender: &'a str,
    /// The event type.
    kind: &'a str,
    /// The name of the parent event.
    parent: &'a str,
    /// The relation type.
    rel_type: &'a str,
}

/// Stores `rel` as an event and records its relation.
async fn relate(scene: &mut Scene, rel: Child<'_>) -> MatrixEvent {
    let parent = format!("${}", rel.parent);
    let event = scene
        .timeline
        .event(&Spec {
            name: rel.name,
            kind: rel.kind,
            state_key: None,
            sender: rel.sender,
            content: json!({
                "body": rel.name,
                "m.relates_to": {"rel_type": rel.rel_type, "event_id": parent},
            }),
        })
        .await;
    let mut conn = scene.state.db.acquire().await.expect("a connection");
    let written = matrix_event_relation::insert(
        &mut conn,
        &NewRelation {
            event_id: &event.event_id,
            relates_to_id: &parent,
            rel_type: rel.rel_type,
            aggregation_key: None,
            room_id: ROOM,
        },
    )
    .await
    .expect("the relation inserts");
    assert!(written, "the relation was new");
    event
}

/// Stores a message `name` by `sender` related to `parent` by `rel_type`.
async fn message_rel(
    scene: &mut Scene,
    name: &str,
    sender: &str,
    parent: &str,
    rel_type: &str,
) -> MatrixEvent {
    let rel = Child {
        name,
        sender,
        kind: "m.room.message",
        parent,
        rel_type,
    };
    relate(scene, rel).await
}

/// The bundles `viewer` gets for the events named `names`.
async fn bundles(scene: &Scene, viewer: &Caller, names: &[&str]) -> HashMap<String, Value> {
    let ids: Vec<String> = names.iter().map(|name| format!("${name}")).collect();
    let mut conn = scene.state.db.acquire().await.expect("a connection");
    let who = Viewer {
        user_id: &viewer.mxid,
        device_id: Some("DEVICE1"),
    };
    bundled_for(&mut conn, who, &ids, NOW)
        .await
        .expect("the bundles compute")
}

/// A scene where bob and carol have joined too.
async fn crowded(pool: &sqlx::PgPool) -> Scene {
    let mut scene = scene(pool).await;
    let (bob, carol) = (scene.bob.mxid.clone(), scene.carol.mxid.clone());
    let _bob_join = scene.timeline.member("bob_join", &bob, "join").await;
    let _carol_join = scene.timeline.member("carol_join", &carol, "join").await;
    scene
}

/// The bundle of `name` in `found`, which must have one.
fn bundle_of<'a>(found: &'a HashMap<String, Value>, name: &str) -> &'a Value {
    found
        .get(&format!("${name}"))
        .unwrap_or_else(|| panic!("{name} has a bundle: {found:?}"))
}

#[tokio::test]
async fn the_latest_valid_edit_is_bundled_whole() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = crowded(db.pool()).await;
    let (alice, bob) = (scene.alice.mxid.clone(), scene.bob.mxid.clone());
    let _root = scene.timeline.message("root", &alice).await;
    let _first = message_rel(&mut scene, "e1", &alice, "root", "m.replace").await;
    let _second = message_rel(&mut scene, "e2", &alice, "root", "m.replace").await;
    let _by_bob = message_rel(&mut scene, "bob_edit", &bob, "root", "m.replace").await;
    let typed = Child {
        name: "typed_edit",
        sender: &alice,
        kind: "m.room.notice",
        parent: "root",
        rel_type: "m.replace",
    };
    let _typed = relate(&mut scene, typed).await;
    let _edit_of_edit = message_rel(&mut scene, "e3", &alice, "e2", "m.replace").await;

    let found = bundles(&scene, &scene.alice, &["root", "e2"]).await;

    let edit = &bundle_of(&found, "root")["m.replace"];
    assert_eq!(edit["event_id"], "$e2", "not bob's, not another type's");
    assert_eq!(edit["type"], "m.room.message", "a whole client event");
    assert_eq!(edit["room_id"], ROOM, "with its room");
    assert_eq!(edit["sender"], alice, "with its sender");
    assert!(
        edit["unsigned"].get("m.relations").is_none(),
        "the edit carries no bundle itself"
    );
    assert!(
        !found.contains_key("$e2"),
        "an edit of an edit is not applied to the edit"
    );
}

#[tokio::test]
async fn the_thread_summary_counts_replies_and_tracks_participation() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = crowded(db.pool()).await;
    let (alice, bob, carol) = (
        scene.alice.mxid.clone(),
        scene.bob.mxid.clone(),
        scene.carol.mxid.clone(),
    );
    let _root_a = scene.timeline.message("root_a", &alice).await;
    let _root_b = scene.timeline.message("root_b", &bob).await;
    let _ra1 = message_rel(&mut scene, "ra1", &bob, "root_a", "m.thread").await;
    let _rb1 = message_rel(&mut scene, "rb1", &carol, "root_b", "m.thread").await;
    let _rb2 = message_rel(&mut scene, "rb2", &bob, "root_b", "m.thread").await;

    let for_alice = bundles(&scene, &scene.alice, &["root_a", "root_b"]).await;
    let for_carol = bundles(&scene, &scene.carol, &["root_a", "root_b"]).await;
    let for_bob = bundles(&scene, &scene.bob, &["root_b"]).await;

    let root_a = &bundle_of(&for_alice, "root_a")["m.thread"];
    assert_eq!(root_a["count"], 1, "one reply");
    assert_eq!(root_a["latest_event"]["event_id"], "$ra1", "the only reply");
    assert_eq!(
        root_a["current_user_participated"], true,
        "the root's sender took part"
    );
    let root_b = &bundle_of(&for_carol, "root_b")["m.thread"];
    assert_eq!(root_b["count"], 2, "two replies");
    assert_eq!(root_b["latest_event"]["event_id"], "$rb2", "the newest");
    assert_eq!(root_b["current_user_participated"], true, "carol replied");
    assert_eq!(
        bundle_of(&for_carol, "root_a")["m.thread"]["current_user_participated"],
        false,
        "carol neither started nor joined that thread"
    );
    assert_eq!(
        bundle_of(&for_alice, "root_b")["m.thread"]["current_user_participated"],
        false,
        "alice took no part in bob's thread"
    );
    assert_eq!(
        bundle_of(&for_bob, "root_b")["m.thread"]["current_user_participated"],
        true,
        "bob started it"
    );
}

#[tokio::test]
async fn the_thread_count_leaves_out_replies_the_viewer_cannot_see() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let (alice, bob) = (scene.alice.mxid.clone(), scene.bob.mxid.clone());
    let _root = scene.timeline.message("root", &alice).await;
    let _setting = scene
        .timeline
        .visibility("only_joined", &alice, "joined")
        .await;
    let _hidden = message_rel(&mut scene, "hidden", &alice, "root", "m.thread").await;
    let _bob_join = scene.timeline.member("bob_join", &bob, "join").await;
    let _shown = message_rel(&mut scene, "shown", &alice, "root", "m.thread").await;

    let for_alice = bundles(&scene, &scene.alice, &["root"]).await;
    let for_bob = bundles(&scene, &scene.bob, &["root"]).await;

    let seen_by_alice = &bundle_of(&for_alice, "root")["m.thread"];
    assert_eq!(seen_by_alice["count"], 2, "alice sees both");
    let seen_by_bob = &bundle_of(&for_bob, "root")["m.thread"];
    assert_eq!(seen_by_bob["count"], 1, "bob joined after the first reply");
    assert_eq!(
        seen_by_bob["latest_event"]["event_id"], "$shown",
        "the one he sees"
    );
}

#[tokio::test]
async fn references_are_listed_and_annotations_are_not_bundled() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let _root = scene.timeline.message("root", &alice).await;
    let _first = message_rel(&mut scene, "ref1", &alice, "root", "m.reference").await;
    let _second = message_rel(&mut scene, "ref2", &alice, "root", "m.reference").await;
    let like = Child {
        name: "like",
        sender: &alice,
        kind: "m.reaction",
        parent: "root",
        rel_type: "m.annotation",
    };
    let _like = relate(&mut scene, like).await;
    let _lonely = scene.timeline.message("lonely", &alice).await;
    let _only_a_like = message_rel(&mut scene, "liked", &alice, "lonely", "m.annotation").await;

    let found = bundles(&scene, &scene.alice, &["root", "lonely"]).await;

    assert_eq!(
        bundle_of(&found, "root"),
        &json!({"m.reference": {"chunk": [{"event_id": "$ref1"}, {"event_id": "$ref2"}]}}),
        "references only, no annotations"
    );
    assert!(
        !found.contains_key("$lonely"),
        "an event with only annotations has no bundle"
    );
}

#[tokio::test]
async fn one_call_bundles_every_event_of_a_response() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    for name in ["one", "two", "three"] {
        let _parent = scene.timeline.message(name, &alice).await;
    }
    let _edit = message_rel(&mut scene, "edit_one", &alice, "one", "m.replace").await;
    let _reply = message_rel(&mut scene, "reply_two", &alice, "two", "m.thread").await;
    let _reference = message_rel(&mut scene, "ref_two", &alice, "two", "m.reference").await;

    let found = bundles(&scene, &scene.alice, &["one", "two", "three"]).await;

    let mut keys: Vec<&str> = found.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["$one", "$two"], "only events with something bundled");
    assert!(bundle_of(&found, "one").get("m.replace").is_some(), "edit");
    let two = bundle_of(&found, "two");
    assert!(two.get("m.thread").is_some(), "thread");
    assert!(two.get("m.reference").is_some(), "reference");
}

#[tokio::test]
async fn no_events_have_no_bundles() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = scene(db.pool()).await;

    let found = bundles(&scene, &scene.alice, &[]).await;

    assert!(found.is_empty(), "nothing asked, nothing bundled");
}

/// Marks the event `name` as redacted by a new redaction event.
async fn redact(scene: &mut Scene, name: &str) {
    let sender = scene.alice.mxid.clone();
    let redaction = scene
        .timeline
        .event(&Spec {
            name: &format!("redaction_of_{name}"),
            kind: "m.room.redaction",
            state_key: None,
            sender: &sender,
            content: json!({"redacts": format!("${name}")}),
        })
        .await;
    let marked = sqlx::query("UPDATE matrix_events SET redacted_by = $2 WHERE event_id = $1")
        .bind(format!("${name}"))
        .bind(&redaction.event_id)
        .execute(&scene.state.db)
        .await
        .expect("the event is marked")
        .rows_affected();
    assert_eq!(marked, 1, "one event was redacted");
}

#[tokio::test]
async fn redacted_events_get_no_bundle_and_redacted_replies_are_not_counted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let _gone = scene.timeline.message("gone", &alice).await;
    let _kept = scene.timeline.message("kept", &alice).await;
    let _edit = message_rel(&mut scene, "gone_edit", &alice, "gone", "m.replace").await;
    let _reply = message_rel(&mut scene, "kept_r1", &alice, "kept", "m.thread").await;
    let _retracted = message_rel(&mut scene, "kept_r2", &alice, "kept", "m.thread").await;
    redact(&mut scene, "gone").await;
    redact(&mut scene, "kept_r2").await;

    let found = bundles(&scene, &scene.alice, &["gone", "kept"]).await;
    let served = get(
        &scene.state,
        &format!("/v3/rooms/{ROOM}/event/$gone"),
        Some(&scene.alice.token),
    )
    .await;

    assert!(
        !found.contains_key("$gone"),
        "a redacted event has no bundle"
    );
    assert_eq!(
        bundle_of(&found, "kept")["m.thread"]["count"],
        1,
        "the redacted reply is not counted"
    );
    assert_eq!(served.0, StatusCode::OK, "{}", served.1);
    assert!(
        served.1["unsigned"].get("m.relations").is_none(),
        "the served redacted event shows no bundle"
    );
    assert!(
        served.1["unsigned"]["redacted_because"].is_object(),
        "it shows its redaction"
    );
}

#[tokio::test]
async fn event_context_and_messages_serve_the_bundle() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut scene = scene(db.pool()).await;
    let alice = scene.alice.mxid.clone();
    let _root = scene.timeline.message("root", &alice).await;
    let _edit = message_rel(&mut scene, "edit", &alice, "root", "m.replace").await;
    let token = Some(scene.alice.token.as_str());

    let event = get(
        &scene.state,
        &format!("/v3/rooms/{ROOM}/event/$root"),
        token,
    )
    .await;
    let context = get(
        &scene.state,
        &format!("/v3/rooms/{ROOM}/context/$root?limit=4"),
        token,
    )
    .await;
    let messages = get(
        &scene.state,
        &format!("/v3/rooms/{}/messages?dir=b&limit=50", encoded(ROOM)),
        token,
    )
    .await;

    assert_eq!(event.0, StatusCode::OK, "{}", event.1);
    assert_eq!(
        event.1["unsigned"]["m.relations"]["m.replace"]["event_id"], "$edit",
        "/event"
    );
    assert_eq!(context.0, StatusCode::OK, "{}", context.1);
    assert_eq!(
        context.1["event"]["unsigned"]["m.relations"]["m.replace"]["event_id"], "$edit",
        "/context"
    );
    assert_eq!(messages.0, StatusCode::OK, "{}", messages.1);
    let listed = messages.1["chunk"]
        .as_array()
        .and_then(|chunk| chunk.iter().find(|item| item["event_id"] == "$root"))
        .expect("the root is in the chunk");
    assert_eq!(
        listed["unsigned"]["m.relations"]["m.replace"]["event_id"], "$edit",
        "/messages"
    );
}
