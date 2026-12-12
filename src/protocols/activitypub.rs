//! `ActivityPub`'s adapter: the façade the protocol layer sees it through.
//!
//! This file holds no `ActivityPub` logic. The implementation stays in
//! `src/federation/` (actors, signatures, delivery, inbox processing) and in
//! `src/api/activitypub*` (the HTTP routes and handlers); every hook of
//! [`ProtocolAdapter`] implemented here only delegates to those modules.
//!
//! # Client API
//!
//! [`client_api_router`](ProtocolAdapter::client_api_router) returns
//! [`crate::api::activitypub_client_router`]: the statuses, timelines,
//! relationships and other `ActivityPub`-backed routes of the Mastodon/Pleroma
//! client API. The core client routes are not here; they are always mounted.
//!
//! # Job kinds
//!
//! A job kind belongs to `ActivityPub` when its handler lives under
//! `src/federation/` or `src/services/federation_out/`, or it is enqueued on
//! [`QUEUE_FEDERATOR_INCOMING`] or [`QUEUE_FEDERATOR_OUTGOING`]. These are the
//! kinds `ACTIVITYPUB_JOB_HANDLERS` registers:
//!
//! - `federator.deliver` ([`federation::delivery::KIND_DELIVER`])
//! - `federator.incoming` ([`federation::dispatch::KIND_INCOMING`])
//! - `federator.incoming_forwarded` ([`federation::forwarded::KIND_INCOMING_FORWARDED`])
//! - `federation.cleanup_received` ([`federation::dispatch::KIND_CLEANUP_RECEIVED`])
//! - `federator.publish` ([`federation::publisher::KIND_PUBLISH`])
//! - `polls.publish_update` ([`services::federation_out::KIND_PUBLISH_UPDATE`])
//! - `federator.backfill` ([`federation::fetch_object::KIND_BACKFILL`])
//! - `federator.quote_backfill` ([`federation::fetch_object::KIND_QUOTE_BACKFILL`])
//! - `federator.outbox_backfill` ([`federation::fetch_object::KIND_OUTBOX_BACKFILL`])
//! - `federator.featured_pins` ([`federation::featured_pins::KIND_SYNC`])
//! - `federator.featured_tags` ([`federation::featured_tags::KIND_SYNC`])
//! - `actors.refresh_counts` ([`federation::remote_counts::KIND_REFRESH`])
//! - `actors.refresh_counts_sweep` ([`federation::remote_counts::KIND_SWEEP`])
//! - `connected.crawl` ([`jobs::connected_crawl::KIND_CRAWL`]), here though
//!   neither rule above covers it: networked work lives with the adapter
//! - `connected.refresh` ([`jobs::connected_refresh::KIND_REFRESH`]), which
//!   lives in `src/jobs/` but re-reads `ActivityPub` objects
//! - `connected.refresh_one` ([`jobs::connected_refresh::KIND_REFRESH_ONE`]),
//!   the same re-read of one looked-up post
//! - `connected.pull_trends` ([`jobs::connected_pull::KIND_PULL`]), which
//!   lives in `src/jobs/` but resolves `ActivityPub` objects
//!
//! # Remote history
//!
//! [`on_remote_history_requested`](ProtocolAdapter::on_remote_history_requested)
//! queues `federator.outbox_backfill` for the remote account whose profile
//! was opened ([`federation::fetch_object::queue_outbox_backfill`]).
//!
//! # Account events
//!
//! [`on_account_event`](ProtocolAdapter::on_account_event) reacts to each
//! [`AccountEvent`] as follows:
//!
//! - `ProfileChanged`: queues an `Update` of the actor
//!   ([`services::federation_out::after_profile_updated`]).
//! - `Deleted`: queues a `Delete` of the actor to every peer that knew it
//!   ([`services::federation_out::after_account_deleted`]). The `users.delete`
//!   job fires the event before it clears the relationship rows that
//!   function reads, and retries the job when it fails.
//! - `Suspended`, `Deactivated`, `Unsuspended`, `Reactivated`: queues an `Update` of the
//!   actor ([`services::federation_out::after_account_activation_changed`]) to every inbox
//!   that knows the account, the set the `Delete` uses. While the account is inactive the
//!   actor document is the minimal one with `"suspended": true`, and it keeps answering 200
//!   (only a deleted account is 410, which a peer reads as deletion); once it is active
//!   again the `Update` carries the full profile without the flag. No `Reject` of the
//!   remote follows is sent, so re-enabling restores the account completely.
//! - `Registered`, `PasswordChanged`: nothing is federated.
//!
//! Inbound, an actor document or `Update` with `"suspended": true` marks the mirror inactive
//! (its statuses stop showing) and an `Update` without the flag reactivates it.
//!
//! It is one of the two worked examples a new protocol copies: this one wraps
//! existing code, `protocols::fixture` is the minimal one.

use axum::Router;
use futures::future::BoxFuture;
use sqlx::PgConnection;

use crate::{
    api::well_known::{self, FingerLink, WebfingerContribution},
    config::Config,
    error::AppResult,
    federation,
    jobs::{self, HandlerFn, QUEUE_FEDERATOR_INCOMING, QUEUE_FEDERATOR_OUTGOING},
    models::{
        activitypub_actor::{self, ActivityPubActorWrite, ActorStatus},
        user::{
            User, local_ap_id, nickname_taken,
            register::{NICKNAME_FIELD, validated_nickname},
        },
    },
    protocols::{
        ProtocolId,
        adapter::ProtocolAdapter,
        events::AccountEvent,
        identity::{ClaimOutcome, Identity, IdentityStatus},
    },
    services,
    state::AppState,
    util::keys::generate_keypair_async,
};

/// The `ActivityPub` adapter.
#[derive(Debug, Clone, Copy)]
pub struct ActivityPub;

/// Every job kind `ActivityPub` owns, bound to its handler in `src/federation/`
/// or `src/services/federation_out/`.
const ACTIVITYPUB_JOB_HANDLERS: &[(&str, HandlerFn)] = &[
    (
        federation::delivery::KIND_DELIVER,
        federation::delivery::handle,
    ),
    (
        federation::dispatch::KIND_INCOMING,
        federation::dispatch::handle,
    ),
    (
        federation::forwarded::KIND_INCOMING_FORWARDED,
        federation::forwarded::handle,
    ),
    (
        federation::publisher::KIND_PUBLISH,
        federation::publisher::handle,
    ),
    (
        services::federation_out::KIND_PUBLISH_UPDATE,
        services::federation_out::handle_publish_update,
    ),
    (
        federation::dispatch::KIND_CLEANUP_RECEIVED,
        federation::dispatch::handle_cleanup_received,
    ),
    (
        federation::fetch_object::KIND_BACKFILL,
        federation::fetch_object::handle,
    ),
    (
        federation::fetch_object::KIND_QUOTE_BACKFILL,
        federation::fetch_object::handle_quote,
    ),
    (
        federation::fetch_object::KIND_OUTBOX_BACKFILL,
        federation::fetch_object::handle_outbox,
    ),
    (
        federation::featured_pins::KIND_SYNC,
        federation::featured_pins::handle,
    ),
    (
        federation::featured_tags::KIND_SYNC,
        federation::featured_tags::handle,
    ),
    (
        federation::remote_counts::KIND_REFRESH,
        federation::remote_counts::handle,
    ),
    (
        federation::remote_counts::KIND_SWEEP,
        federation::remote_counts::handle_sweep,
    ),
    (
        jobs::connected_crawl::KIND_CRAWL,
        jobs::connected_crawl::handle_crawl,
    ),
    (
        jobs::connected_refresh::KIND_REFRESH,
        jobs::connected_refresh::handle_refresh,
    ),
    (
        jobs::connected_refresh::KIND_REFRESH_ONE,
        jobs::connected_refresh::handle_refresh_one,
    ),
    (
        jobs::connected_pull::KIND_PULL,
        jobs::connected_pull::handle_pull,
    ),
];

/// The queues `ActivityPub` enqueues its inbound and outbound work onto.
const ACTIVITYPUB_JOB_QUEUES: &[&str] = &[QUEUE_FEDERATOR_INCOMING, QUEUE_FEDERATOR_OUTGOING];

impl ProtocolAdapter for ActivityPub {
    /// `ActivityPub`'s id.
    fn id(&self) -> ProtocolId {
        ProtocolId::ActivityPub
    }

    /// The routes of [`crate::api::activitypub`]: actors, objects, inboxes, outboxes.
    fn router(&self, state: &AppState) -> Router<AppState> {
        crate::api::activitypub::router(&state.config)
    }

    /// The `ActivityPub`-backed client routes of [`crate::api::activitypub_client_router`].
    fn client_api_router(&self, state: &AppState) -> Router<AppState> {
        crate::api::activitypub_client_router(state)
    }

    /// The federation job kinds listed in the module docs.
    fn job_handlers(&self) -> &'static [(&'static str, HandlerFn)] {
        ACTIVITYPUB_JOB_HANDLERS
    }

    /// The incoming and outgoing federator queues.
    fn job_queues(&self) -> &'static [&'static str] {
        ACTIVITYPUB_JOB_QUEUES
    }

    /// The actor id and profile aliases, and the profile-page, self and subscribe links.
    fn webfinger(&self, config: &Config, user: &User) -> WebfingerContribution {
        well_known::activitypub_contribution(user, config)
    }

    /// The `lrdd` link naming the `WebFinger` template.
    fn host_meta_links(&self, config: &Config) -> Vec<FingerLink> {
        well_known::activitypub_host_meta_links(config)
    }

    /// `NodeInfo` names it `activitypub`.
    fn nodeinfo_protocol(&self) -> Option<&'static str> {
        Some("activitypub")
    }

    /// `nickname`, the key registration errors already use.
    fn identifier_field(&self) -> &'static str {
        NICKNAME_FIELD
    }

    /// Today's registration rules for a nickname.
    fn validate_identifier(
        &self,
        requested: &str,
        _config: &Config,
    ) -> Result<String, Vec<String>> {
        validated_nickname(requested)
    }

    /// The nickname itself: every valid nickname is a valid `ActivityPub` ID.
    fn derive_identifier(&self, nickname: &str, _config: &Config) -> String {
        nickname.to_owned()
    }

    /// Whether any account already has the nickname, in any case.
    fn identifier_taken<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        identifier: &'a str,
    ) -> BoxFuture<'a, AppResult<bool>> {
        Box::pin(nickname_taken(conn, identifier))
    }

    /// The actor URL of the local account named `identifier`.
    fn identifier_uri(&self, identifier: &str, config: &Config) -> String {
        local_ap_id(&config.base_url, identifier)
    }

    /// The account's `activitypub_actors` row as an identity, `None` without one.
    fn identity<'a>(
        &'a self,
        state: &'a AppState,
        user: &'a User,
    ) -> BoxFuture<'a, AppResult<Option<Identity>>> {
        Box::pin(async move {
            let row = activitypub_actor::get(&state.db, user.id).await?;
            Ok(row.map(|actor| Identity {
                identifier: user.nickname.clone(),
                uri: user.ap_id.clone(),
                status: match actor.status {
                    ActorStatus::Pending => IdentityStatus::Pending,
                    ActorStatus::Active => IdentityStatus::Active,
                },
            }))
        })
    }

    /// Queues the outbox backfill of a remote account whose history was read.
    ///
    /// See [`federation::fetch_object::queue_outbox_backfill`]: it applies
    /// `REMOTE_OUTBOX_BACKFILL` and the per-account cooldown itself.
    fn on_remote_history_requested<'a>(
        &'a self,
        state: &'a AppState,
        user: &'a User,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(federation::fetch_object::queue_outbox_backfill(state, user))
    }

    /// Federates a profile `Update` or an account `Delete`; see the module docs for every event.
    ///
    /// The match has no wildcard, so a new [`AccountEvent`] forces a decision here.
    fn on_account_event<'a>(
        &'a self,
        state: &'a AppState,
        user: &'a User,
        event: AccountEvent,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            match event {
                AccountEvent::ProfileChanged => {
                    services::federation_out::after_profile_updated(state, user).await;
                }
                AccountEvent::Deleted => {
                    services::federation_out::after_account_deleted(state, user).await?;
                }
                // A suspension, a deactivation and their reversals each announce the
                // actor's new state as an `Update`; the document renders from the row.
                AccountEvent::Suspended
                | AccountEvent::Deactivated
                | AccountEvent::Unsuspended
                | AccountEvent::Reactivated => {
                    services::federation_out::after_account_activation_changed(state, user).await?;
                }
                AccountEvent::Registered | AccountEvent::PasswordChanged => {}
            }
            Ok(())
        })
    }

    /// Writes the account's active `activitypub_actors` row: keys, inbox URLs and so on.
    ///
    /// The actor URL is built from the nickname, so `identifier` is not
    /// stored: the row holds the endpoints derived from the account's actor
    /// id and a key pair generated here. `Taken` when the account already has
    /// a row.
    fn claim<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        user: &'a User,
        _identifier: &'a str,
        state: &'a AppState,
    ) -> BoxFuture<'a, AppResult<ClaimOutcome>> {
        Box::pin(async move {
            let keys = generate_keypair_async().await?;
            let write =
                ActivityPubActorWrite::for_local_account(user, &state.config.base_url, keys);
            let inserted = activitypub_actor::insert_new(conn, &write).await?;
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
    use crate::{
        models::user::inbox,
        test_fixtures::{federating_user, local_user, remote_user, write_actor},
        test_support::app_state,
    };

    /// Inputs spanning valid, too-long, bad-character, blank and reserved nicknames.
    const NICKNAMES: [&str; 8] = [
        "alice",
        "Alice_Doe-1",
        "  padded  ",
        "",
        "a-nickname-that-is-way-too-long-to-pass",
        "bad.char",
        "admin",
        "Admin",
    ];

    /// The adapter's validator gives the verdict and messages `validated_nickname` gives.
    #[test]
    fn validation_agrees_with_the_nickname_rules() {
        let config = Config::for_tests();
        for requested in NICKNAMES {
            assert_eq!(
                ActivityPub.validate_identifier(requested, &config),
                validated_nickname(requested),
                "for {requested:?}"
            );
        }
    }

    /// Spot checks of the verdicts themselves, so agreement cannot hide a broken rule.
    #[test]
    fn validation_verdicts() {
        let config = Config::for_tests();
        let verdict = |requested: &str| ActivityPub.validate_identifier(requested, &config);
        assert_eq!(
            verdict("  alice "),
            Ok("alice".to_owned()),
            "valid, trimmed"
        );
        assert!(verdict(&"a".repeat(31)).is_err(), "too long");
        assert!(verdict("bad.char").is_err(), "bad character");
        assert!(verdict("admin").is_err(), "reserved");
        assert!(verdict("").is_err(), "blank");
    }

    /// The field key and derivation keep today's behaviour.
    #[test]
    fn field_and_derivation_keep_the_nickname() {
        let config = Config::for_tests();
        assert_eq!(ActivityPub.identifier_field(), "nickname", "field");
        assert_eq!(
            ActivityPub.derive_identifier("Cool_Guy", &config),
            "Cool_Guy",
            "derived ID"
        );
    }

    /// The URI is the actor URL.
    #[test]
    fn uri_is_the_actor_url() {
        let config = Config::for_tests();
        assert_eq!(
            ActivityPub.identifier_uri("alice", &config),
            local_ap_id(&config.base_url, "alice"),
            "uri"
        );
    }

    /// Taken is the case-insensitive nickname check.
    #[tokio::test]
    async fn taken_means_a_nickname_in_any_case() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let _user = local_user(db.pool(), "Taken_Name").await;
        let mut conn = db.pool().acquire().await.expect("a connection");

        let same = ActivityPub.identifier_taken(&mut conn, "Taken_Name").await;
        let other_case = ActivityPub.identifier_taken(&mut conn, "taken_name").await;
        let free = ActivityPub.identifier_taken(&mut conn, "free_name").await;

        assert!(same.expect("lookup"), "same spelling");
        assert!(other_case.expect("lookup"), "other case");
        assert!(!free.expect("lookup"), "unused nickname");
    }

    /// A registered local user is an active identity at its actor URL.
    #[tokio::test]
    async fn local_user_identity_is_active_at_the_actor_url() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = federating_user(db.pool(), "identity_user").await;

        let identity = ActivityPub.identity(&state, &user).await;

        assert_eq!(
            identity.expect("lookup"),
            Some(Identity {
                identifier: "identity_user".to_owned(),
                uri: local_ap_id(&state.config.base_url, "identity_user"),
                status: IdentityStatus::Active,
            }),
            "identity"
        );
    }

    /// Claiming writes an active row with the account's endpoints and a fresh key pair, once.
    #[tokio::test]
    async fn claim_writes_the_active_actor_row_once() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = local_user(db.pool(), "claim_user").await;
        let mut conn = db.pool().acquire().await.expect("a connection");

        let first = ActivityPub
            .claim(&mut conn, &user, "claim_user", &state)
            .await;
        let second = ActivityPub
            .claim(&mut conn, &user, "claim_user", &state)
            .await;

        assert_eq!(first.expect("first claim"), ClaimOutcome::Claimed, "first");
        assert_eq!(second.expect("second claim"), ClaimOutcome::Taken, "second");
        let row = activitypub_actor::get(db.pool(), user.id)
            .await
            .expect("the row reads")
            .expect("the row exists");
        assert_eq!(row.status, ActorStatus::Active, "status");
        assert_eq!(
            row.inbox,
            Some(inbox(&user.ap_id)),
            "inbox derived from the account"
        );
        assert_eq!(
            row.shared_inbox,
            Some(format!("{}/inbox", state.config.base_url)),
            "the instance-wide shared inbox"
        );
        assert!(
            row.public_key.is_some() && row.private_key.is_some(),
            "a key pair was generated"
        );
    }

    /// A pending actor row is a pending identity.
    #[tokio::test]
    async fn pending_actor_is_a_pending_identity() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = federating_user(db.pool(), "pending_user").await;
        let updated =
            sqlx::query("UPDATE activitypub_actors SET status = 'pending' WHERE user_id = $1")
                .bind(user.id)
                .execute(db.pool())
                .await
                .expect("the status updates")
                .rows_affected();
        assert_eq!(updated, 1, "one actor row is pending");

        let identity = ActivityPub.identity(&state, &user).await;

        let identity = identity.expect("lookup").expect("enrolled");
        assert_eq!(identity.status, IdentityStatus::Pending, "status");
    }

    /// A user without an actor row is not enrolled.
    #[tokio::test]
    async fn user_without_an_actor_row_has_no_identity() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = local_user(db.pool(), "unenrolled_user").await;

        let identity = ActivityPub.identity(&state, &user).await;

        assert_eq!(identity.expect("lookup"), None, "not enrolled");
    }

    /// A remote mirror's identity is its own actor id.
    #[tokio::test]
    async fn remote_user_identity_uses_its_actor_id() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = remote_user(db.pool(), "far_away").await;
        let _row = write_actor(db.pool(), &ActivityPubActorWrite::bare(user.id)).await;

        let identity = ActivityPub.identity(&state, &user).await;

        let identity = identity.expect("lookup").expect("enrolled");
        assert_eq!(identity.uri, user.ap_id, "uri");
    }
}
