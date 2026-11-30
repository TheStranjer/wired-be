//! Test support for the typing and receipt EDU tests: a federating state and a room.
//!
//! The room [`ROOM`] has one local member, Alice (see [`local`]), and one
//! remote member each on [`SERVER_A`] ([`BOB`]) and [`SERVER_B`] ([`CAROL`]).

use std::{sync::Arc, time::Duration};

use serde_json::Value;
use sqlx::PgPool;

use crate::{
    matrix::{ephemeral::fixtures::join, state_handle::MatrixState},
    models::matrix_federation_outbox::next_batch,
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
