//! [`MatrixState`], what the Matrix homeserver shares across requests.
//!
//! [`AppState::matrix`](crate::state::AppState) holds it, set at startup
//! only when `matrix` is in `PROTOCOLS`. It holds the server signing key and
//! the `/sync` wakeup notifier today; the other Matrix components are added
//! to it as they land.

use std::sync::Arc;

use sqlx::PgPool;

use crate::{
    config::MatrixConfig,
    error::{AppError, AppResult},
    http_client::HttpClient,
    matrix::{
        federation::{
            keyring::{HttpTransport, KeyRing},
            resolve::{HickoryDns, Resolver},
        },
        signing_key::ServerSigningKey,
        sync::notifier::MatrixNotifier,
    },
};

/// The Matrix components every handler shares.
#[derive(Debug)]
pub struct MatrixState {
    /// The key this server signs events and federation requests with.
    pub signing_key: ServerSigningKey,
    /// Wakes the `/sync` requests waiting for news, across processes.
    pub notifier: MatrixNotifier,
    /// Other servers' signing keys, fetched and cached.
    pub key_ring: KeyRing,
}

impl MatrixState {
    /// Builds the state for `config`, loading or creating the signing key.
    ///
    /// Outbound federation requests go through `http`.
    ///
    /// # Errors
    ///
    /// As [`ServerSigningKey::load_or_create`]; [`AppError::Internal`] when
    /// the DNS client cannot be built.
    pub async fn load(pool: &PgPool, config: &MatrixConfig, http: &HttpClient) -> AppResult<Self> {
        let signing_key = ServerSigningKey::load_or_create(
            pool,
            &config.server_name,
            config.signing_key.as_ref(),
        )
        .await?;
        let dns = HickoryDns::new().ok_or_else(|| {
            AppError::Internal("the Matrix DNS client cannot be built".to_owned())
        })?;
        let resolver = Resolver::new(http.clone(), Arc::new(dns));
        let transport = HttpTransport::new(http.clone(), resolver);
        Ok(Self {
            signing_key,
            notifier: MatrixNotifier::new(pool),
            key_ring: KeyRing::new(
                pool.clone(),
                Arc::new(transport),
                config.trusted_key_servers.clone(),
            ),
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
        let http = HttpClient::from(&crate::config::Config::for_tests());
        let state = MatrixState::load(db.pool(), &config, &http)
            .await
            .expect("the state loads");
        assert_eq!(state.signing_key.server_name, config.server_name);
        assert!(state.signing_key.key_id.starts_with("ed25519:a_"));
    }
}
