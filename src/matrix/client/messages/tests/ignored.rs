//! Tests of what the ignore list hides from the history endpoints.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::support::{ROOM, Scene, assert_error, get, ids, scene};
use crate::matrix::{
    ignored_users::IGNORED_USER_LIST,
    sync::account_data::{AccountDataKey, set_account_data},
};

/// A scene where Bob has joined, sent `$hidden`, and Alice sent `$shown` and ignores Bob.
async fn ignoring(pool: &sqlx::PgPool) -> Scene {
    let mut scene = scene(pool).await;
    let (alice, bob) = (scene.alice.mxid.clone(), scene.bob.mxid.clone());
    let _join = scene.timeline.member("bob_join", &bob, "join").await;
    let _before = scene.timeline.message("before", &alice).await;
    let _hidden = scene.timeline.message("hidden", &bob).await;
    let _shown = scene.timeline.message("shown", &alice).await;
    let key = AccountDataKey {
        user_id: &alice,
        room_id: None,
        event_type: IGNORED_USER_LIST,
    };
    set_account_data(&scene.state, &key, &json!({"ignored_users": {bob: {}}}))
        .await
        .expect("the list stores");
    scene
}

/// `GET path` as Alice.
async fn as_alice(scene: &Scene, path: &str) -> (StatusCode, Value) {
    get(&scene.state, path, Some(&scene.alice.token)).await
}

#[tokio::test]
async fn messages_leaves_out_the_ignored_users_events_but_not_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = ignoring(db.pool()).await;

    let alices = as_alice(&scene, &format!("/v3/rooms/{ROOM}/messages?dir=b&limit=20")).await;
    let bobs = get(
        &scene.state,
        &format!("/v3/rooms/{ROOM}/messages?dir=b&limit=20"),
        Some(&scene.bob.token),
    )
    .await;

    assert_eq!(alices.0, StatusCode::OK, "{}", alices.1);
    let seen = ids(&alices.1["chunk"]);
    assert!(!seen.contains(&"$hidden".to_owned()), "the message is gone");
    assert!(seen.contains(&"$shown".to_owned()), "a friend's stays");
    assert!(seen.contains(&"$bob_join".to_owned()), "state stays");
    assert!(
        ids(&bobs.1["chunk"]).contains(&"$hidden".to_owned()),
        "Bob still sees his own message"
    );
}

#[tokio::test]
async fn messages_fills_the_page_past_hidden_events() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = ignoring(db.pool()).await;

    let page = as_alice(&scene, &format!("/v3/rooms/{ROOM}/messages?dir=b&limit=2")).await;

    assert_eq!(page.0, StatusCode::OK, "{}", page.1);
    assert_eq!(
        ids(&page.1["chunk"]),
        vec!["$shown".to_owned(), "$before".to_owned()],
        "the hidden message is skipped, not counted"
    );
}

#[tokio::test]
async fn event_of_an_ignored_sender_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = ignoring(db.pool()).await;

    let hidden = as_alice(&scene, &format!("/v3/rooms/{ROOM}/event/$hidden")).await;
    let shown = as_alice(&scene, &format!("/v3/rooms/{ROOM}/event/$shown")).await;
    let state = as_alice(&scene, &format!("/v3/rooms/{ROOM}/event/$bob_join")).await;

    assert_error(&hidden, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(shown.0, StatusCode::OK, "{}", shown.1);
    assert_eq!(state.0, StatusCode::OK, "state events stay: {}", state.1);
}

#[tokio::test]
async fn context_skips_the_ignored_users_events_and_refuses_them_as_the_centre() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = ignoring(db.pool()).await;

    let centre = as_alice(&scene, &format!("/v3/rooms/{ROOM}/context/$hidden")).await;
    let around = as_alice(&scene, &format!("/v3/rooms/{ROOM}/context/$before")).await;

    assert_error(&centre, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(around.0, StatusCode::OK, "{}", around.1);
    assert_eq!(
        ids(&around.1["events_after"]),
        vec!["$shown".to_owned()],
        "the hidden message is not in the context"
    );
}

#[tokio::test]
async fn timestamp_to_event_does_not_name_an_ignored_users_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let scene = ignoring(db.pool()).await;
    let hidden = crate::models::matrix_event::get(&scene.state.db, "$hidden")
        .await
        .expect("the read works")
        .expect("the event is stored");
    let ts = hidden.origin_server_ts;

    let found = as_alice(
        &scene,
        &format!("/v1/rooms/{ROOM}/timestamp_to_event?dir=f&ts={ts}"),
    )
    .await;

    assert_eq!(found.0, StatusCode::OK, "{}", found.1);
    assert_eq!(found.1["event_id"], "$shown", "the next visible event");
}
