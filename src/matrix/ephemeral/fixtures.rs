//! Test support for the receipt tests: rooms, events, members and signed-in users.

use serde_json::json;
use sqlx::PgPool;

use crate::{
    matrix::sync::account_data::{AccountDataKey, stored_content},
    models::{
        matrix_account, matrix_device,
        matrix_event::{self, NewMatrixEvent},
        matrix_room_state::{self, StateChange},
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
};

/// The room the receipt tests share.
pub const ROOM: &str = "!room:example.test";

/// Stores a non-state event in `room_id`; later events get later stream orderings.
///
/// # Panics
///
/// If the database fails or the event ID is already stored.
pub async fn store_event(pool: &PgPool, room_id: &str, event_id: &str) {
    let pdu = json!({"type": "m.room.message", "content": {"body": "hi"}});
    let new = NewMatrixEvent {
        event_id,
        room_id,
        kind: "m.room.message",
        state_key: None,
        sender: "@sender:example.test",
        origin_server_ts: 1_700_000_000_000,
        depth: 1,
        topological_ordering: 1,
        json: &pdu,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut tx = pool.begin().await.expect("a transaction begins");
    let stored = matrix_event::insert(&mut tx, &new)
        .await
        .expect("the event inserts");
    tx.commit().await.expect("the transaction commits");
    assert!(stored.is_some(), "the event {event_id} was new");
}

/// Makes `user_id` a joined member of `room_id`.
///
/// # Panics
///
/// If the database fails or the user already joined.
pub async fn join(pool: &PgPool, room_id: &str, user_id: &str) {
    let event_id = format!("$join-{room_id}-{user_id}");
    let pdu = json!({
        "type": "m.room.member",
        "state_key": user_id,
        "content": {"membership": "join"},
    });
    let new = NewMatrixEvent {
        event_id: &event_id,
        room_id,
        kind: "m.room.member",
        state_key: Some(user_id),
        sender: user_id,
        origin_server_ts: 1_700_000_000_000,
        depth: 1,
        topological_ordering: 1,
        json: &pdu,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut tx = pool.begin().await.expect("a transaction begins");
    let stored = matrix_event::insert(&mut tx, &new)
        .await
        .expect("the member event inserts");
    assert!(stored.is_some(), "the member event was new");
    let change = StateChange {
        kind: "m.room.member",
        state_key: user_id,
        event_id: Some(&event_id),
    };
    matrix_room_state::apply_current_state_delta(&mut tx, room_id, &[change])
        .await
        .expect("the delta applies");
    tx.commit().await.expect("the transaction commits");
}

/// A signed-in Matrix user.
#[derive(Debug)]
pub struct Signed {
    /// The access token string.
    pub token: String,
    /// The full Matrix user ID.
    pub user_id: String,
}

/// A user named `nickname` with a Matrix account and a token bound to a device.
///
/// # Panics
///
/// If the database fails or the nickname is already taken.
pub async fn signed(pool: &PgPool, state: &AppState, nickname: &str) -> Signed {
    let user = local_user(pool, nickname).await;
    let app = create_app(
        pool,
        &NewOauthApp {
            client_name: "matrix-client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("app");
    let token = create_token(
        pool,
        &NewToken {
            user_id: Some(user.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        token: token.token,
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
    }
}

/// The event `user_id`'s `m.fully_read` marker in `room_id` points at, if one is set.
///
/// # Panics
///
/// If the database fails.
pub async fn fully_read(pool: &PgPool, room_id: &str, user_id: &str) -> Option<String> {
    let key = AccountDataKey {
        user_id,
        room_id: Some(room_id),
        event_type: "m.fully_read",
    };
    let content = stored_content(pool, &key).await.expect("the query runs")?;
    content["event_id"].as_str().map(str::to_owned)
}
