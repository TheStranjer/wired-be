//! [`MatrixState`], what the Matrix homeserver shares across requests.
//!
//! [`AppState::matrix`](crate::state::AppState) holds it, set at startup
//! only when `matrix` is in `PROTOCOLS`. It holds the server signing key and
//! the `/sync` wakeup notifier today; the other Matrix components are added
//! to it as they land.

use sqlx::PgPool;

use crate::{
    config::MatrixConfig,
    error::AppResult,
    matrix::{signing_key::ServerSigningKey, sync::notifier::MatrixNotifier},
};

/// The Matrix components every handler shares.
#[derive(Debug)]
pub struct MatrixState {
    /// The key this server signs events and federation requests with.
    pub signing_key: ServerSigningKey,
    /// Wakes the `/sync` requests waiting for news, across processes.
    pub notifier: MatrixNotifier,
}

impl MatrixState {
    /// Builds the state for `config`, loading or creating the signing key.
    ///
    /// # Errors
    ///
    /// As [`ServerSigningKey::load_or_create`].
    pub async fn load(pool: &PgPool, config: &MatrixConfig) -> AppResult<Self> {
        let signing_key = ServerSigningKey::load_or_create(
            pool,
            &config.server_name,
            config.signing_key.as_ref(),
        )
        .await?;
        Ok(Self {
            signing_key,
            notifier: MatrixNotifier::new(pool),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `load` signs as the configured server name.
    #[tokio::test]
    async fn load_uses_the_configured_server_name() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let config = crate::config::Config::for_tests().matrix;
        let state = MatrixState::load(db.pool(), &config)
            .await
            .expect("the state loads");
        assert_eq!(state.signing_key.server_name, config.server_name);
        assert!(state.signing_key.key_id.starts_with("ed25519:a_"));
    }
}
