//! Tests that key uploads queue EDUs for the servers sharing a room with the uploader.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    Session,
    cross_signing::{CrossKeys, upload_cross_keys},
    device_keys, sign_in, upload_done,
};
use crate::{matrix::state_handle::MatrixState, state::AppState, test_support::app_state};

/// A user of a server that shares a room with the uploader.
const BOB: &str = "@bob:remote.test";

/// A state running Matrix, so uploads reach federation.
async fn matrix_state(pool: &PgPool) -> AppState {
    let base = app_state(pool);
    let matrix = MatrixState::load(pool, &base.config.matrix, &base.http_client)
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..base
    }
}

/// Joins `user` to the room `!shared:test`.
async fn join(pool: &PgPool, user: &str) {
    sqlx::query(
        "INSERT INTO matrix_memberships
             (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ('!shared:test', $1, 'join', $2, 1, $1)",
    )
    .bind(user)
    .bind(format!("$join{user}"))
    .execute(pool)
    .await
    .map(drop)
    .expect("the membership is stored");
}

/// A signed-in user who shares a room with Bob.
async fn alice_with_bob(pool: &PgPool, state: &AppState, name: &str) -> Session {
    let alice = sign_in(pool, state, name).await;
    join(pool, &alice.matrix_id).await;
    join(pool, BOB).await;
    alice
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

/// Uploading device keys queues an `m.device_list_update` with the keys.
#[tokio::test]
async fn a_device_key_upload_queues_a_device_list_update() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let alice = alice_with_bob(db.pool(), &state, "fo_up").await;
    let keys = device_keys(&alice, "curve-1");

    upload_done(&state, &alice, &json!({"device_keys": keys})).await;

    let edus = queued(db.pool()).await;
    assert_eq!(edus.len(), 1, "one EDU");
    let (server, edu) = &edus[0];
    assert_eq!(server, "remote.test", "for the server sharing a room");
    assert_eq!(edu["edu_type"], "m.device_list_update", "{edu}");
    let content = &edu["content"];
    assert_eq!(content["user_id"], alice.matrix_id, "{content}");
    assert_eq!(content["device_id"], "DEVICE1", "{content}");
    assert_eq!(content["keys"], keys, "{content}");
    assert!(content["stream_id"].is_i64(), "numbered: {content}");
    assert_eq!(content["prev_id"], json!([]), "{content}");
}

/// Uploading the same keys again changes nothing and queues nothing.
#[tokio::test]
async fn an_unchanged_upload_queues_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let alice = alice_with_bob(db.pool(), &state, "fo_same").await;
    let body = json!({"device_keys": device_keys(&alice, "curve-1")});
    upload_done(&state, &alice, &body).await;

    upload_done(&state, &alice, &body).await;

    assert_eq!(queued(db.pool()).await.len(), 1, "only the first upload");
}

/// Uploading cross-signing keys queues an `m.signing_key_update` without the user-signing key.
#[tokio::test]
async fn a_cross_signing_upload_queues_a_signing_key_update() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let alice = alice_with_bob(db.pool(), &state, "fo_cs").await;
    let keys = CrossKeys::new();
    let body = keys.body(&alice.matrix_id);

    upload_cross_keys(&state, &alice, &keys).await;

    assert_eq!(
        queued(db.pool()).await,
        [(
            "remote.test".to_owned(),
            json!({
                "edu_type": "m.signing_key_update",
                "content": {
                    "user_id": alice.matrix_id,
                    "master_key": body["master_key"],
                    "self_signing_key": body["self_signing_key"],
                },
            })
        )],
        "the master and self-signing keys, and no device-list update"
    );
}
