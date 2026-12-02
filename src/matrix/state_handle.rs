//! [`MatrixState`], what the Matrix homeserver shares across requests.
//!
//! [`AppState::matrix`](crate::state::AppState) holds it, set at startup
//! only when `matrix` is in `PROTOCOLS`. It holds the server signing key and
//! the `/sync` wakeup notifier today; the other Matrix components are added
//! to it as they land.

use std::sync::Arc;

use sqlx::PgPool;
use tokio::sync::Semaphore;

use crate::{
    config::MatrixConfig,
    error::{AppError, AppResult},
    http_client::HttpClient,
    matrix::{
        appservice::AppServiceRegistry,
        federation::{
            acl::ServerAcls,
            backfill::Backfills,
            client::FederationClient,
            edu::presence::{self, PresenceHandler},
            fetch::Fetcher,
            keyring::{HttpTransport, KeyRing},
            resolve::{HickoryDns, Resolver},
            transactions::FederationHandlers,
        },
        room_version::SupportedRoomVersion,
        signing_key::ServerSigningKey,
        state::{
            StateMap,
            resolve::{self, ResolveError},
        },
        sync::notifier::MatrixNotifier,
    },
};

/// The Matrix components every handler shares.
#[derive(Debug)]
pub struct MatrixState {
    /// The key this server signs events and federation requests with.
    pub signing_key: Arc<ServerSigningKey>,
    /// Sends signed requests to other homeservers.
    pub federation: FederationClient,
    /// Wakes the `/sync` requests waiting for news, across processes.
    pub notifier: MatrixNotifier,
    /// Other servers' signing keys, fetched and cached.
    pub key_ring: KeyRing,
    /// One permit per state resolution allowed to run at once.
    ///
    /// Sized by `MATRIX_STATE_RES_CONCURRENCY`.
    pub state_res_permits: Semaphore,
    /// One permit per destination allowed to receive a transaction at once.
    ///
    /// Sized by `MATRIX_FEDERATION_CONCURRENCY`; the sender takes one for as
    /// long as it drains a destination's queue.
    pub federation_permits: Semaphore,
    /// Who takes the PDUs and EDUs of inbound federation transactions.
    pub inbound: FederationHandlers,
    /// The rooms being backfilled, and how many backfills may run at once.
    ///
    /// Sized by `MATRIX_STATE_RES_CONCURRENCY`; see [`Backfills`].
    pub backfills: Backfills,
    /// The rooms' server ACLs, read from their state and kept until they change.
    pub acls: ServerAcls,
    /// The application services of `MATRIX_APP_SERVICE_CONFIG_FILES`.
    pub app_services: AppServiceRegistry,
}

impl MatrixState {
    /// Builds the state for `config`, loading or creating the signing key.
    ///
    /// Outbound federation requests go through `http`. The application service
    /// registration files are read first.
    ///
    /// # Errors
    ///
    /// As [`ServerSigningKey::load_or_create`]; [`AppError::Internal`] when
    /// the DNS client cannot be built, or a registration file is refused (the
    /// message names it, see [`AppServiceRegistry::load`]).
    pub async fn load(pool: &PgPool, config: &MatrixConfig, http: &HttpClient) -> AppResult<Self> {
        let app_services =
            AppServiceRegistry::load(&config.app_service_config_files, &config.server_name)
                .await
                .map_err(|err| AppError::Internal(err.to_string()))?;
        let signing_key = Arc::new(
            ServerSigningKey::load_or_create(
                pool,
                &config.server_name,
                config.signing_key.as_ref(),
            )
            .await?,
        );
        let dns = HickoryDns::new().ok_or_else(|| {
            AppError::Internal("the Matrix DNS client cannot be built".to_owned())
        })?;
        let resolver = Resolver::new(http.clone(), Arc::new(dns));
        let federation = FederationClient::new(
            pool.clone(),
            http.clone(),
            resolver.clone(),
            Arc::clone(&signing_key),
            config,
        );
        let transport = HttpTransport::new(http.clone(), resolver);
        let notifier = MatrixNotifier::new(pool);
        let mut inbound = FederationHandlers::default();
        inbound.edu.register(
            presence::EDU_TYPE,
            Arc::new(PresenceHandler::new(pool.clone(), notifier.clone(), config)),
        );
        Ok(Self {
            signing_key,
            federation,
            notifier,
            key_ring: KeyRing::new(
                pool.clone(),
                Arc::new(transport),
                config.trusted_key_servers.clone(),
            ),
            state_res_permits: Semaphore::new(config.state_res_concurrency.max(1)),
            federation_permits: Semaphore::new(config.federation_concurrency.max(1)),
            inbound,
            backfills: Backfills::new(config.state_res_concurrency),
            acls: ServerAcls::default(),
            app_services,
        })
    }

    /// A fetcher of events and state from other servers, verifying with the key ring.
    #[must_use]
    pub const fn fetcher(&self) -> Fetcher<'_> {
        Fetcher::new(&self.federation, &self.key_ring)
    }

    /// Resolves `states`, the forks of a room, into one state.
    ///
    /// Runs under this state's resolution permits, see [`resolve::resolve_state`].
    ///
    /// # Errors
    ///
    /// As [`resolve::resolve_state`].
    pub async fn resolve_state(
        &self,
        pool: &PgPool,
        version: SupportedRoomVersion,
        room_id: &str,
        states: Vec<StateMap>,
    ) -> Result<StateMap, ResolveError> {
        resolve::resolve_state(pool, &self.state_res_permits, version, room_id, states).await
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

    /// `load` puts the configured registration files in the registry.
    #[tokio::test]
    async fn load_reads_the_app_service_files() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let mut config = crate::config::Config::for_tests().matrix;
        let http = HttpClient::from(&crate::config::Config::for_tests());
        let dir = tempfile::TempDir::new().expect("a temp dir");
        let path = dir.path().join("bridge.yaml");
        let registration = serde_json::json!({
            "id": "bridge",
            "url": null,
            "as_token": "a",
            "hs_token": "h",
            "sender_localpart": "bot",
            "namespaces": {},
        });
        std::fs::write(&path, registration.to_string()).expect("the registration is written");
        config.app_service_config_files = vec![path];
        let state = MatrixState::load(db.pool(), &config, &http)
            .await
            .expect("the state loads");
        let service = state.app_services.by_id("bridge").expect("registered");
        assert_eq!(service.sender, format!("@bot:{}", config.server_name));
    }

    /// `load` refuses a registration file it cannot use, naming it.
    #[tokio::test]
    async fn load_refuses_a_bad_app_service_file() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let mut config = crate::config::Config::for_tests().matrix;
        let http = HttpClient::from(&crate::config::Config::for_tests());
        let dir = tempfile::TempDir::new().expect("a temp dir");
        config.app_service_config_files = vec![dir.path().join("absent.yaml")];
        let err = MatrixState::load(db.pool(), &config, &http)
            .await
            .expect_err("the file is missing");
        assert!(err.to_string().contains("absent.yaml"), "{err}");
    }

    /// `load` sizes the resolution permits by the configured concurrency, at least one.
    #[tokio::test]
    async fn load_sizes_the_resolution_permits() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let mut config = crate::config::Config::for_tests().matrix;
        let http = HttpClient::from(&crate::config::Config::for_tests());
        config.state_res_concurrency = 3;
        let state = MatrixState::load(db.pool(), &config, &http)
            .await
            .expect("the state loads");
        assert_eq!(state.state_res_permits.available_permits(), 3, "configured");
        config.state_res_concurrency = 0;
        let floor = MatrixState::load(db.pool(), &config, &http)
            .await
            .expect("the state loads");
        assert_eq!(
            floor.state_res_permits.available_permits(),
            1,
            "at least one"
        );
    }

    /// `load` sizes the federation permits by the configured concurrency, at least one.
    #[tokio::test]
    async fn load_sizes_the_federation_permits() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let mut config = crate::config::Config::for_tests().matrix;
        let http = HttpClient::from(&crate::config::Config::for_tests());
        config.federation_concurrency = 5;
        let state = MatrixState::load(db.pool(), &config, &http)
            .await
            .expect("the state loads");
        assert_eq!(
            state.federation_permits.available_permits(),
            5,
            "configured"
        );
        config.federation_concurrency = 0;
        let floor = MatrixState::load(db.pool(), &config, &http)
            .await
            .expect("the state loads");
        assert_eq!(
            floor.federation_permits.available_permits(),
            1,
            "at least one"
        );
    }

    /// `resolve_state` hands a lone state back and keeps every permit free.
    #[tokio::test]
    async fn resolve_state_returns_a_single_state_unchanged() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let config = crate::config::Config::for_tests().matrix;
        let http = HttpClient::from(&crate::config::Config::for_tests());
        let state = MatrixState::load(db.pool(), &config, &http)
            .await
            .expect("the state loads");
        let create = ruma::OwnedEventId::try_from("$create:example.test").expect("an event id");
        let single = StateMap::from([(
            (ruma::events::StateEventType::RoomCreate, String::new()),
            create,
        )]);
        let resolved = state
            .resolve_state(
                db.pool(),
                SupportedRoomVersion::V11,
                "!room:example.test",
                vec![single.clone()],
            )
            .await
            .expect("one state resolves to itself");
        assert_eq!(resolved, single, "the state, as is");
        assert_eq!(
            state.state_res_permits.available_permits(),
            config.state_res_concurrency.max(1),
            "no permit is left taken"
        );
    }
}
