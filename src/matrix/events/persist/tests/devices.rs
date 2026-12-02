//! Tests of the device-list step of the pipeline: what a join does to the device lists.

use super::*;
use crate::{
    models::{matrix_account, matrix_device, matrix_remote_device},
    test_fixtures::local_user,
};

/// A room on a state whose own server name is the one the tests sign as.
async fn room_here(pool: &PgPool) -> Room {
    let mut config = Config::for_tests();
    config.matrix.server_name = SERVER.to_owned();
    Room::on(app_with(pool, config)).await
}

/// The number of stream rows of `user_id`.
async fn stream_rows(pool: &PgPool, user_id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM matrix_device_list_stream WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("the stream counts")
}

/// The EDUs queued, as the destination and the EDU, oldest first.
async fn queued_edus(pool: &PgPool) -> Vec<(String, Value)> {
    sqlx::query_as(
        "SELECT destination, payload FROM matrix_federation_outbox
          WHERE kind = 'edu' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .expect("the outbox reads")
}

/// A membership event of `user` with `content`.
async fn member(room: &Room, user: &str, content: &Value) -> Pdu {
    room.send(user, "m.room.member", Some(user), content).await
}

#[tokio::test]
async fn a_remote_user_joining_a_room_with_a_local_user_is_recorded_as_changed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = room_here(db.pool()).await;

    room.remote_joins(REMOTE_A).await;

    assert_eq!(stream_rows(db.pool(), REMOTE_A).await, 1, "a change");
    let row = matrix_remote_device::stream_row(db.pool(), REMOTE_A)
        .await
        .expect("the row reads")
        .expect("a row exists");
    assert!(row.stale, "the cached list is not served");
}

#[tokio::test]
async fn a_profile_change_of_a_member_is_not_a_join() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = room_here(db.pool()).await;
    room.remote_joins(REMOTE_A).await;

    let rename = member(
        &room,
        REMOTE_A,
        &json!({"membership": "join", "displayname": "Ann"}),
    )
    .await;
    room.accept(&rename).await;

    assert_eq!(
        stream_rows(db.pool(), REMOTE_A).await,
        1,
        "no second change"
    );
}

#[tokio::test]
async fn a_remote_user_rejoining_is_recorded_as_changed_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = room_here(db.pool()).await;
    room.remote_joins(REMOTE_A).await;
    let leave = member(&room, REMOTE_A, &json!({"membership": "leave"})).await;
    room.accept(&leave).await;

    room.remote_joins(REMOTE_A).await;

    assert_eq!(stream_rows(db.pool(), REMOTE_A).await, 2, "once per join");
}

#[tokio::test]
async fn a_local_user_joining_a_room_with_a_remote_server_sends_the_devices_there() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = room_here(db.pool()).await;
    let user = local_user(db.pool(), "bob").await;
    let wrote = matrix_account::insert_new(db.pool(), user.id, "bob")
        .await
        .expect("the account writes");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(db.pool(), user.id, "BOBDEVICE", None)
        .await
        .expect("the device writes");
    room.remote_joins(REMOTE_A).await;

    room.bob_joins().await;

    let edus = queued_edus(db.pool()).await;
    let to_a: Vec<&Value> = edus
        .iter()
        .filter(|(destination, _)| destination == "a.test")
        .map(|(_, edu)| edu)
        .collect();
    assert_eq!(to_a.len(), 1, "one device, one EDU: {edus:?}");
    assert_eq!(to_a[0]["edu_type"], "m.device_list_update");
    assert_eq!(to_a[0]["content"]["user_id"], BOB);
    assert_eq!(to_a[0]["content"]["device_id"], "BOBDEVICE");
}

#[tokio::test]
async fn remote_joins_send_no_device_updates_of_ours() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let room = room_here(db.pool()).await;
    let user = local_user(db.pool(), "bob").await;
    let wrote = matrix_account::insert_new(db.pool(), user.id, "bob")
        .await
        .expect("the account writes");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(db.pool(), user.id, "BOBDEVICE", None)
        .await
        .expect("the device writes");
    room.bob_joins().await;
    room.remote_joins(REMOTE_A).await;
    assert!(
        queued_edus(db.pool()).await.is_empty(),
        "a remote user's join sends no device list of ours"
    );

    room.remote_joins(REMOTE_A2).await;

    assert!(
        queued_edus(db.pool()).await.is_empty(),
        "nothing changed for the server that shares the room already"
    );
}
