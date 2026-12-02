//! Tests of the account data and presence sections of a sync, and of its positions.

use std::sync::Arc;

use serde_json::{Value, json};

use super::support::{filter_query, joined, next_batch, ok_sync, shared_room, world};
use crate::{
    config::Toggle,
    matrix::sync::{
        account_data::{AccountDataKey, set_account_data, update_tags},
        token::StreamToken,
    },
    models::matrix_push_rule::{RuleOverride, upsert_override},
};

/// The sorted event types of a list of events.
fn types(events: &Value) -> Vec<String> {
    let mut kinds: Vec<String> = events
        .as_array()
        .map_or_default(Vec::as_slice)
        .iter()
        .map(|event| event["type"].as_str().unwrap_or_default().to_owned())
        .collect();
    kinds.sort();
    kinds
}

/// The stream token of an answer.
fn token(body: &Value) -> StreamToken {
    next_batch(body).parse().expect("next_batch is a token")
}

/// The key of a global entry of `user_id`.
const fn global<'a>(user_id: &'a str, event_type: &'a str) -> AccountDataKey<'a> {
    AccountDataKey {
        user_id,
        room_id: None,
        event_type,
    }
}

#[tokio::test]
async fn an_initial_sync_has_all_the_account_data_and_the_push_rules() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let hello = world.message(&room, &alice, "hello").await;
    set_account_data(
        &world.state,
        &global(&alice, "m.direct"),
        &json!({"@bob:x": [room.id]}),
    )
    .await
    .expect("global account data is set");
    update_tags(&world.state, &alice, &room.id, |tags| {
        drop(tags.insert("m.favourite".to_owned(), json!({"order": 0.5})));
    })
    .await
    .expect("the tag is set");
    let marker = AccountDataKey {
        user_id: &alice,
        room_id: Some(&room.id),
        event_type: "m.fully_read",
    };
    set_account_data(&world.state, &marker, &json!({"event_id": hello}))
        .await
        .expect("the marker is set");

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    assert_eq!(
        types(&body["account_data"]["events"]),
        ["m.direct", "m.push_rules"],
        "global account data and the push rules"
    );
    let rules = body["account_data"]["events"]
        .as_array()
        .and_then(|events| events.iter().find(|event| event["type"] == "m.push_rules"))
        .expect("an m.push_rules event");
    assert!(
        rules["content"]["global"]["override"].is_array(),
        "the rules are the whole ruleset: {rules}"
    );
    assert_eq!(
        types(&joined(&body, &room)["account_data"]["events"]),
        ["m.fully_read", "m.tag"],
        "the room's markers and tags"
    );
    let tags = joined(&body, &room)["account_data"]["events"]
        .as_array()
        .and_then(|events| events.iter().find(|event| event["type"] == "m.tag"))
        .expect("an m.tag event");
    assert_eq!(
        tags["content"],
        json!({"tags": {"m.favourite": {"order": 0.5}}}),
        "the tag's content"
    );
}

#[tokio::test]
async fn an_incremental_sync_has_only_the_changed_account_data() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let start = ok_sync(&world.state, &world.alice, None, "").await;

    set_account_data(
        &world.state,
        &global(&alice, "m.direct"),
        &json!({"@bob:x": [room.id]}),
    )
    .await
    .expect("global account data is set");
    let global_only = ok_sync(&world.state, &world.alice, Some(&next_batch(&start)), "").await;
    assert_eq!(
        types(&global_only["account_data"]["events"]),
        ["m.direct"],
        "only the change, and no push rules"
    );
    assert!(joined(&global_only, &room).is_null(), "no room is sent");
    assert!(
        token(&global_only).account_data > token(&start).account_data,
        "the account data position advanced"
    );

    update_tags(&world.state, &alice, &room.id, |tags| {
        drop(tags.insert("u.work".to_owned(), json!({})));
    })
    .await
    .expect("the tag is set");
    let room_only = ok_sync(
        &world.state,
        &world.alice,
        Some(&next_batch(&global_only)),
        "",
    )
    .await;
    assert!(
        types(&room_only["account_data"]["events"]).is_empty(),
        "no global change"
    );
    let entry = joined(&room_only, &room);
    assert_eq!(
        types(&entry["account_data"]["events"]),
        ["m.tag"],
        "the room is sent for its account data"
    );
    assert_eq!(
        entry["timeline"]["events"],
        json!([]),
        "without any timeline event"
    );

    let quiet = ok_sync(
        &world.state,
        &world.alice,
        Some(&next_batch(&room_only)),
        "",
    )
    .await;
    assert!(joined(&quiet, &room).is_null(), "nothing changed since");
}

#[tokio::test]
async fn a_push_rule_change_sends_the_push_rules() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let start = ok_sync(&world.state, &world.alice, None, "").await;
    let quiet = ok_sync(&world.state, &world.alice, Some(&next_batch(&start)), "").await;
    assert!(
        types(&quiet["account_data"]["events"]).is_empty(),
        "unchanged rules are not sent again"
    );

    upsert_override(
        &world.state.db,
        world.alice.id,
        &RuleOverride {
            rule_id: ".m.rule.master".to_owned(),
            enabled: Some(true),
            actions: None,
        },
    )
    .await
    .expect("the override is written");
    let changed = ok_sync(&world.state, &world.alice, Some(&next_batch(&start)), "").await;

    assert_eq!(
        types(&changed["account_data"]["events"]),
        ["m.push_rules"],
        "the changed ruleset"
    );
    assert!(
        token(&changed).push_rules > token(&start).push_rules,
        "the push rules position advanced"
    );
}

#[tokio::test]
async fn presence_comes_from_users_who_share_a_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = world.room().await;
    let _joined = world.join(&room, &world.bob.mxid).await;
    let start = ok_sync(&world.state, &world.alice, None, "").await;
    let own = start["presence"]["events"].as_array().expect("a list");
    assert!(
        own.iter().all(|event| event["type"] == "m.presence"),
        "presence events: {own:?}"
    );
    assert!(
        own.iter()
            .any(|event| event["sender"] == json!(world.alice.mxid)),
        "the syncing user's own presence"
    );

    let _bob = ok_sync(&world.state, &world.bob, None, "set_presence=unavailable").await;
    let body = ok_sync(&world.state, &world.alice, Some(&next_batch(&start)), "").await;

    let events = body["presence"]["events"].as_array().expect("a list");
    assert_eq!(events.len(), 1, "one change: {events:?}");
    let event = events.first().expect("an event");
    assert_eq!(event["sender"], json!(world.bob.mxid), "Bob's presence");
    assert_eq!(event["content"]["presence"], "unavailable", "as Bob set it");
    assert!(
        token(&body).presence > token(&start).presence,
        "the presence position advanced"
    );
    let quiet = ok_sync(&world.state, &world.alice, Some(&next_batch(&body)), "").await;
    assert_eq!(
        quiet["presence"]["events"],
        json!([]),
        "presence is not repeated"
    );
}

#[tokio::test]
async fn the_filters_exclude_account_data_and_presence() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    set_account_data(
        &world.state,
        &global(&alice, "m.direct"),
        &json!({"@bob:x": [room.id]}),
    )
    .await
    .expect("global account data is set");
    update_tags(&world.state, &alice, &room.id, |tags| {
        drop(tags.insert("u.work".to_owned(), json!({})));
    })
    .await
    .expect("the tag is set");
    let filter = filter_query(&json!({
        "account_data": {"not_types": ["m.push_rules", "m.direct"]},
        "presence": {"not_types": ["m.presence"]},
        "room": {"account_data": {"not_types": ["m.tag"]}},
    }));

    let body = ok_sync(&world.state, &world.alice, None, &filter).await;

    assert_eq!(
        body["account_data"]["events"],
        json!([]),
        "global account data and push rules are excluded"
    );
    assert_eq!(
        body["presence"]["events"],
        json!([]),
        "presence is excluded"
    );
    assert_eq!(
        joined(&body, &room)["account_data"]["events"],
        json!([]),
        "room account data is excluded"
    );
    assert!(
        joined(&body, &room).is_object(),
        "an initial sync still lists the room"
    );

    let only_tags = filter_query(&json!({"room": {"account_data": {"types": ["m.tag"]}}}));
    let since = ok_sync(&world.state, &world.alice, None, "").await;
    update_tags(&world.state, &alice, &room.id, |tags| {
        drop(tags.insert("u.other".to_owned(), json!({})));
    })
    .await
    .expect("the tag is set");
    let incremental = ok_sync(
        &world.state,
        &world.alice,
        Some(&next_batch(&since)),
        &only_tags,
    )
    .await;
    assert_eq!(
        types(&joined(&incremental, &room)["account_data"]["events"]),
        ["m.tag"],
        "an allowed type passes"
    );
}

/// The senders of the presence events of an answer, sorted.
fn presence_senders(body: &Value) -> Vec<String> {
    let mut senders: Vec<String> = body["presence"]["events"]
        .as_array()
        .map_or_default(Vec::as_slice)
        .iter()
        .map(|event| event["sender"].as_str().unwrap_or_default().to_owned())
        .collect();
    senders.sort();
    senders
}

#[tokio::test]
async fn a_newly_joined_room_reports_the_presence_of_its_members_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = world.room().await;
    let _alice = ok_sync(&world.state, &world.alice, None, "").await;
    let start = ok_sync(&world.state, &world.bob, None, "").await;
    let _join = world.join(&room, &world.bob.mxid).await;

    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&start)), "").await;

    assert_eq!(
        presence_senders(&body),
        std::slice::from_ref(&world.alice.mxid),
        "Alice's unchanged presence reaches the joiner"
    );
    let quiet = ok_sync(&world.state, &world.bob, Some(&next_batch(&body)), "").await;
    assert_eq!(
        presence_senders(&quiet),
        Vec::<String>::new(),
        "it is not repeated"
    );
}

#[tokio::test]
async fn existing_members_see_the_presence_of_a_joiner_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = world.room().await;
    let _bob = ok_sync(&world.state, &world.bob, None, "").await;
    let start = ok_sync(&world.state, &world.alice, None, "").await;
    assert_eq!(
        presence_senders(&start),
        std::slice::from_ref(&world.alice.mxid),
        "Bob shares no room yet"
    );
    let _join = world.join(&room, &world.bob.mxid).await;

    let body = ok_sync(&world.state, &world.alice, Some(&next_batch(&start)), "").await;

    assert_eq!(
        presence_senders(&body),
        std::slice::from_ref(&world.bob.mxid),
        "Bob's unchanged presence reaches the existing member"
    );
    assert_eq!(
        body["presence"]["events"][0]["content"]["presence"], "online",
        "his current state"
    );
    let quiet = ok_sync(&world.state, &world.alice, Some(&next_batch(&body)), "").await;
    assert_eq!(
        presence_senders(&quiet),
        Vec::<String>::new(),
        "it is not repeated"
    );
}

#[tokio::test]
async fn a_changed_presence_of_a_newcomer_is_sent_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = world.room().await;
    let start = ok_sync(&world.state, &world.alice, None, "").await;
    let _join = world.join(&room, &world.bob.mxid).await;
    let _bob = ok_sync(&world.state, &world.bob, None, "set_presence=unavailable").await;

    let body = ok_sync(&world.state, &world.alice, Some(&next_batch(&start)), "").await;

    assert_eq!(
        presence_senders(&body),
        std::slice::from_ref(&world.bob.mxid),
        "one event for Bob, though two sources name him"
    );
}

#[tokio::test]
async fn presence_of_a_newly_shared_user_without_presence_is_not_invented() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = world.room().await;
    let start = ok_sync(&world.state, &world.alice, None, "").await;
    let _join = world.join(&room, &world.bob.mxid).await;

    let body = ok_sync(&world.state, &world.alice, Some(&next_batch(&start)), "").await;

    assert_eq!(
        presence_senders(&body),
        Vec::<String>::new(),
        "Bob never set or synced a presence"
    );
}

#[tokio::test]
async fn a_message_does_not_repeat_the_presence_of_the_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = shared_room(&world).await;
    let _bob = ok_sync(&world.state, &world.bob, None, "").await;
    let start = ok_sync(&world.state, &world.alice, None, "").await;
    let _message = world.message(&room, &bob, "hello").await;

    let body = ok_sync(&world.state, &world.alice, Some(&next_batch(&start)), "").await;

    assert_eq!(
        presence_senders(&body),
        Vec::<String>::new(),
        "no membership changed, so no presence is sent"
    );
}

#[tokio::test]
async fn presence_off_sends_no_presence_for_newcomers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut world = world(db.pool()).await;
    let mut config = (*world.state.config).clone();
    config.matrix.presence = Toggle::new(false);
    world.state.config = Arc::new(config);
    let room = world.room().await;
    let _alice = ok_sync(&world.state, &world.alice, None, "").await;
    let start = ok_sync(&world.state, &world.bob, None, "").await;
    let _join = world.join(&room, &world.bob.mxid).await;

    let body = ok_sync(&world.state, &world.bob, Some(&next_batch(&start)), "").await;

    assert_eq!(
        presence_senders(&body),
        Vec::<String>::new(),
        "MATRIX_PRESENCE=false turns presence off entirely"
    );
}
