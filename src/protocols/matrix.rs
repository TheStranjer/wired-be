//! Matrix's adapter: the façade the protocol layer sees it through.
//!
//! The adapter mounts the Matrix routers and declares the Matrix job queues
//! but holds no identity yet: the identity methods of [`ProtocolAdapter`] are
//! the smallest correct stubs, modelled on the fixture protocol. The Matrix
//! code, as it lands, lives in `src/matrix/`; this file only delegates to it.
//! The reference is `docs/MATRIX.md`.
//!
//! The protocol is compiled in by the `matrix` Cargo feature, which is not in
//! `default`, and an instance runs it when `PROTOCOLS` names `matrix`.

use axum::Router;
use futures::future::BoxFuture;
use sqlx::PgConnection;

use crate::{
    config::Config,
    error::AppResult,
    jobs::{QUEUE_MATRIX_BACKGROUND, QUEUE_MATRIX_FEDERATION_OUT},
    models::user::User,
    protocols::{
        ProtocolId,
        adapter::ProtocolAdapter,
        identity::{ClaimOutcome, Identity},
    },
    state::AppState,
};

/// Parses a Matrix server name and builds the resolver config for its discovery.
///
/// Returns `None` when `server_name` is not a valid Matrix server name (a host
/// or IP literal with an optional port). The config queries Google Public DNS
/// over UDP and TCP.
#[cfg(feature = "matrix")]
#[must_use]
pub fn discovery_resolver_config(
    server_name: &str,
) -> Option<(
    ruma::OwnedServerName,
    hickory_resolver::config::ResolverConfig,
)> {
    use hickory_resolver::config::{GOOGLE, ResolverConfig};

    let parsed = ruma::OwnedServerName::try_from(server_name).ok()?;
    Some((parsed, ResolverConfig::udp_and_tcp(&GOOGLE)))
}

/// The queues Matrix enqueues its outbound federation and background work onto.
const MATRIX_JOB_QUEUES: &[&str] = &[QUEUE_MATRIX_FEDERATION_OUT, QUEUE_MATRIX_BACKGROUND];

/// The Matrix adapter.
#[derive(Debug, Clone, Copy)]
pub struct Matrix;

impl ProtocolAdapter for Matrix {
    /// Matrix's id.
    fn id(&self) -> ProtocolId {
        ProtocolId::Matrix
    }

    /// The `/_matrix/client`, `/_matrix/federation`, `/_matrix/key` and `/_matrix/media` routes.
    ///
    /// Without the `matrix` feature the adapter exists but is never mounted,
    /// and this is empty.
    fn router(&self, _state: &AppState) -> Router<AppState> {
        #[cfg(feature = "matrix")]
        {
            crate::matrix::router()
        }
        #[cfg(not(feature = "matrix"))]
        {
            Router::new()
        }
    }

    /// The Matrix outbound federation and background queues.
    fn job_queues(&self) -> &'static [&'static str] {
        MATRIX_JOB_QUEUES
    }

    /// `matrix_identifier`.
    fn identifier_field(&self) -> &'static str {
        "matrix_identifier"
    }

    /// Trims and lowercases; no further rule exists until Matrix accounts do.
    fn validate_identifier(
        &self,
        requested: &str,
        _config: &Config,
    ) -> Result<String, Vec<String>> {
        let identifier = requested.trim().to_ascii_lowercase();
        if identifier.is_empty() {
            Err(vec!["should be at least 1 character".to_owned()])
        } else {
            Ok(identifier)
        }
    }

    /// Lowercases the nickname.
    fn derive_identifier(&self, nickname: &str, _config: &Config) -> String {
        nickname.to_ascii_lowercase()
    }

    /// Never taken: no table holds Matrix accounts yet.
    fn identifier_taken<'a>(
        &'a self,
        _conn: &'a mut PgConnection,
        _identifier: &'a str,
    ) -> BoxFuture<'a, AppResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    /// `matrix:<id>`.
    fn identifier_uri(&self, identifier: &str, _config: &Config) -> String {
        format!("matrix:{identifier}")
    }

    /// Always `None`: no account is enrolled on Matrix yet.
    fn identity<'a>(
        &'a self,
        _state: &'a AppState,
        _user: &'a User,
    ) -> BoxFuture<'a, AppResult<Option<Identity>>> {
        Box::pin(async { Ok(None) })
    }

    /// Writes nothing and reports the ID as [`ClaimOutcome::Taken`].
    fn claim<'a>(
        &'a self,
        _conn: &'a mut PgConnection,
        _user: &'a User,
        _identifier: &'a str,
        _state: &'a AppState,
    ) -> BoxFuture<'a, AppResult<ClaimOutcome>> {
        Box::pin(async { Ok(ClaimOutcome::Taken) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::app_state;

    /// The adapter reports the Matrix id.
    #[test]
    fn reports_its_id() {
        assert_eq!(Matrix.id(), ProtocolId::Matrix);
    }

    /// Validation trims, lowercases and refuses a blank ID.
    #[test]
    fn validation_normalises_and_refuses_blank() {
        let config = Config::for_tests();
        assert_eq!(
            Matrix.validate_identifier("  Alice ", &config),
            Ok("alice".to_owned())
        );
        assert_eq!(
            Matrix.validate_identifier("   ", &config),
            Err(vec!["should be at least 1 character".to_owned()])
        );
    }

    /// A derived ID passes validation.
    #[test]
    fn derived_identifiers_validate() {
        let config = Config::for_tests();
        let derived = Matrix.derive_identifier("Cool_Guy", &config);
        assert_eq!(Matrix.validate_identifier(&derived, &config), Ok(derived));
    }

    /// The error key and the URI are Matrix's own.
    #[test]
    fn field_and_uri() {
        assert_eq!(Matrix.identifier_field(), "matrix_identifier");
        assert_eq!(
            Matrix.identifier_uri("alice", &Config::for_tests()),
            "matrix:alice"
        );
    }

    /// The stub holds no accounts: nothing is taken, nothing enrolled, nothing claimable.
    #[tokio::test]
    async fn stub_identity_methods_hold_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = crate::test_fixtures::local_user(db.pool(), "matrix_user").await;
        let mut conn = db.pool().acquire().await.expect("a connection");

        let taken = Matrix.identifier_taken(&mut conn, "alice").await;
        let identity = Matrix.identity(&state, &user).await;
        let claim = Matrix.claim(&mut conn, &user, "alice", &state).await;

        assert!(!taken.expect("lookup"), "not taken");
        assert_eq!(identity.expect("lookup"), None, "not enrolled");
        assert_eq!(claim.expect("claim"), ClaimOutcome::Taken, "no claim");
    }

    /// A valid server name parses and comes with a resolver config that has name servers.
    #[cfg(feature = "matrix")]
    #[test]
    fn discovery_config_parses_a_server_name() {
        let (name, config) =
            discovery_resolver_config("example.org:8448").expect("a valid server name");
        assert_eq!(name.host(), "example.org");
        assert_eq!(name.port(), Some(8448));
        assert!(!config.name_servers().is_empty(), "has name servers");
    }

    /// An invalid server name is refused.
    #[cfg(feature = "matrix")]
    #[test]
    fn discovery_config_refuses_an_invalid_name() {
        assert!(discovery_resolver_config("not a server name").is_none());
        assert!(discovery_resolver_config("").is_none());
    }

    /// The adapter declares the two Matrix queues and no job kinds or well-known paths.
    #[test]
    fn declares_its_queues_and_mounts_nothing_else() {
        assert_eq!(Matrix.job_handlers().len(), 0);
        assert_eq!(
            Matrix.job_queues(),
            ["matrix_federation_out", "matrix_background"]
        );
        assert!(Matrix.well_known_routes().is_empty());
        assert_eq!(Matrix.nodeinfo_protocol(), None);
    }
}
