//! Tests of what the ignore list hides from `/sync`.

use serde_json::{Value, json};

use super::support::{Slot, World, joined, next_batch, ok_sync, timeline_ids, world};
use crate::matrix::{
    ignored_users::IGNORED_USER_LIST,
    sync::account_data::{AccountDataKey, set_account_data},
};

/// Sets `owner`'s ignore list to `ignored`.
pub(super) async fn ignore(world: &World, owner: &str, ignored: &[&str]) {
    let users: serde_json::Map<String, Value> = ignored
        .iter()
        .map(|user| ((*user).to_owned(), json!({})))
        .collect();
    let key = AccountDataKey {
        user_id: owner,
        room_id: None,
        event_type: IGNORED_USER_LIST,
    };
    set_account_data(&world.state, &key, &json!({"ignored_users": users}))
        .await
        .expect("the list stores");
}

#[tokio::test]
async fn an_ignored_senders_message_is_hidden_and_state_is_kept() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (alice, bob) = (world.alice.mxid.clone(), world.bob.mxid.clone());
    let room = world.room().await;
    let bob_join = world.join(&room, &bob).await;
    let hidden = world.message(&room, &bob, "from the ignored").await;
    let shown = world.message(&room, &alice, "from a friend").await;
    ignore(&world, &alice, &[bob.as_str()]).await;

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    let timeline = timeline_ids(&body, &room);
    assert!(!timeline.contains(&hidden), "the ignored message is gone");
    assert!(timeline.contains(&shown), "the friend's message stays");
    assert!(
        timeline.contains(&bob_join),
        "the ignored user's state event stays"
    );

    let bobs = ok_sync(&world.state, &world.bob, None, "").await;
    assert!(
        timeline_ids(&bobs, &room).contains(&hidden),
        "the list only changes Alice's view"
    );
}

#[tokio::test]
async fn an_incremental_sync_skips_a_room_whose_news_is_all_ignored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (alice, bob) = (world.alice.mxid.clone(), world.bob.mxid.clone());
    let room = world.room().await;
    let _bob_join = world.join(&room, &bob).await;
    ignore(&world, &alice, &[bob.as_str()]).await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);

    let _hidden = world.message(&room, &bob, "unseen").await;
    let quiet = ok_sync(&world.state, &world.alice, Some(&since), "").await;
    assert_eq!(
        quiet["rooms"]["join"],
        json!({}),
        "nothing visible happened"
    );

    let shown = world.message(&room, &alice, "seen").await;
    let body = ok_sync(&world.state, &world.alice, Some(&next_batch(&quiet)), "").await;
    assert_eq!(timeline_ids(&body, &room), vec![shown], "just the friend's");
}

#[tokio::test]
async fn own_events_are_not_hidden_even_when_the_user_ignores_themselves() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let own = world.message(&room, &alice, "mine").await;
    ignore(&world, &alice, &[alice.as_str()]).await;

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    assert!(
        timeline_ids(&body, &room).contains(&own),
        "Alice still sees her own message"
    );
}

#[tokio::test]
async fn a_server_notice_from_an_ignored_user_is_kept() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (alice, bob) = (world.alice.mxid.clone(), world.bob.mxid.clone());
    let room = world.room().await;
    let _bob_join = world.join(&room, &bob).await;
    let notice = world
        .send(
            &room,
            &bob,
            Slot::event("m.room.message"),
            &json!({"msgtype": "m.server_notice", "body": "maintenance"}),
        )
        .await;
    ignore(&world, &alice, &[bob.as_str()]).await;

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    assert!(
        timeline_ids(&body, &room).contains(&notice),
        "a server notice is never ignored"
    );
}

#[tokio::test]
async fn changing_the_list_sends_rooms_afresh_as_limited() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (alice, bob) = (world.alice.mxid.clone(), world.bob.mxid.clone());
    let room = world.room().await;
    let _bob_join = world.join(&room, &bob).await;
    let hidden = world.message(&room, &bob, "was ignored").await;
    ignore(&world, &alice, &[bob.as_str()]).await;
    let initial = ok_sync(&world.state, &world.alice, None, "").await;
    assert!(
        !timeline_ids(&initial, &room).contains(&hidden),
        "hidden while ignored"
    );
    let since = next_batch(&initial);

    let still = ok_sync(&world.state, &world.alice, Some(&since), "").await;
    assert_eq!(
        still["rooms"]["join"],
        json!({}),
        "an unchanged list is quiet"
    );

    ignore(&world, &alice, &[]).await;
    let body = ok_sync(&world.state, &world.alice, Some(&since), "").await;

    let entry = joined(&body, &room);
    assert!(
        timeline_ids(&body, &room).contains(&hidden),
        "the un-ignored message is back"
    );
    assert_eq!(entry["timeline"]["limited"], json!(true), "a fresh view");
    assert!(
        entry["timeline"]["prev_batch"].is_string(),
        "there is a token to page back from"
    );

    let after = ok_sync(&world.state, &world.alice, Some(&next_batch(&body)), "").await;
    assert_eq!(
        after["rooms"]["join"],
        json!({}),
        "the refresh happens once"
    );
}
