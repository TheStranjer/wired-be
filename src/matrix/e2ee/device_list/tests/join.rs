//! Tests of what a user's join to a room does to the device lists.

use serde_json::{Value, json};
use sqlx::PgPool;

use super::{OTHER_ROOM, ROOM, matrix_app, now, person, set_membership};
use crate::{
    matrix::e2ee::device_list::{device_list_changes, join::user_joined},
    models::{matrix_account, matrix_device, matrix_remote_device},
};

/// A user of a server that has a member in the room.
const BOB: &str = "@bob:remote.test";
/// A second user of that server.
const DORA: &str = "@dora:remote.test";
/// A user of another server.
const ERIN: &str = "@erin:other.test";

/// The queued EDUs of the outbox: the destination and the EDU, oldest first.
async fn queued(pool: &PgPool) -> Vec<(String, Value)> {
    sqlx::query_as(
        "SELECT destination, payload FROM matrix_federation_outbox
          WHERE kind = 'edu' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .expect("the outbox reads")
}

/// The stream rows of `user_id`: id, device and whether it was sent, oldest first.
async fn rows(pool: &PgPool, user_id: &str) -> Vec<(i64, Option<String>, bool)> {
    sqlx::query_as(
        "SELECT stream_id, device_id, federated FROM matrix_device_list_stream
          WHERE user_id = $1 ORDER BY stream_id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .expect("the stream reads")
}

/// Whether the cached device list of `user_id` is marked stale.
async fn is_stale(pool: &PgPool, user_id: &str) -> bool {
    matrix_remote_device::stream_row(pool, user_id)
        .await
        .expect("the row reads")
        .is_some_and(|row| row.stale)
}

/// Caches a fresh, empty device list of `user_id` as of stream id 5.
async fn cache_fresh(pool: &PgPool, user_id: &str) {
    let mut conn = pool.acquire().await.expect("a connection");
    matrix_remote_device::set_stream(&mut conn, user_id, 5)
        .await
        .expect("the stream is set");
}

/// A local user who joins a room with a server that shared none with them sends each device there.
#[tokio::test]
async fn a_join_sends_every_device_to_the_new_servers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "jo_a").await;
    let row = matrix_account::get_by_localpart(db.pool(), "jo_a")
        .await
        .expect("the account reads")
        .expect("the account exists")
        .user_id;
    let _second = matrix_device::upsert(db.pool(), row, "DEVICE2", None)
        .await
        .expect("a second device");
    set_membership(db.pool(), ROOM, BOB, "join").await;
    set_membership(db.pool(), ROOM, ERIN, "join").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;

    user_joined(&state, ROOM, &alice.id).await.expect("handled");

    let sent = rows(db.pool(), &alice.id).await;
    assert_eq!(sent.len(), 2, "one row per device: {sent:?}");
    assert!(sent.iter().all(|(_, _, federated)| *federated), "sent");
    let edus = queued(db.pool()).await;
    assert_eq!(edus.len(), 4, "two devices for each of two servers");
    let to_bob: Vec<&Value> = edus
        .iter()
        .filter(|(destination, _)| destination == "remote.test")
        .map(|(_, edu)| edu)
        .collect();
    assert_eq!(to_bob.len(), 2, "both devices reach the server");
    let [first, second] = [to_bob[0], to_bob[1]];
    assert_eq!(first["edu_type"], "m.device_list_update");
    assert_eq!(first["content"]["user_id"], alice.id);
    assert_eq!(first["content"]["stream_id"], sent[0].0);
    assert_eq!(second["content"]["stream_id"], sent[1].0);
    assert!(
        second["content"]["prev_id"]
            .as_array()
            .expect("prev_id is a list")
            .contains(&json!(sent[0].0)),
        "the second update follows the first"
    );
    let mut devices: Vec<&str> = [first, second]
        .iter()
        .map(|edu| edu["content"]["device_id"].as_str().expect("a device"))
        .collect();
    devices.sort_unstable();
    assert_eq!(devices, ["DEVICE1", "DEVICE2"], "every device is sent");
}

/// A server that already shares another room with the user is not told again.
#[tokio::test]
async fn a_join_sends_nothing_to_servers_that_already_share_a_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "jo_k").await;
    set_membership(db.pool(), OTHER_ROOM, &alice.id, "join").await;
    set_membership(db.pool(), OTHER_ROOM, BOB, "join").await;
    set_membership(db.pool(), ROOM, BOB, "join").await;
    set_membership(db.pool(), ROOM, ERIN, "join").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;

    user_joined(&state, ROOM, &alice.id).await.expect("handled");

    let edus = queued(db.pool()).await;
    assert_eq!(edus.len(), 1, "only the new server is told");
    assert_eq!(edus[0].0, "other.test", "the server that shared no room");
}

/// A join of a room with local users only sends and records nothing.
#[tokio::test]
async fn a_join_to_a_local_room_sends_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "jo_l").await;
    let carol = person(&state, "jo_c").await;
    set_membership(db.pool(), ROOM, &carol.id, "join").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;

    user_joined(&state, ROOM, &alice.id).await.expect("handled");

    assert!(queued(db.pool()).await.is_empty(), "nobody to tell");
    assert!(rows(db.pool(), &alice.id).await.is_empty(), "no change");
}

/// A user without a Matrix account has no devices to send.
#[tokio::test]
async fn a_join_of_a_user_without_devices_sends_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let ghost = format!("@ghost:{}", state.config.matrix.server_name);
    set_membership(db.pool(), ROOM, BOB, "join").await;
    set_membership(db.pool(), ROOM, &ghost, "join").await;

    user_joined(&state, ROOM, &ghost).await.expect("handled");

    assert!(queued(db.pool()).await.is_empty(), "no devices");
    assert!(rows(db.pool(), &ghost).await.is_empty(), "no rows");
}

/// A remote user who joins a local user's room is recorded as changed and refetched.
#[tokio::test]
async fn a_remote_join_marks_the_user_changed_and_stale() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "jo_r").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;
    cache_fresh(db.pool(), BOB).await;
    set_membership(db.pool(), ROOM, BOB, "join").await;

    user_joined(&state, ROOM, BOB).await.expect("handled");

    assert!(is_stale(db.pool(), BOB).await, "the old copy is not served");
    assert_eq!(
        rows(db.pool(), BOB).await.len(),
        1,
        "the change is recorded"
    );
    assert!(
        queued(db.pool()).await.is_empty(),
        "a remote user sends nothing"
    );
}

/// A remote user who already shares another room with a local user is not disturbed.
#[tokio::test]
async fn a_remote_join_of_a_tracked_user_changes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "jo_t").await;
    set_membership(db.pool(), OTHER_ROOM, &alice.id, "join").await;
    set_membership(db.pool(), OTHER_ROOM, BOB, "join").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;
    cache_fresh(db.pool(), BOB).await;
    set_membership(db.pool(), ROOM, BOB, "join").await;

    user_joined(&state, ROOM, BOB).await.expect("handled");

    assert!(!is_stale(db.pool(), BOB).await, "the copy is still current");
    assert!(rows(db.pool(), BOB).await.is_empty(), "nothing changed");
}

/// A remote user joining a room without a local member is not tracked.
#[tokio::test]
async fn a_remote_join_without_local_members_changes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    set_membership(db.pool(), ROOM, DORA, "join").await;
    set_membership(db.pool(), ROOM, BOB, "join").await;

    user_joined(&state, ROOM, BOB).await.expect("handled");

    assert!(rows(db.pool(), BOB).await.is_empty(), "nobody to tell");
    assert!(!is_stale(db.pool(), BOB).await, "nothing cached");
}

/// The first local user to join a room puts its remote members under tracking again.
#[tokio::test]
async fn the_first_local_join_refetches_the_remote_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "jo_f").await;
    let carol = person(&state, "jo_g").await;
    cache_fresh(db.pool(), BOB).await;
    cache_fresh(db.pool(), DORA).await;
    set_membership(db.pool(), OTHER_ROOM, &carol.id, "join").await;
    set_membership(db.pool(), OTHER_ROOM, DORA, "join").await;
    set_membership(db.pool(), ROOM, BOB, "join").await;
    set_membership(db.pool(), ROOM, DORA, "join").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;

    user_joined(&state, ROOM, &alice.id).await.expect("handled");

    assert!(is_stale(db.pool(), BOB).await, "bob was not tracked");
    assert!(
        !is_stale(db.pool(), DORA).await,
        "dora shares a room with carol already"
    );
}

/// A second local user joining leaves the remote members' copies alone.
#[tokio::test]
async fn a_later_local_join_keeps_the_remote_members_tracked() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "jo_h").await;
    let carol = person(&state, "jo_i").await;
    cache_fresh(db.pool(), BOB).await;
    set_membership(db.pool(), ROOM, BOB, "join").await;
    set_membership(db.pool(), ROOM, &carol.id, "join").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;

    user_joined(&state, ROOM, &alice.id).await.expect("handled");

    assert!(!is_stale(db.pool(), BOB).await, "carol already tracked bob");
}

/// A remote user who left and rejoined inside one sync range is in `changed`, and not in `left`.
#[tokio::test]
async fn a_remote_rejoin_inside_the_range_is_reported_as_changed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "jo_j").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;
    set_membership(db.pool(), ROOM, BOB, "join").await;
    let since = now(db.pool()).await;
    set_membership(db.pool(), ROOM, BOB, "leave").await;
    set_membership(db.pool(), ROOM, BOB, "join").await;
    user_joined(&state, ROOM, BOB).await.expect("handled");
    let until = now(db.pool()).await;

    let changes = device_list_changes(db.pool(), &alice.id, since, until)
        .await
        .expect("the changes read");

    assert!(changes.changed.contains(BOB), "bob is changed again");
    assert!(changes.left.is_empty(), "bob still shares the room");
}
