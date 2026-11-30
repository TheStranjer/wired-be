//! What the EDU handler tests share: a state with Matrix loaded over a database slot.

use std::sync::Arc;

use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    config::Config,
    http_client::HttpClient,
    matrix::state_handle::MatrixState,
    models::{matrix_account, matrix_device},
    state::AppState,
    test_db::{TestDb, test_db},
    test_fixtures::local_user,
};

/// A state running Matrix, and the database slot it uses.
pub(super) struct Rig {
    /// The state under test.
    pub(super) state: AppState,
    /// The database slot, held for the test.
    pub(super) db: TestDb,
}

impl Rig {
    /// The database pool.
    pub(super) const fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    /// The ID of the local user `name`.
    pub(super) fn local(&self, name: &str) -> String {
        format!("@{name}:{}", self.state.config.matrix.server_name)
    }

    /// A Matrix account `name` with a device for each of `devices`; returns its row id.
    pub(super) async fn account(&self, name: &str, devices: &[&str]) -> Uuid {
        let user = local_user(self.pool(), name).await;
        let wrote = matrix_account::insert_new(self.pool(), user.id, name)
            .await
            .expect("the account is written");
        assert!(wrote, "the Matrix account was new");
        for device in devices {
            let _device = matrix_device::upsert(self.pool(), user.id, device, None)
                .await
                .expect("the device is written");
        }
        user.id
    }

    /// Joins `user` to `room`.
    pub(super) async fn join(&self, user: &str, room: &str) {
        sqlx::query(
            "INSERT INTO matrix_memberships
                 (room_id, user_id, membership, event_id, stream_ordering, sender)
             VALUES ($1, $2, 'join', $3, 1, $2)",
        )
        .bind(room)
        .bind(user)
        .bind(format!("$join{user}"))
        .execute(self.pool())
        .await
        .map(drop)
        .expect("the membership is stored");
    }
}

/// A rig over a fresh database slot, with federation on.
pub(super) async fn rig() -> Rig {
    let db = test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.matrix.federation = true.into();
    let http = HttpClient::from(&config);
    let matrix = MatrixState::load(db.pool(), &config.matrix, &http)
        .await
        .expect("the Matrix state loads");
    let mut state = AppState::for_tests(db.pool().clone(), config);
    state.matrix = Some(Arc::new(matrix));
    Rig { state, db }
}
