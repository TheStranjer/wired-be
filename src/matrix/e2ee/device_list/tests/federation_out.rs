//! Tests of the device-list and signing-key EDUs a local user's changes queue for other servers.

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{OTHER_ROOM, ROOM, matrix_app, person, set_membership};
use crate::{
    matrix::e2ee::{
        device_list::{
            federation::{ChangedSigningKeys, send_signing_key_update},
            mark_device_list_changed, notify_device_list_change, record_device_list_change,
            record_device_update,
        },
        devices::delete_device_fully,
        keys::store_device_keys,
    },
    models::{matrix_account, matrix_device},
    state::AppState,
};

/// A user of a server that shares a room with the local user.
const BOB: &str = "@bob:remote.test";

/// A local account with a device, in a room with Bob.
struct Setup {
    /// The state under test.
    state: AppState,
    /// The account's Matrix user ID.
    id: String,
    /// The account's row id.
    row: Uuid,
}

/// A state and an account `name` that shares a room with Bob.
///
/// A user of an unrelated server is in a room of their own.
async fn setup(pool: &PgPool, name: &str) -> Setup {
    let state = matrix_app(pool).await;
    let alice = person(&state, name).await;
    set_membership(pool, ROOM, &alice.id, "join").await;
    set_membership(pool, ROOM, BOB, "join").await;
    set_membership(pool, OTHER_ROOM, "@carol:unrelated.test", "join").await;
    let row = matrix_account::get_by_localpart(pool, name)
        .await
        .expect("the account reads")
        .expect("the account exists")
        .user_id;
    Setup {
        state,
        id: alice.id,
        row,
    }
}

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

/// The stream ids of the rows of `user_id`, oldest first.
async fn stream_ids(pool: &PgPool, user_id: &str) -> Vec<i64> {
    sqlx::query_scalar(
        "SELECT stream_id FROM matrix_device_list_stream WHERE user_id = $1 ORDER BY stream_id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .expect("the stream reads")
}

/// Records a change of `DEVICE1` of the account and notifies, as a handler does after its commit.
async fn change_device(setup: &Setup) {
    record_device_update(&setup.state.db, &setup.id, "DEVICE1", false)
        .await
        .expect("recorded");
    notify_device_list_change(&setup.state, &setup.id).await;
}

/// A change of a device is queued for the servers that share a room, and only for them.
#[tokio::test]
async fn a_device_change_is_queued_for_servers_sharing_a_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let alice = setup(db.pool(), "fo_a").await;

    change_device(&alice).await;

    let ids = stream_ids(db.pool(), &alice.id).await;
    assert_eq!(
        queued(db.pool()).await,
        [(
            "remote.test".to_owned(),
            json!({
                "edu_type": "m.device_list_update",
                "content": {
                    "user_id": alice.id,
                    "device_id": "DEVICE1",
                    "stream_id": ids[0],
                    "prev_id": [],
                },
            })
        )],
        "one EDU, for the server that shares a room, not ours and not the unrelated one"
    );
}

/// `prev_id` names the user's earlier changes, so the receiver can spot a gap.
#[tokio::test]
async fn updates_carry_the_previous_ids() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let alice = setup(db.pool(), "fo_p").await;

    change_device(&alice).await;
    record_device_list_change(db.pool(), &alice.id)
        .await
        .expect("a change with no device");
    notify_device_list_change(&alice.state, &alice.id).await;
    assert_eq!(queued(db.pool()).await.len(), 1, "no device, no EDU");
    change_device(&alice).await;

    let ids = stream_ids(db.pool(), &alice.id).await;
    assert_eq!(ids.len(), 3, "three changes were recorded");
    let edus = queued(db.pool()).await;
    assert_eq!(edus.len(), 2, "the second device change is sent");
    let second = &edus[1].1;
    assert_eq!(second["content"]["stream_id"], ids[2], "the newest row");
    assert_eq!(
        second["content"]["prev_id"],
        json!([ids[0], ids[1]]),
        "it follows the last device update and the change after it"
    );
    let first = &edus[0].1;
    assert_eq!(
        first["content"]["prev_id"],
        json!([]),
        "the first follows nothing"
    );
}

/// The EDU carries the device's keys and display name.
#[tokio::test]
async fn the_edu_carries_keys_and_display_name() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let alice = setup(db.pool(), "fo_k").await;
    let keys = json!({
        "user_id": alice.id,
        "device_id": "DEVICE1",
        "algorithms": ["m.megolm.v1.aes-sha2"],
        "keys": {"curve25519:DEVICE1": "curve", "ed25519:DEVICE1": "ed"},
    });
    let mut conn = db.pool().acquire().await.expect("a connection");
    let stored = store_device_keys(&mut conn, alice.row, "DEVICE1", &keys)
        .await
        .expect("keys stored");
    assert!(stored.changed(), "the keys are new");
    let renamed = matrix_device::rename(db.pool(), alice.row, "DEVICE1", "Phone")
        .await
        .expect("renamed");
    assert!(renamed, "the device exists");

    change_device(&alice).await;

    let edus = queued(db.pool()).await;
    assert_eq!(edus.len(), 1, "one EDU");
    let content = &edus[0].1["content"];
    assert_eq!(content["keys"], keys, "the device keys");
    assert_eq!(content["device_display_name"], "Phone", "the name");
    assert!(content.get("deleted").is_none(), "not deleted");
}

/// A deleted device is sent as `deleted: true` with no keys.
#[tokio::test]
async fn a_deleted_device_is_sent_as_deleted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let alice = setup(db.pool(), "fo_d").await;
    let mut tx = db.pool().begin().await.expect("a transaction");
    let removed = delete_device_fully(&mut tx, alice.row, &alice.id, "DEVICE1")
        .await
        .expect("deleted");
    assert!(removed, "the device existed");
    tx.commit().await.expect("committed");

    notify_device_list_change(&alice.state, &alice.id).await;

    let ids = stream_ids(db.pool(), &alice.id).await;
    assert_eq!(
        queued(db.pool()).await,
        [(
            "remote.test".to_owned(),
            json!({
                "edu_type": "m.device_list_update",
                "content": {
                    "user_id": alice.id,
                    "device_id": "DEVICE1",
                    "stream_id": ids[0],
                    "prev_id": [],
                    "deleted": true,
                },
            })
        )],
        "the deletion"
    );
}

/// A change is sent once, however often the user is notified.
#[tokio::test]
async fn a_change_is_sent_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let alice = setup(db.pool(), "fo_o").await;

    change_device(&alice).await;
    notify_device_list_change(&alice.state, &alice.id).await;
    notify_device_list_change(&alice.state, &alice.id).await;

    assert_eq!(queued(db.pool()).await.len(), 1, "queued once");
}

/// A user who shares no room with another server queues nothing.
#[tokio::test]
async fn no_server_shares_a_room_so_nothing_is_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alone = person(&state, "fo_alone").await;
    set_membership(db.pool(), ROOM, &alone.id, "join").await;
    set_membership(db.pool(), ROOM, BOB, "leave").await;
    record_device_update(&state.db, &alone.id, "DEVICE1", false)
        .await
        .expect("recorded");

    notify_device_list_change(&state, &alone.id).await;

    assert!(queued(db.pool()).await.is_empty(), "nothing queued");
}

/// A change of a remote user's cached devices is never sent on.
#[tokio::test]
async fn a_remote_users_change_is_not_sent() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let alice = setup(db.pool(), "fo_r").await;

    mark_device_list_changed(&alice.state, BOB)
        .await
        .expect("marked");
    record_device_update(&alice.state.db, BOB, "BOBDEVICE", false)
        .await
        .expect("recorded");
    notify_device_list_change(&alice.state, BOB).await;

    assert!(queued(db.pool()).await.is_empty(), "nothing queued");
}

/// A signing key update carries the changed keys to the servers sharing a room.
#[tokio::test]
async fn signing_keys_are_queued() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let alice = setup(db.pool(), "fo_s").await;
    let master = json!({"user_id": alice.id, "usage": ["master"], "keys": {"ed25519:m": "m"}});
    let both = ChangedSigningKeys {
        master: Some(&master),
        self_signing: Some(&master),
    };

    send_signing_key_update(&alice.state, &alice.id, ChangedSigningKeys::default())
        .await
        .expect("nothing to send");
    assert!(queued(db.pool()).await.is_empty(), "no key, no EDU");
    send_signing_key_update(&alice.state, &alice.id, both)
        .await
        .expect("queued");
    send_signing_key_update(&alice.state, BOB, both)
        .await
        .expect("a remote user's keys are not ours to send");

    assert_eq!(
        queued(db.pool()).await,
        [(
            "remote.test".to_owned(),
            json!({
                "edu_type": "m.signing_key_update",
                "content": {
                    "user_id": alice.id,
                    "master_key": master,
                    "self_signing_key": master,
                },
            })
        )],
        "one EDU, for the local user"
    );
}
