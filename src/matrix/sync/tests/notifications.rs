//! Tests of the push actions the persist pipeline stores, `GET /notifications` and the cleanup job.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use chrono::Utc;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::support::{
    Room, Slot, User, World, counts, next_batch, ok_sync, read_to, shared_room, timeline_ids,
    unread, world,
};
use crate::{
    matrix::{
        client::notifications::router,
        events::persist::{PersistOptions, PersistOutcome, persist_event},
        push::actions::cleanup,
        room_version::SupportedRoomVersion,
    },
    state::AppState,
};

/// What the push action row of one event and user holds.
type StoredRow = (bool, bool, String);

/// The row of `event_id` for `user`, if one is stored.
async fn row(world: &World, event_id: &str, user: &User) -> Option<StoredRow> {
    sqlx::query_as::<_, StoredRow>(
        "SELECT notify, highlight, thread_id FROM matrix_event_push_actions
          WHERE event_id = $1 AND user_id = $2",
    )
    .bind(event_id)
    .bind(&user.mxid)
    .fetch_optional(&world.state.db)
    .await
    .expect("the row reads")
}

/// How many push action rows there are.
async fn row_count(world: &World) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_event_push_actions")
        .fetch_one(&world.state.db)
        .await
        .expect("the rows count")
}

/// `GET /_matrix/client/v3/notifications?{query}` as `who`.
async fn notifications(state: &AppState, who: &User, query: &str) -> (StatusCode, Value) {
    let app = Router::new()
        .nest("/_matrix/client", router())
        .with_state(state.clone());
    let request = Request::get(format!("/_matrix/client/v3/notifications?{query}"))
        .header(AUTHORIZATION, format!("Bearer {}", who.token))
        .body(Body::empty())
        .expect("the request is valid");
    let response = app.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body collects")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The event IDs of the notifications of an answer, in order.
fn listed(body: &Value) -> Vec<String> {
    body["notifications"]
        .as_array()
        .expect("a list of notifications")
        .iter()
        .map(|entry| {
            entry["event"]["event_id"]
                .as_str()
                .expect("an event id")
                .to_owned()
        })
        .collect()
}

/// Alice's room with Bob in it, and three messages to him: plain, a mention and plain again.
async fn conversation(world: &World) -> (Room, [String; 3]) {
    let room = shared_room(world).await;
    let alice = world.alice.mxid.clone();
    let first = world.message(&room, &alice, "one").await;
    let mention = world
        .send(
            &room,
            &alice,
            Slot::event("m.room.message"),
            &json!({
                "msgtype": "m.text",
                "body": "Bob!",
                "m.mentions": {"user_ids": [world.bob.mxid]},
            }),
        )
        .await;
    let third = world.message(&room, &alice, "three").await;
    (room, [first, mention, third])
}

#[tokio::test]
async fn a_live_event_is_stored_with_its_push_actions_and_queues_no_evaluation() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = shared_room(&world).await;
    let before = row_count(&world).await;
    let message = world.message(&room, &world.alice.mxid, "hello").await;

    assert_eq!(row_count(&world).await, before + 1, "one row for Bob");
    assert!(row(&world, &message, &world.bob).await.is_some());
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = $1")
        .bind("matrix.push_actions")
        .fetch_one(db.pool())
        .await
        .expect("the jobs read");
    assert_eq!(queued, 0, "nothing is left for a job to do");
}

#[tokio::test]
async fn the_sync_that_returns_a_message_counts_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = shared_room(&world).await;
    let since = next_batch(&ok_sync(&world.state, &world.bob, None, "").await);

    let message = world.message(&room, &world.alice.mxid, "hello").await;
    let body = ok_sync(&world.state, &world.bob, Some(&since), "").await;

    assert_eq!(timeline_ids(&body, &room), [message]);
    assert_eq!(unread(&body, &room), &counts(1, 0));
}

#[tokio::test]
async fn an_event_that_fails_evaluation_is_stored_without_push_actions() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = shared_room(&world).await;
    // Actions that are no list, on a default rule, make Bob's ruleset unreadable.
    sqlx::query(
        "INSERT INTO matrix_push_rule_overrides (user_id, rule_id, actions)
         VALUES ($1, '.m.rule.message', '5')",
    )
    .bind(world.bob.id)
    .execute(db.pool())
    .await
    .map(drop)
    .expect("the broken override inserts");
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);

    let message = world.message(&room, &world.alice.mxid, "still here").await;

    assert!(row(&world, &message, &world.bob).await.is_none(), "no row");
    let body = ok_sync(&world.state, &world.alice, Some(&since), "").await;
    assert_eq!(timeline_ids(&body, &room), [message], "the event is stored");
}

#[tokio::test]
async fn a_message_notifies_the_other_member_and_never_its_sender() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = shared_room(&world).await;
    let (alice, bob) = (&world.alice, &world.bob);
    let to_bob = world.message(&room, &alice.mxid, "plain").await;
    let to_alice = world.message(&room, &bob.mxid, "back").await;

    let plain = row(&world, &to_bob, bob).await.expect("Bob is notified");
    assert_eq!(plain, (true, false, "main".to_owned()), "a plain notify");
    assert!(
        row(&world, &to_bob, alice).await.is_none(),
        "Alice is not notified of her own message"
    );
    assert!(
        row(&world, &to_alice, bob).await.is_none(),
        "Bob is not notified of his own message"
    );
    assert!(row(&world, &to_alice, alice).await.is_some());
}

#[tokio::test]
async fn a_mention_is_stored_as_a_highlight() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (_room, [_first, mention, _third]) = conversation(&world).await;

    let stored = row(&world, &mention, &world.bob).await.expect("a row");

    assert_eq!(stored, (true, true, "main".to_owned()));
    let actions: Value = sqlx::query_scalar(
        "SELECT actions FROM matrix_event_push_actions WHERE event_id = $1 AND user_id = $2",
    )
    .bind(&mention)
    .bind(&world.bob.mxid)
    .fetch_one(db.pool())
    .await
    .expect("the actions read");
    let list = actions.as_array().expect("a list of actions");
    assert_eq!(list.first(), Some(&json!("notify")), "notify comes first");
    assert!(
        list.contains(&json!({"set_tweak": "highlight"})),
        "and the highlight tweak is there: {actions}"
    );
}

#[tokio::test]
async fn an_event_that_is_not_live_stores_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = shared_room(&world).await;
    let before = row_count(&world).await;
    let outlier = PersistOptions {
        outlier: true,
        ..PersistOptions::default()
    };
    let backfilled = PersistOptions {
        backfilled: true,
        ..PersistOptions::default()
    };

    for (body, options) in [("an outlier", outlier), ("from the past", backfilled)] {
        let content = json!({"msgtype": "m.text", "body": body});
        let pdu = world
            .build(
                &room,
                &world.alice.mxid,
                Slot::event("m.room.message"),
                &content,
            )
            .await;
        let outcome = persist_event(&world.state, SupportedRoomVersion::V11, &pdu, options)
            .await
            .expect("the event persists");

        assert!(
            matches!(outcome, PersistOutcome::Persisted { .. }),
            "{body} is stored"
        );
        assert_eq!(row_count(&world).await, before, "{body} notifies nobody");
    }
}

#[tokio::test]
async fn the_list_is_newest_first_with_read_and_the_event_in_client_format() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (room, [first, mention, third]) = conversation(&world).await;
    read_to(&world, &room, &world.bob, "m.read", &mention).await;

    let (status, body) = notifications(&world.state, &world.bob, "").await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(listed(&body), [third, mention, first], "newest first");
    let entries = body["notifications"].as_array().expect("a list");
    let reads: Vec<&Value> = entries.iter().map(|entry| &entry["read"]).collect();
    assert_eq!(
        reads,
        [&json!(false), &json!(true), &json!(true)],
        "read up to the receipt's event"
    );
    let newest = entries.first().expect("an entry");
    assert_eq!(newest["room_id"], json!(room.id));
    assert_eq!(newest["actions"][0], json!("notify"));
    assert_eq!(newest["event"]["type"], json!("m.room.message"));
    assert_eq!(newest["event"]["room_id"], json!(room.id));
    assert!(
        newest["ts"].as_i64().is_some_and(|ts| ts > 0),
        "a timestamp: {newest}"
    );
    assert!(body.get("next_token").is_none(), "everything fit");
}

#[tokio::test]
async fn only_highlight_lists_the_highlighted_notifications() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (_room, [_first, mention, _third]) = conversation(&world).await;

    let (status, body) = notifications(&world.state, &world.bob, "only=highlight").await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(listed(&body), [mention]);
    let (_status, other) = notifications(&world.state, &world.bob, "only=other").await;
    assert_eq!(listed(&other).len(), 3, "any other value lists everything");
}

#[tokio::test]
async fn the_list_pages_with_next_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (_room, [first, mention, third]) = conversation(&world).await;

    let (_status, page_one) = notifications(&world.state, &world.bob, "limit=2").await;
    assert_eq!(listed(&page_one), [third, mention], "the newest two");
    let token = page_one["next_token"].as_str().expect("more remain");

    let (status, page_two) =
        notifications(&world.state, &world.bob, &format!("limit=2&from={token}")).await;
    assert_eq!(status, StatusCode::OK, "{page_two}");
    assert_eq!(listed(&page_two), [first], "the rest");
    assert!(page_two.get("next_token").is_none(), "the end");
}

#[tokio::test]
async fn the_list_is_the_callers_own_and_a_bad_query_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (_room, [_first, _mention, _third]) = conversation(&world).await;

    let (_status, alices) = notifications(&world.state, &world.alice, "").await;
    assert!(listed(&alices).is_empty(), "Alice was notified of nothing");
    let (status, error) = notifications(&world.state, &world.bob, "from=abc").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["errcode"], json!("M_INVALID_PARAM"));
}

#[tokio::test]
async fn the_cleanup_deletes_rows_older_than_thirty_days_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (_room, [first, mention, third]) = conversation(&world).await;
    for (event, days) in [(&first, 31), (&mention, 29)] {
        sqlx::query(
            "UPDATE matrix_event_push_actions
                SET inserted_at = now() - make_interval(days => $2) WHERE event_id = $1",
        )
        .bind(event)
        .bind(days)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the row is back-dated");
    }

    let deleted = cleanup(&world.state, Utc::now())
        .await
        .expect("the cleanup runs");

    assert_eq!(deleted, 1, "only the row 31 days old");
    assert!(row(&world, &first, &world.bob).await.is_none(), "gone");
    assert!(row(&world, &mention, &world.bob).await.is_some(), "29 days");
    assert!(row(&world, &third, &world.bob).await.is_some(), "new");
    let again = cleanup(&world.state, Utc::now()).await.expect("runs again");
    assert_eq!(again, 0, "nothing more to delete");
}
