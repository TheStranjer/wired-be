//! A mock remote homeserver for the hierarchy tests.
//!
//! The mock speaks plain HTTP on loopback and answers
//! `GET /_matrix/federation/v1/hierarchy/{roomId}` with what a test set for
//! the room; its server name is `127.0.0.1:<port>`, which the resolver takes
//! without DNS. [`federating_state`] is a test state that federates with it,
//! on a clock a test moves by hand.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::TcpListener;

use crate::{
    config::Toggle, matrix::media::test_rig::with_matrix, rate_limit::ManualClock, state::AppState,
    test_support::app_state_with,
};

/// The status and body the mock answers with, by room ID.
pub type Answers = HashMap<String, (u16, Value)>;

/// What the mock answers with for each room, and what it was asked.
#[derive(Debug)]
pub struct Mock {
    /// Its server name: `127.0.0.1:<port>`.
    pub destination: String,
    /// The status and body for each room ID.
    pub answers: Mutex<Answers>,
    /// The room IDs asked for, in order.
    pub log: Mutex<Vec<String>>,
}

impl Mock {
    /// Answers requests for `room_id` with `status` and `body` from now on.
    pub fn answer(&self, room_id: &str, status: u16, body: Value) {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        answers.extend([(room_id.to_owned(), (status, body))]);
    }

    /// The room IDs asked for so far, in order.
    #[must_use]
    pub fn asked(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Records the room and answers as the table says, `404 M_NOT_FOUND` for a room it has none for.
async fn hierarchy(
    State(mock): State<Arc<Mock>>,
    Path(room_id): Path<String>,
) -> (StatusCode, Json<Value>) {
    mock.log
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(room_id.clone());
    let (status, body) = mock
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&room_id)
        .cloned()
        .unwrap_or_else(|| {
            (
                404,
                json!({"errcode": "M_NOT_FOUND", "error": "not in this room"}),
            )
        });
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(body),
    )
}

/// Starts a mock that has no room until a test gives it one.
///
/// # Panics
///
/// If no loopback port is free.
pub async fn start() -> Arc<Mock> {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let destination = listener.local_addr().expect("an address").to_string();
    let mock = Arc::new(Mock {
        destination,
        answers: Mutex::new(HashMap::new()),
        log: Mutex::new(Vec::new()),
    });
    let app = Router::new()
        .route("/_matrix/federation/v1/hierarchy/{room_id}", get(hierarchy))
        .with_state(Arc::clone(&mock));
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("mock homeserver stopped: {err}");
        }
    }));
    mock
}

/// A test state with Matrix on, federating over plain HTTP, ageing the cache by `clock`.
///
/// The rate limiter is off.
///
/// # Panics
///
/// Never in practice: the state is freshly built, so it holds Matrix state
/// that nothing else shares.
#[must_use]
pub fn federating_state(pool: &PgPool, clock: Arc<ManualClock>) -> AppState {
    let state = with_matrix(
        app_state_with(pool, |config| {
            config.rate_limit.enabled = Toggle::new(false);
            config.matrix.federation = true.into();
        }),
        pool,
    );
    let mut matrix = Arc::into_inner(state.matrix.expect("Matrix is loaded"))
        .expect("the state is the only holder");
    matrix.federation = matrix.federation.with_clock(clock);
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..state
    }
}
