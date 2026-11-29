//! The trait every protocol implements to plug into the application.

use axum::{Router, routing::MethodRouter};
use futures::future::BoxFuture;
use sqlx::PgConnection;

use crate::{
    api::well_known::{FingerLink, WebfingerContribution},
    config::Config,
    error::AppResult,
    jobs::HandlerFn,
    models::user::User,
    protocols::{
        ProtocolId,
        events::AccountEvent,
        identity::{ClaimOutcome, Identity},
    },
    state::AppState,
};

/// One protocol's entry point into the application.
///
/// The registry ([`crate::protocols::registry`]) hands out one adapter per
/// [`ProtocolId`], and [`crate::app`] mounts only the adapters the operator
/// enabled with `PROTOCOLS`.
///
/// # The convention for methods
///
/// - A **required** method (no default body) is something every protocol
///   must decide for itself. A new protocol cannot compile until it answers.
/// - A method **with a default** that does nothing is an *optional hook*: a
///   protocol overrides it only when it has something to contribute.
///
/// A new hook follows this rule. Every hook added here must also be
/// implemented by the fixture adapter (`protocols::fixture`, in test builds)
/// and tested through it. `docs/ADDING_A_PROTOCOL.md` says which step of
/// adding a protocol fills in which method.
pub trait ProtocolAdapter: Sync {
    /// The protocol this adapter speaks.
    fn id(&self) -> ProtocolId;

    /// The protocol's own HTTP routes, or `Router::new()` if it has none.
    ///
    /// The routes are merged at the top level of the application router, so
    /// they must carry their full paths.
    fn router(&self, state: &AppState) -> Router<AppState>;

    /// The routes this protocol adds to the Mastodon/Pleroma-compatible client API.
    ///
    /// Core's client routes (login, credentials, settings, instance info) are
    /// always mounted by [`crate::api::core_router`]; the routes that only
    /// make sense for this protocol's data (`ActivityPub` adds its statuses,
    /// timelines and relationships) come from here. They are kept apart from
    /// [`Self::router`], the protocol's own server-to-server routes. Like
    /// those, they must carry their full paths (`/api/v1/...`), and
    /// [`crate::app`] merges them only while the protocol is enabled, so no
    /// route may repeat one of core's or another protocol's. The default is
    /// no routes.
    fn client_api_router(&self, _state: &AppState) -> Router<AppState> {
        Router::new()
    }

    /// The background job kinds this protocol handles, each with its handler.
    ///
    /// [`crate::job_registry`] registers them only while the protocol is
    /// enabled, so a disabled protocol has no handlers. A kind must not repeat
    /// one of core's or another protocol's. The default is no job kinds.
    fn job_handlers(&self) -> &'static [(&'static str, HandlerFn)] {
        &[]
    }

    /// The job queues this protocol enqueues onto.
    ///
    /// Each one must be in [`crate::jobs::DEFAULT_JOB_QUEUES`], or the default
    /// worker never drains it. The default is no queues.
    fn job_queues(&self) -> &'static [&'static str] {
        &[]
    }

    /// The `/.well-known` paths this protocol alone serves, each with its handler.
    ///
    /// [`crate::discovery::router`] mounts them only while the protocol is
    /// enabled. Every path must start with `/.well-known/` and must not be
    /// claimed by core or another protocol; a document several protocols
    /// contribute to is core's, not an owned path. The default is no paths.
    fn well_known_routes(&self) -> Vec<(&'static str, MethodRouter<AppState>)> {
        Vec::new()
    }

    /// The aliases and links this protocol adds to a local user's `WebFinger` document.
    ///
    /// Core answers the lookup and writes the subject; then, for each enabled
    /// protocol in registry order, it appends this contribution. It may read
    /// the database, for a protocol whose identity lives in a table of its own.
    /// The default contributes nothing.
    ///
    /// # Errors
    ///
    /// Any failure of the protocol's lookup, such as a database error.
    fn webfinger<'a>(
        &'a self,
        _state: &'a AppState,
        _user: &'a User,
    ) -> BoxFuture<'a, AppResult<WebfingerContribution>> {
        Box::pin(async { Ok(WebfingerContribution::default()) })
    }

    /// The links this protocol adds to the host-meta document.
    ///
    /// host-meta (`/.well-known/host-meta`) is a shared document: core writes
    /// the XRD root, then appends the links of each enabled protocol in
    /// registry order. `ActivityPub` adds its `WebFinger` template (the `lrdd`
    /// link); later, XMPP adds its `WebSocket` and BOSH connection links here
    /// (XEP-0156). The default contributes nothing.
    fn host_meta_links(&self, _config: &Config) -> Vec<FingerLink> {
        Vec::new()
    }

    /// The name `NodeInfo` lists this protocol under in `protocols`.
    ///
    /// `NodeInfo` has its own fixed vocabulary of protocol names
    /// (<https://nodeinfo.diaspora.software>), which is not always the
    /// `WiredBE` [`ProtocolId`]. A protocol `NodeInfo` has no name for returns
    /// `None` and is left out of the list. Core lists the names of the enabled
    /// protocols in registry order. The default is no name.
    fn nodeinfo_protocol(&self) -> Option<&'static str> {
        None
    }

    /// The [`FieldErrors`](crate::models::user::register::FieldErrors) key of this protocol's ID.
    ///
    /// Errors from [`Self::validate_identifier`] are reported under it.
    /// `ActivityPub` answers `"nickname"`, which keeps the keys of existing
    /// registration errors.
    fn identifier_field(&self) -> &'static str;

    /// Normalises `requested` and accepts it as this protocol's ID, or says why not.
    ///
    /// Returns the normalised ID on success and every message the ID earned
    /// on failure. It judges the shape only; whether the ID is free is
    /// [`Self::identifier_taken`].
    ///
    /// # Errors
    ///
    /// The messages, in the order the rules ran.
    fn validate_identifier(&self, requested: &str, config: &Config) -> Result<String, Vec<String>>;

    /// Converts any `WiredBE` nickname into an ID this protocol accepts.
    ///
    /// The result must pass [`Self::validate_identifier`] for every valid
    /// nickname. It need not be free:
    /// [`suggest_identifier`](crate::protocols::identity::suggest_identifier)
    /// makes it unique.
    fn derive_identifier(&self, nickname: &str, config: &Config) -> String;

    /// Whether `identifier` already belongs to an account of this protocol.
    ///
    /// # Errors
    ///
    /// Any database failure.
    fn identifier_taken<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        identifier: &'a str,
    ) -> BoxFuture<'a, AppResult<bool>>;

    /// `identifier` written as a URI, for linking identities across protocols.
    ///
    /// `ActivityPub` gives the actor URL.
    fn identifier_uri(&self, identifier: &str, config: &Config) -> String;

    /// The identity `user` has on this protocol, or `None` when not enrolled.
    ///
    /// The protocol's own main table is the identity record: a row there
    /// means enrolled, and its status says whether the identity is claimed.
    ///
    /// # Errors
    ///
    /// Any database failure.
    fn identity<'a>(
        &'a self,
        state: &'a AppState,
        user: &'a User,
    ) -> BoxFuture<'a, AppResult<Option<Identity>>>;

    /// Writes `user`'s identity on this protocol inside the caller's transaction.
    ///
    /// `identifier` is already validated. The write goes through `conn`, which
    /// is the caller's open transaction, so a claim that is later rolled back
    /// leaves nothing behind. It relies on the protocol's unique constraint
    /// to answer [`ClaimOutcome::Taken`] on a race; the claim rules are in
    /// [`crate::protocols::identity`].
    ///
    /// # Errors
    ///
    /// Any database failure other than the identity being taken.
    fn claim<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        user: &'a User,
        identifier: &'a str,
        state: &'a AppState,
    ) -> BoxFuture<'a, AppResult<ClaimOutcome>>;

    /// Reacts to something that happened to `user`'s account, after it committed.
    ///
    /// Core fires the event through [`crate::protocols::events::dispatch`]; the
    /// account is already in its new state, so an error is logged and changes
    /// nothing, except for a caller that fires through
    /// [`dispatch_checked`](crate::protocols::events::dispatch_checked) and
    /// retries, as the `users.delete` job does for `Deleted`, so the hook
    /// must be safe to run twice. Network work (federating, announcing) must go into a job
    /// here, not run inline. The default does nothing.
    ///
    /// # Errors
    ///
    /// Any failure of the protocol's reaction.
    fn on_account_event<'a>(
        &'a self,
        _state: &'a AppState,
        _user: &'a User,
        _event: AccountEvent,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Reacts to a first-page read of the remote account `user`'s posting history.
    ///
    /// Core calls it through [`crate::protocols::events::remote_history_requested`]
    /// when a client opens a remote profile, so a protocol that can read an
    /// account's earlier posts from its origin may queue that fetch and the
    /// profile fills in on the next load. The read does not wait for it, and
    /// an error is logged and changes nothing, so the hook must only decide
    /// and enqueue: the fetching belongs in a job. It runs for every read of a
    /// first page, so it must also be cheap and decide for itself how often to
    /// queue. The default does nothing.
    ///
    /// # Errors
    ///
    /// Any failure of the protocol's decision or enqueue.
    fn on_remote_history_requested<'a>(
        &'a self,
        _state: &'a AppState,
        _user: &'a User,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Sees the new plaintext password inside the password-change transaction.
    ///
    /// It runs through `conn`, the caller's open transaction, because this is
    /// the only moment the plaintext exists. It is for protocols that must
    /// derive their own credentials from it, such as XMPP SCRAM. The plaintext
    /// must never be stored or logged; keep only what is derived from it. An
    /// error rolls the password change back. The default does nothing.
    ///
    /// # Errors
    ///
    /// Any failure to derive or write the protocol's credentials.
    fn on_password_change_in_tx<'a>(
        &'a self,
        _conn: &'a mut PgConnection,
        _user: &'a User,
        _new_password: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}
