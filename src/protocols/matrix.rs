//! Matrix's adapter: the façade the protocol layer sees it through.
//!
//! The adapter mounts the Matrix routers, declares the Matrix job queues and
//! holds the identity scheme. An account's Matrix ID is
//! `@localpart:<MATRIX_SERVER_NAME>`; the adapter's identifier is the
//! localpart, kept in `matrix_accounts` ([`matrix_account`]). The Matrix code
//! as it lands lives in `src/matrix/`; this file only delegates to it. The
//! reference is `docs/MATRIX.md`.
//!
//! The protocol is compiled in by the `matrix` Cargo feature, which is not in
//! `default`, and an instance runs it when `PROTOCOLS` names `matrix`.

use axum::{Router, routing::MethodRouter};
use futures::future::BoxFuture;
use sqlx::PgConnection;

use crate::{
    api::well_known::WebfingerContribution,
    config::{Config, MatrixConfig},
    error::AppResult,
    jobs::{HandlerFn, QUEUE_MATRIX_BACKGROUND, QUEUE_MATRIX_FEDERATION_OUT},
    models::{
        matrix_account::{self, MatrixAccountStatus},
        user::User,
    },
    protocols::{
        ProtocolId,
        adapter::ProtocolAdapter,
        events::AccountEvent,
        identity::{ClaimOutcome, Identity, IdentityStatus},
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

/// Whether an application service claims the local user `localpart` exclusively.
#[cfg(feature = "matrix")]
fn reserved_by_app_service(state: &AppState, localpart: &str) -> bool {
    let user_id = format!("@{localpart}:{}", state.config.matrix.server_name);
    state
        .matrix
        .as_deref()
        .is_some_and(|matrix| matrix.app_services.reserves_user(&user_id, None))
}

/// Without the Matrix feature there are no application services.
#[cfg(not(feature = "matrix"))]
const fn reserved_by_app_service(_state: &AppState, _localpart: &str) -> bool {
    false
}

/// The longest Matrix user ID, in bytes, sigil and server name included.
const USER_ID_MAX_BYTES: usize = 255;

/// The characters other than `a-z` and `0-9` a localpart may hold.
const LOCALPART_SPECIALS: &str = "._=-/+";

/// Builds the Matrix user ID `@localpart:server_name` of a local account.
///
/// `None` when the pair does not form a valid ID, which cannot happen for a
/// localpart that `validate_identifier` returned and a configured
/// server name.
#[cfg(feature = "matrix")]
#[must_use]
pub fn matrix_user_id(config: &MatrixConfig, localpart: &str) -> Option<ruma::OwnedUserId> {
    let id = format!("@{localpart}:{}", config.server_name);
    ruma::OwnedUserId::try_from(id.as_str()).ok()
}

/// The most bytes a localpart may take on `config`'s server.
///
/// The full ID `@localpart:server_name` is at most [`USER_ID_MAX_BYTES`].
const fn max_localpart_bytes(config: &MatrixConfig) -> usize {
    USER_ID_MAX_BYTES.saturating_sub(config.server_name.len().saturating_add(2))
}

/// Whether `c` may appear in a localpart: `a-z`, `0-9` or one of `. _ = - / +`.
fn is_localpart_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || LOCALPART_SPECIALS.contains(c)
}

/// The Matrix routes, handing `state` to those with a rate limiter.
#[cfg(feature = "matrix")]
fn matrix_router(state: &AppState) -> Router<AppState> {
    crate::matrix::router(state)
}

/// Without the `matrix` feature the adapter has no routes.
#[cfg(not(feature = "matrix"))]
fn matrix_router(_state: &AppState) -> Router<AppState> {
    Router::new()
}

/// The Matrix-only client API routes under `/api/v1/wired`.
#[cfg(feature = "matrix")]
fn matrix_client_api_router() -> Router<AppState> {
    crate::matrix::cross_signing_reset::router()
}

/// Without the `matrix` feature the adapter has no client API routes.
#[cfg(not(feature = "matrix"))]
fn matrix_client_api_router() -> Router<AppState> {
    Router::new()
}

/// The queues Matrix enqueues its outbound federation and background work onto.
const MATRIX_JOB_QUEUES: &[&str] = &[QUEUE_MATRIX_FEDERATION_OUT, QUEUE_MATRIX_BACKGROUND];

/// The Matrix job kinds, each with its handler: the sweeps, the thumbnails, the avatar sync, the federation and application service sends and the partial-state resync.
///
/// Without the `matrix` feature there are none.
#[cfg(feature = "matrix")]
const MATRIX_JOB_HANDLERS: &[(&str, HandlerFn)] = &[
    (
        crate::matrix::ephemeral::presence::KIND_SWEEP,
        crate::matrix::ephemeral::presence::handle_sweep,
    ),
    (
        crate::matrix::ephemeral::typing::KIND_SWEEP,
        crate::matrix::ephemeral::typing::handle_sweep,
    ),
    (
        crate::matrix::client::send::KIND_SWEEP,
        crate::matrix::client::send::handle_sweep,
    ),
    (
        crate::matrix::push::actions::KIND_EVALUATE,
        crate::matrix::push::actions::handle_evaluate,
    ),
    (
        crate::matrix::push::actions::KIND_CLEANUP,
        crate::matrix::push::actions::handle_cleanup,
    ),
    (
        crate::matrix::media::thumbnails::KIND_GENERATE,
        crate::matrix::media::thumbnails::handle_generate,
    ),
    (
        crate::matrix::avatar_sync::KIND_SYNC,
        crate::matrix::avatar_sync::handle_sync,
    ),
    (
        crate::matrix::federation::sender::KIND_SEND,
        crate::matrix::federation::sender::handle_send,
    ),
    (
        crate::matrix::account_events::KIND_PROFILE_FANOUT,
        crate::matrix::account_events::handle_profile_fanout,
    ),
    (
        crate::matrix::account_events::KIND_DEPART,
        crate::matrix::account_events::handle_depart,
    ),
    (
        crate::matrix::federation::partial_state::KIND_RESYNC,
        crate::matrix::federation::partial_state::handle_resync,
    ),
    (
        crate::matrix::appservice::send::KIND_SEND,
        crate::matrix::appservice::send::handle_send,
    ),
    (
        crate::matrix::appservice::send::KIND_SWEEP,
        crate::matrix::appservice::send::handle_sweep,
    ),
];

/// Queues the avatar sync and the member-event fan-out a profile change calls for.
///
/// Without the `matrix` feature the adapter is never mounted, and nothing is queued.
#[cfg(feature = "matrix")]
fn after_profile_changed<'a>(state: &'a AppState, user: &'a User) -> BoxFuture<'a, AppResult<()>> {
    Box::pin(async move {
        let sync = crate::matrix::avatar_sync::queue_sync(state, user).await;
        let fanout = crate::matrix::account_events::queue_profile_fanout(state, user).await;
        sync.and(fanout)
    })
}

/// Without the `matrix` feature there is no avatar to sync.
#[cfg(not(feature = "matrix"))]
fn after_profile_changed<'a>(
    _state: &'a AppState,
    _user: &'a User,
) -> BoxFuture<'a, AppResult<()>> {
    Box::pin(async { Ok(()) })
}

/// Queues the departure of an account that was deactivated, or deleted when `erase` is set.
///
/// Without the `matrix` feature the adapter is never mounted, and nothing is queued.
#[cfg(feature = "matrix")]
fn after_departure<'a>(
    state: &'a AppState,
    user: &'a User,
    erase: bool,
) -> BoxFuture<'a, AppResult<()>> {
    Box::pin(crate::matrix::account_events::queue_departure(
        state, user, erase,
    ))
}

/// Without the `matrix` feature there is nothing to leave.
#[cfg(not(feature = "matrix"))]
fn after_departure<'a>(
    _state: &'a AppState,
    _user: &'a User,
    _erase: bool,
) -> BoxFuture<'a, AppResult<()>> {
    Box::pin(async { Ok(()) })
}

/// Sets or clears the Matrix suspension mark of `user`.
fn mark_suspended<'a>(
    state: &'a AppState,
    user: &'a User,
    suspended: bool,
) -> BoxFuture<'a, AppResult<()>> {
    Box::pin(async move {
        matrix_account::set_suspended(&state.db, user.id, suspended)
            .await
            .map(drop)
    })
}

/// Clears the Matrix deactivation of `user`; the rooms they left stay left.
fn mark_reactivated<'a>(state: &'a AppState, user: &'a User) -> BoxFuture<'a, AppResult<()>> {
    Box::pin(async move {
        matrix_account::reactivate(&state.db, user.id)
            .await
            .map(drop)
    })
}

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
    /// `POST /oauth/register` is not here: the external login routes own that path, and
    /// hand the client registrations they receive to `crate::matrix::oauth_register`.
    ///
    /// Without the `matrix` feature the adapter exists but is never mounted,
    /// and this is empty.
    fn router(&self, state: &AppState) -> Router<AppState> {
        matrix_router(state)
    }

    /// `POST /api/v1/wired/matrix/cross_signing_reset`, the approval `WiredFE` sends.
    ///
    /// Without the `matrix` feature the adapter is never mounted, and this is empty.
    fn client_api_router(&self, _state: &AppState) -> Router<AppState> {
        matrix_client_api_router()
    }

    /// The Matrix job kinds: the sweeps, the thumbnail pass of an upload, the avatar sync, the federation and application service sends and the partial-state resync.
    ///
    /// Without the `matrix` feature the adapter is never mounted, and this is empty.
    fn job_handlers(&self) -> &'static [(&'static str, HandlerFn)] {
        #[cfg(feature = "matrix")]
        {
            MATRIX_JOB_HANDLERS
        }
        #[cfg(not(feature = "matrix"))]
        {
            &[]
        }
    }

    /// The Matrix outbound federation and background queues.
    fn job_queues(&self) -> &'static [&'static str] {
        MATRIX_JOB_QUEUES
    }

    /// The three `/.well-known/matrix/*` documents: `server`, `client` and `support`.
    ///
    /// Without the `matrix` feature the adapter is never mounted, and this is empty.
    fn well_known_routes(&self) -> Vec<(&'static str, MethodRouter<AppState>)> {
        #[cfg(feature = "matrix")]
        {
            crate::matrix::well_known::routes()
        }
        #[cfg(not(feature = "matrix"))]
        {
            Vec::new()
        }
    }

    /// The account's Matrix URI as an alias, when it has a Matrix identity.
    fn webfinger<'a>(
        &'a self,
        state: &'a AppState,
        user: &'a User,
    ) -> BoxFuture<'a, AppResult<WebfingerContribution>> {
        Box::pin(async move {
            let identity = self.identity(state, user).await?;
            Ok(WebfingerContribution {
                aliases: identity.map(|found| found.uri).into_iter().collect(),
                links: Vec::new(),
            })
        })
    }

    /// Reacts to what happened to the account; see `crate::matrix::account_events` for the details.
    ///
    /// Every event is named, with no wildcard, so a new event cannot be missed:
    ///
    /// - `Registered`: nothing, the identity was claimed at registration.
    /// - `PasswordChanged`: nothing beyond what the Matrix password and
    ///   logout endpoints already do.
    /// - `ProfileChanged`: queues the avatar sync and the join event of the
    ///   new profile for each joined room, as jobs on `matrix_background`.
    /// - `Suspended` and `Unsuspended`: set and clear `matrix_accounts.suspended_at`.
    /// - `Deactivated`: queues the departure, which leaves the rooms, rejects
    ///   the invites and deletes the devices.
    /// - `Reactivated`: clears `deactivated_at`; no room is rejoined.
    /// - `Deleted`: queues the departure with `erase` set. The departure is
    ///   safe to run twice, which the `users.delete` retry needs.
    fn on_account_event<'a>(
        &'a self,
        state: &'a AppState,
        user: &'a User,
        event: AccountEvent,
    ) -> BoxFuture<'a, AppResult<()>> {
        match event {
            AccountEvent::Registered | AccountEvent::PasswordChanged => Box::pin(async { Ok(()) }),
            AccountEvent::ProfileChanged => after_profile_changed(state, user),
            AccountEvent::Suspended => mark_suspended(state, user, true),
            AccountEvent::Unsuspended => mark_suspended(state, user, false),
            AccountEvent::Deactivated => after_departure(state, user, false),
            AccountEvent::Reactivated => mark_reactivated(state, user),
            AccountEvent::Deleted => after_departure(state, user, true),
        }
    }

    /// `matrix_identifier`.
    fn identifier_field(&self) -> &'static str {
        "matrix_identifier"
    }

    /// Trims and lowercases, then requires `a-z 0-9 . _ = - / +` and a full ID of at most 255 bytes.
    ///
    /// Every failed rule is reported.
    fn validate_identifier(&self, requested: &str, config: &Config) -> Result<String, Vec<String>> {
        let localpart = requested.trim().to_ascii_lowercase();
        let max = max_localpart_bytes(&config.matrix);
        let mut errors = Vec::new();
        if localpart.is_empty() {
            errors.push("should be at least 1 character(s)".to_owned());
        }
        if localpart.len() > max {
            errors.push(format!(
                "should be at most {max} byte(s), so that the full Matrix ID fits in \
                 {USER_ID_MAX_BYTES} bytes"
            ));
        }
        if !localpart.chars().all(is_localpart_char) {
            errors.push("may only contain a-z, 0-9 and . _ = - / +".to_owned());
        }
        if errors.is_empty() {
            Ok(localpart)
        } else {
            Err(errors)
        }
    }

    /// Lowercases the nickname, maps characters a localpart cannot hold to `-`, and cuts it to fit.
    fn derive_identifier(&self, nickname: &str, config: &Config) -> String {
        nickname
            .to_ascii_lowercase()
            .chars()
            .map(|c| if is_localpart_char(c) { c } else { '-' })
            .take(max_localpart_bytes(&config.matrix))
            .collect()
    }

    /// Whether `matrix_accounts` holds the localpart.
    fn identifier_taken<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        identifier: &'a str,
    ) -> BoxFuture<'a, AppResult<bool>> {
        Box::pin(async move {
            let row = matrix_account::get_by_localpart(conn, identifier).await?;
            Ok(row.is_some())
        })
    }

    /// `matrix:u/<localpart>:<server_name>`, with `/` in the localpart as `%2F`.
    fn identifier_uri(&self, identifier: &str, config: &Config) -> String {
        format!(
            "matrix:u/{}:{}",
            identifier.replace('/', "%2F"),
            config.matrix.server_name
        )
    }

    /// The account's `matrix_accounts` row as an identity, or `None` when it has none.
    fn identity<'a>(
        &'a self,
        state: &'a AppState,
        user: &'a User,
    ) -> BoxFuture<'a, AppResult<Option<Identity>>> {
        Box::pin(async move {
            let row = matrix_account::get(&state.db, user.id).await?;
            Ok(row.map(|account| Identity {
                uri: self.identifier_uri(&account.localpart, &state.config),
                identifier: account.localpart,
                status: match account.status {
                    MatrixAccountStatus::Pending => IdentityStatus::Pending,
                    MatrixAccountStatus::Active => IdentityStatus::Active,
                },
            }))
        })
    }

    /// Inserts the account's `matrix_accounts` row, or answers `Taken` when it wrote nothing.
    ///
    /// A localpart an application service claims exclusively is `Taken` too.
    fn claim<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        user: &'a User,
        identifier: &'a str,
        state: &'a AppState,
    ) -> BoxFuture<'a, AppResult<ClaimOutcome>> {
        Box::pin(async move {
            if reserved_by_app_service(state, identifier) {
                return Ok(ClaimOutcome::Taken);
            }
            let inserted = matrix_account::insert_new(conn, user.id, identifier).await?;
            Ok(if inserted {
                ClaimOutcome::Claimed
            } else {
                ClaimOutcome::Taken
            })
        })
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

    /// Validates `requested` with the test config.
    fn validate(requested: &str) -> Result<String, Vec<String>> {
        Matrix.validate_identifier(requested, &Config::for_tests())
    }

    /// Validation trims and lowercases, and keeps every allowed special.
    #[test]
    fn validation_normalises() {
        assert_eq!(validate("  Alice "), Ok("alice".to_owned()));
        assert_eq!(validate("a.b_c=d-e/f+g9"), Ok("a.b_c=d-e/f+g9".to_owned()));
    }

    /// Validation rejects a blank localpart, a bad character and an over-long ID.
    #[test]
    fn validation_rejects_bad_identifiers() {
        let config = Config::for_tests();
        let max = max_localpart_bytes(&config.matrix);
        assert_eq!(
            validate("   "),
            Err(vec!["should be at least 1 character(s)".to_owned()]),
            "blank"
        );
        assert_eq!(
            validate("al:ice"),
            Err(vec!["may only contain a-z, 0-9 and . _ = - / +".to_owned()]),
            "colon"
        );
        assert!(validate("al ice").is_err(), "space");
        assert!(validate("ålice").is_err(), "non-ASCII");
        assert!(validate(&"a".repeat(max)).is_ok(), "the longest fits");
        assert!(validate(&"a".repeat(max + 1)).is_err(), "one byte over");
    }

    /// Every failed rule is reported at once.
    #[test]
    fn validation_reports_every_failed_rule() {
        let max = max_localpart_bytes(&Config::for_tests().matrix);
        let too_long_and_bad = format!("{}!", "a".repeat(max));

        let errors = validate(&too_long_and_bad).expect_err("two rules fail");

        assert_eq!(errors.len(), 2, "length and characters: {errors:?}");
    }

    /// The full ID is measured in bytes with the server name, at most 255.
    #[test]
    fn the_full_id_fits_in_255_bytes() {
        let config = Config::for_tests();
        let max = max_localpart_bytes(&config.matrix);
        let full = format!("@{}:{}", "a".repeat(max), config.matrix.server_name);
        assert_eq!(full.len(), USER_ID_MAX_BYTES, "the longest ID is 255 bytes");
    }

    /// A derived ID passes the validator, whatever the nickname.
    #[test]
    fn derived_identifiers_validate() {
        let config = Config::for_tests();
        let longest = "Z_".repeat(15);
        for nickname in [
            "A",
            "Cool_Guy",
            "dash-ed",
            "remote@host.example",
            longest.as_str(),
        ] {
            let derived = Matrix.derive_identifier(nickname, &config);
            assert_eq!(validate(&derived), Ok(derived), "derived from {nickname}");
        }
    }

    /// Derivation cuts a nickname that would overflow a long server name.
    #[test]
    fn derivation_fits_a_long_server_name() {
        let mut config = Config::for_tests();
        config.matrix.server_name = format!("{}.example", "s".repeat(240));
        let derived = Matrix.derive_identifier(&"n".repeat(30), &config);
        assert_eq!(derived.len(), 5, "cut to the room left: {derived}");
        assert_eq!(Matrix.validate_identifier(&derived, &config), Ok(derived));
    }

    /// The error key and the URI are Matrix's own.
    #[test]
    fn field_and_uri() {
        let config = Config::for_tests();
        assert_eq!(Matrix.identifier_field(), "matrix_identifier");
        assert_eq!(
            Matrix.identifier_uri("alice", &config),
            format!("matrix:u/alice:{}", config.matrix.server_name)
        );
        assert_eq!(
            Matrix.identifier_uri("a/b", &config),
            format!("matrix:u/a%2Fb:{}", config.matrix.server_name)
        );
    }

    /// The user ID helper joins the localpart and the configured server name.
    #[cfg(feature = "matrix")]
    #[test]
    fn user_id_joins_localpart_and_server_name() {
        let mut config = Config::for_tests();
        config.matrix.server_name = "example.org:8448".to_owned();

        let id = matrix_user_id(&config.matrix, "alice").expect("a valid ID");

        assert_eq!(id.as_str(), "@alice:example.org:8448");
        assert_eq!(matrix_user_id(&config.matrix, "bad:local"), None);
    }

    /// Claiming twice gives `Taken`, and the localpart then reads as taken.
    #[tokio::test]
    async fn claiming_twice_gives_taken() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = crate::test_fixtures::local_user(db.pool(), "matrix_claimer").await;
        let other = crate::test_fixtures::local_user(db.pool(), "matrix_rival").await;
        let mut conn = db.pool().acquire().await.expect("a connection");
        let before = Matrix.identifier_taken(&mut conn, "claimed").await;

        let first = Matrix.claim(&mut conn, &user, "claimed", &state).await;
        let again = Matrix.claim(&mut conn, &user, "claimed", &state).await;
        let rival = Matrix.claim(&mut conn, &other, "claimed", &state).await;
        let after = Matrix.identifier_taken(&mut conn, "claimed").await;

        assert!(!before.expect("lookup"), "free before the claim");
        assert_eq!(first.expect("claim"), ClaimOutcome::Claimed, "first");
        assert_eq!(again.expect("claim"), ClaimOutcome::Taken, "same account");
        assert_eq!(rival.expect("claim"), ClaimOutcome::Taken, "other account");
        assert!(after.expect("lookup"), "taken after the claim");
    }

    /// `identity` is `None` until the account claims, then the active claim.
    #[tokio::test]
    async fn identity_is_none_until_claimed() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = crate::test_fixtures::local_user(db.pool(), "matrix_user").await;
        let mut conn = db.pool().acquire().await.expect("a connection");

        let before = Matrix.identity(&state, &user).await;
        let claimed = Matrix.claim(&mut conn, &user, "matrix-user", &state).await;
        let after = Matrix.identity(&state, &user).await;

        assert_eq!(before.expect("lookup"), None, "not enrolled");
        assert_eq!(claimed.expect("claim"), ClaimOutcome::Claimed, "claimed");
        assert_eq!(
            after.expect("lookup"),
            Some(Identity {
                identifier: "matrix-user".to_owned(),
                uri: format!("matrix:u/matrix-user:{}", state.config.matrix.server_name),
                status: IdentityStatus::Active,
            }),
            "enrolled under the claimed localpart"
        );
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

    /// The adapter declares the two Matrix queues and the Matrix job kinds.
    #[test]
    fn declares_its_queues_and_job_kinds() {
        let kinds: Vec<&str> = Matrix
            .job_handlers()
            .iter()
            .map(|&(kind, _)| kind)
            .collect();
        let expected: &[&str] = if cfg!(feature = "matrix") {
            &[
                "matrix.presence_sweep",
                "matrix.typing_sweep",
                "matrix.txn_sweep",
                "matrix.push_actions",
                "matrix.push_actions_cleanup",
                "matrix.media.thumbnails",
                "matrix.avatar_sync",
                "matrix.federation_send",
                "matrix.profile_fanout",
                "matrix.depart",
                "matrix.partial_state_resync",
                "matrix.appservice_send",
                "matrix.appservice_sweep",
            ]
        } else {
            &[]
        };
        assert_eq!(
            kinds, expected,
            "the Matrix job kinds, only with the feature"
        );
        assert_eq!(
            Matrix.job_queues(),
            ["matrix_federation_out", "matrix_background"]
        );
        assert_eq!(
            Matrix.nodeinfo_protocol(),
            None,
            "NodeInfo has no name for it"
        );
    }

    /// The adapter owns the three `/.well-known/matrix/*` paths.
    #[cfg(feature = "matrix")]
    #[test]
    fn owns_the_three_well_known_paths() {
        let paths: Vec<&str> = Matrix
            .well_known_routes()
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(
            paths,
            [
                "/.well-known/matrix/server",
                "/.well-known/matrix/client",
                "/.well-known/matrix/support",
            ]
        );
    }

    /// `WebFinger` lists the Matrix URI once the account has an identity, and nothing before.
    #[tokio::test]
    async fn webfinger_aliases_the_matrix_uri_once_claimed() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = crate::test_fixtures::local_user(db.pool(), "matrix_finger").await;
        let mut conn = db.pool().acquire().await.expect("a connection");

        let before = Matrix.webfinger(&state, &user).await.expect("contribution");
        let claimed = Matrix.claim(&mut conn, &user, "finger", &state).await;
        let after = Matrix.webfinger(&state, &user).await.expect("contribution");

        assert!(before.aliases.is_empty(), "no identity, no alias");
        assert_eq!(claimed.expect("claim"), ClaimOutcome::Claimed, "claimed");
        assert_eq!(
            after.aliases,
            [format!(
                "matrix:u/finger:{}",
                state.config.matrix.server_name
            )],
            "the identifier URI"
        );
        assert!(after.links.is_empty(), "no links");
    }
}
