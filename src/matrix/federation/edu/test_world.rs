//! Test support for the typing and receipt EDU tests: a federating state and a room.
//!
//! The room [`ROOM`] has one local member, Alice (see [`local`]), and one
//! remote member each on [`SERVER_A`] ([`BOB`]) and [`SERVER_B`] ([`CAROL`]).

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    matrix::{ephemeral::fixtures::join, state_handle::MatrixState},
    models::{
        matrix_event::{self, NewMatrixEvent},
        matrix_federation_outbox::next_batch,
        matrix_room_state::{StateChange, apply_current_state_delta},
    },
    state::AppState,
    test_support::app_state_with,
};

/// The room the tests share.
pub(super) const ROOM: &str = "!room:a.test";
/// A remote server with a member in the room.
pub(super) const SERVER_A: &str = "a.test";
/// Another remote server with a member in the room.
pub(super) const SERVER_B: &str = "b.test";
/// The member on [`SERVER_A`].
pub(super) const BOB: &str = "@bob:a.test";
/// The member on [`SERVER_B`].
pub(super) const CAROL: &str = "@carol:b.test";
/// The real-time ceiling on a test that waits for a wakeup: a failsafe only.
pub(super) const FAILSAFE: Duration = Duration::from_secs(30);

/// A state over `pool` with Matrix loaded and federation on.
///
/// # Panics
///
/// If the Matrix state cannot be built.
pub(super) async fn federating_state(pool: &PgPool) -> AppState {
    matrix_state(pool, true).await
}

/// A state over `pool` with Matrix loaded and federation on or off.
///
/// # Panics
///
/// If the Matrix state cannot be built.
pub(super) async fn matrix_state(pool: &PgPool, federation: bool) -> AppState {
    let mut state = app_state_with(pool, |config| config.matrix.federation = federation.into());
    let matrix = MatrixState::load(pool, &state.config.matrix, &state.http_client)
        .await
        .expect("the Matrix state loads");
    state.matrix = Some(Arc::new(matrix));
    state
}

/// The user ID of the local user `nickname`.
pub(super) fn local(state: &AppState, nickname: &str) -> String {
    format!("@{nickname}:{}", state.config.matrix.server_name)
}

/// Joins the local Alice, [`BOB`] and [`CAROL`] to [`ROOM`]; returns Alice's user ID.
///
/// # Panics
///
/// If the database fails.
pub(super) async fn world(state: &AppState) -> String {
    let alice = local(state, "alice");
    for user in [alice.as_str(), BOB, CAROL] {
        join(&state.db, ROOM, user).await;
    }
    alice
}

/// The EDUs queued for `destination`, oldest first.
///
/// # Panics
///
/// If the database fails.
pub(super) async fn queued(pool: &PgPool, destination: &str) -> Vec<Value> {
    next_batch(pool, destination, 50, 100)
        .await
        .expect("the outbox is readable")
        .into_iter()
        .map(|row| row.payload)
        .collect()
}

/// Makes the event `event_id` with `content` the server ACL of `room_id`.
///
/// # Panics
///
/// If the database fails.
pub(super) async fn set_acl(pool: &PgPool, room_id: &str, event_id: &str, content: &Value) {
    let pdu = json!({
        "type": "m.room.server_acl",
        "state_key": "",
        "content": content,
    });
    let new = NewMatrixEvent {
        event_id,
        room_id,
        kind: "m.room.server_acl",
        state_key: Some(""),
        sender: "@admin:a.test",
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
        .expect("the ACL event inserts");
    assert!(stored.is_some(), "the ACL event was new");
    let change = StateChange {
        kind: "m.room.server_acl",
        state_key: "",
        event_id: Some(event_id),
    };
    apply_current_state_delta(&mut tx, room_id, &[change])
        .await
        .expect("the delta applies");
    tx.commit().await.expect("the transaction commits");
}
