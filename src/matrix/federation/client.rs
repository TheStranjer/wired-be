//! The client every outbound Matrix federation request goes through.
//!
//! [`FederationClient`] sends JSON requests to other homeservers:
//! [`get_json`](FederationClient::get_json),
//! [`put_json`](FederationClient::put_json) and
//! [`post_json`](FederationClient::post_json). Each call:
//!
//! 1. refuses when federation is off (`MATRIX_FEDERATION=false`) or the
//!    destination is this server;
//! 2. resolves the server name ([`Resolver`]) to a host and port, with the
//!    `Host` header to send;
//! 3. signs the request ([`sign_request`]) and sends it over [`HttpClient`],
//!    so its SSRF guard applies, with a total timeout (60 s unless the call
//!    overrides it) and a cap on the response (10 MiB, or 50 MiB for the
//!    join and state endpoints, see [`CallOptions::large`]);
//! 4. turns a success into its JSON and an error response into
//!    [`FederationError::Remote`], with the `errcode` and `error` of the
//!    Matrix error body; network, TLS, timeout and DNS failures have their
//!    own variants;
//! 5. logs one `warn` event for a failure, with the `destination`, the `path`
//!    and the error `kind`.
//!
//! The connection goes to the host the resolver chose, so the TLS name the
//! server must present is that host. For a server whose SRV record points
//! at another host, that is the target and not the server name the spec asks
//! for: `reqwest` cannot connect to one host and present another name.
//!
//! # Destination health
//!
//! A destination that is unreachable or answers 5xx goes into back-off (see
//! [`backoff`]): [`is_backing_off`](FederationClient::is_backing_off) says
//! so, for the callers that queue work and would rather wait. Calls made
//! while it is backing off are still sent, for a join a user is waiting on;
//! a failure while it is already backing off does not lengthen the
//! interval. A success, or any answer below 500, ends the back-off.
//!
//! [`put_json_retrying`](FederationClient::put_json_retrying), which sends
//! transactions, first tries again within the call, pausing
//! [`SEND_RETRY_DELAYS`] between attempts, so a destination that is down for
//! seconds never goes into back-off. Only the final failure counts. When the
//! process starts shutting down (the client's [`Shutdown`] fires) the pauses
//! end at once and the call returns [`FederationError::Interrupted`], which
//! does not count against the destination.
//!
//! Reference: Synapse `synapse/http/matrixfederationclient.py`.

pub mod backoff;
pub mod error;
pub mod flight;
pub mod ttl_cache;

#[cfg(test)]
mod tests;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use reqwest::Method;
use serde_json::Value;
use sqlx::PgPool;
use tracing::warn;

use self::{
    backoff::{SEND_RETRY_DELAYS, next_interval, random_jitter},
    flight::Flights,
    ttl_cache::TtlCache,
};
use super::{
    auth::sign_request,
    hierarchy::HierarchyCache,
    remote_join::ResolvedAlias,
    resolve::{Destination, Resolver},
};
use crate::{
    config::MatrixConfig,
    http_client::{HttpClient, HttpResponse, RequestSpec},
    matrix::{error::MatrixError, media::remote::FetchOutcome, signing_key::ServerSigningKey},
    models::matrix_destination::{self, Failure},
    rate_limit::{Clock, SystemClock},
    util::shutdown::Shutdown,
};

pub use self::error::FederationError;

/// The response cap of an ordinary call: 10 MiB.
pub const DEFAULT_MAX_BYTES: usize = 10 * 1024 * 1024;
/// The response cap of the join and state endpoints: 50 MiB.
pub const LARGE_MAX_BYTES: usize = 50 * 1024 * 1024;
/// The total time an ordinary call may take: 60 seconds.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a looked-up room alias is remembered: 5 minutes.
pub const ALIAS_CACHE_TTL: Duration = Duration::from_mins(5);
/// The `Accept` of a JSON call.
const JSON_ACCEPT: &str = "application/json";
/// The `Accept` of a media call: the answer is `multipart/mixed`.
const MEDIA_ACCEPT: &str = "multipart/mixed, */*;q=0.5";

/// How one call is limited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallOptions {
    /// The most response-body bytes accepted.
    pub max_bytes: usize,
    /// The total time allowed, response body included.
    pub timeout: Duration,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl CallOptions {
    /// The limits of the join and state endpoints, whose answers are big.
    #[must_use]
    pub const fn large() -> Self {
        Self {
            max_bytes: LARGE_MAX_BYTES,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// These limits with another `timeout`.
    #[must_use]
    pub const fn with_timeout(self, timeout: Duration) -> Self {
        Self { timeout, ..self }
    }

    /// These limits with another response cap.
    #[must_use]
    pub const fn with_max_bytes(self, max_bytes: usize) -> Self {
        Self { max_bytes, ..self }
    }
}

/// One request to send.
struct Call<'a> {
    /// The verb.
    method: Method,
    /// The server name the request goes to.
    destination: &'a str,
    /// The path and query, beginning with `/`.
    path: &'a str,
    /// The JSON body, if any.
    body: Option<&'a Value>,
    /// The limits of the call.
    options: &'a CallOptions,
    /// The `Accept` header to send.
    accept: &'a str,
}

/// A point on the clock paired with the wall time it stood at.
#[derive(Clone, Copy, Debug)]
struct Epoch {
    /// The clock reading when the client was made.
    start: Instant,
    /// The Unix time in milliseconds then.
    unix_ms: i64,
}

/// Sends signed JSON requests to other homeservers.
#[derive(Debug)]
pub struct FederationClient {
    /// Where destination health is kept.
    pool: PgPool,
    /// Sends the requests, behind its SSRF guard.
    http: HttpClient,
    /// Finds where a server name connects.
    resolver: Resolver,
    /// Signs the requests.
    key: Arc<ServerSigningKey>,
    /// This server's name, which is never a destination.
    server_name: String,
    /// Whether anything may be sent (`MATRIX_FEDERATION`).
    enabled: bool,
    /// `https`, except in tests that talk to a plain-HTTP mock.
    scheme: &'static str,
    /// The pauses between the attempts of a retrying `PUT`.
    send_retry_delays: Vec<Duration>,
    /// Fires when the process starts shutting down, cutting those pauses short.
    shutdown: Shutdown,
    /// Ages the back-off.
    clock: Arc<dyn Clock>,
    /// Turns the clock into Unix time.
    epoch: Epoch,
    /// The remote-media fetches running now, see [`crate::matrix::media::remote`].
    media_flights: Flights<FetchOutcome>,
    /// The joins of local users to remote rooms running now, see
    /// [`crate::matrix::federation::remote_join`].
    join_flights: Flights<Result<String, MatrixError>>,
    /// Answers of other servers' directory queries, kept briefly.
    directory_answers: TtlCache<Value>,
    /// What other servers said of the rooms of space trees, see
    /// [`crate::matrix::federation::hierarchy`].
    hierarchy_cache: HierarchyCache,
    /// The room aliases of other servers looked up lately, see
    /// [`remote_join::resolve_alias`](crate::matrix::federation::remote_join::resolve_alias).
    alias_cache: TtlCache<ResolvedAlias>,
}

impl FederationClient {
    /// A client for the server `config` names, signing with `key`.
    ///
    /// Requests go through `http` to what `resolver` finds; `pool` keeps the
    /// health of the destinations.
    #[must_use]
    pub fn new(
        pool: PgPool,
        http: HttpClient,
        resolver: Resolver,
        key: Arc<ServerSigningKey>,
        config: &MatrixConfig,
    ) -> Self {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        Self {
            pool,
            http,
            resolver,
            key,
            server_name: config.server_name.clone(),
            enabled: config.federation.get(),
            scheme: "https",
            send_retry_delays: SEND_RETRY_DELAYS.to_vec(),
            shutdown: Shutdown::default(),
            epoch: Epoch::at(clock.as_ref()),
            clock,
            media_flights: Flights::default(),
            join_flights: Flights::default(),
            directory_answers: TtlCache::default(),
            hierarchy_cache: HierarchyCache::default(),
            alias_cache: TtlCache::default(),
        }
    }

    /// The answer kept under `key` for a directory query, if it is still good.
    #[must_use]
    pub fn cached_directory_answer(&self, key: &str) -> Option<Value> {
        self.directory_answers.get(key, self.clock.now())
    }

    /// Keeps `answer` under `key` for `ttl`, by the client's clock.
    pub fn keep_directory_answer(&self, key: String, answer: Value, ttl: Duration) {
        self.directory_answers
            .insert(key, answer, self.clock.now(), ttl);
    }

    /// The answers other servers gave about the rooms of space trees, kept five minutes.
    #[must_use]
    pub const fn hierarchy_cache(&self) -> &HierarchyCache {
        &self.hierarchy_cache
    }

    /// What `alias` named when it was looked up less than [`ALIAS_CACHE_TTL`] ago.
    #[must_use]
    pub fn cached_alias(&self, alias: &str) -> Option<ResolvedAlias> {
        self.alias_cache.get(alias, self.clock.now())
    }

    /// Remembers that `alias` names `resolved`, for [`ALIAS_CACHE_TTL`].
    pub fn remember_alias(&self, alias: &str, resolved: ResolvedAlias) {
        self.alias_cache.insert(
            alias.to_owned(),
            resolved,
            self.clock.now(),
            ALIAS_CACHE_TTL,
        );
    }

    /// The remote-media fetches running now, so concurrent requests share one.
    #[must_use]
    pub const fn media_flights(&self) -> &Flights<FetchOutcome> {
        &self.media_flights
    }

    /// The remote joins running now, so a retried join waits for the one in progress.
    #[must_use]
    pub const fn join_flights(&self) -> &Flights<Result<String, MatrixError>> {
        &self.join_flights
    }

    /// A client that reaches nobody, for tests that only need one to exist.
    #[cfg(test)]
    #[must_use]
    pub fn for_tests(pool: &PgPool, key: Arc<ServerSigningKey>, config: &MatrixConfig) -> Self {
        let http = HttpClient::new_for_tests("Wired (https://wired.test)");
        let resolver = Resolver::new(http.clone(), Arc::new(test_support::NoDns));
        Self::new(pool.clone(), http, resolver, key, config).with_send_retry_delays(&[])
    }

    /// This client sending over plain HTTP, to reach the mock servers of tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_plain_http(mut self) -> Self {
        self.scheme = "http";
        self
    }

    /// A client for a plain-HTTP mock on loopback, `clock` ageing the back-off.
    #[cfg(test)]
    #[must_use]
    pub fn for_tests_over_http(
        pool: &PgPool,
        key: Arc<ServerSigningKey>,
        config: &MatrixConfig,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self::for_tests(pool, key, config)
            .with_clock(clock)
            .with_plain_http()
    }

    /// This client with `clock` ageing the back-off, so tests can move time.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.epoch = Epoch::at(clock.as_ref());
        self.clock = clock;
        self
    }

    /// This client pausing `delays` between the attempts of a retrying `PUT`.
    ///
    /// See [`put_json_retrying`](Self::put_json_retrying). One more attempt follows each delay; none means a single attempt.
    #[must_use]
    pub fn with_send_retry_delays(mut self, delays: &[Duration]) -> Self {
        self.send_retry_delays = delays.to_vec();
        self
    }

    /// This client stopping the retries of a retrying `PUT` when `shutdown` fires.
    ///
    /// A client made by [`new`](Self::new) has a signal of its own, which
    /// fires only through [`shutdown`](Self::shutdown).
    #[must_use]
    pub fn with_shutdown(mut self, shutdown: Shutdown) -> Self {
        self.shutdown = shutdown;
        self
    }

    /// The signal that cuts the retries of [`put_json_retrying`](Self::put_json_retrying) short.
    #[must_use]
    pub const fn shutdown(&self) -> &Shutdown {
        &self.shutdown
    }

    /// `GET`s `path_and_query` from `destination`, with the default limits.
    ///
    /// # Errors
    ///
    /// A [`FederationError`] for each way the call can fail, see the
    /// [module docs](self).
    pub async fn get_json(
        &self,
        destination: &str,
        path_and_query: &str,
    ) -> Result<Value, FederationError> {
        self.get_json_with(destination, path_and_query, &CallOptions::default())
            .await
    }

    /// `GET`s `path_and_query` from `destination`, within `options`.
    ///
    /// # Errors
    ///
    /// As [`get_json`](Self::get_json).
    pub async fn get_json_with(
        &self,
        destination: &str,
        path_and_query: &str,
        options: &CallOptions,
    ) -> Result<Value, FederationError> {
        self.request(
            &Call {
                method: Method::GET,
                destination,
                path: path_and_query,
                body: None,
                options,
                accept: JSON_ACCEPT,
            },
            read_json,
        )
        .await
    }

    /// `GET`s a media endpoint of `destination` and returns the answer as it came.
    ///
    /// The body is not parsed: the media endpoints answer `multipart/mixed`.
    /// A status outside 2xx is the same [`FederationError`] as for the JSON
    /// calls, and `options` limit the call, so a caller that takes files sets
    /// [`CallOptions::with_max_bytes`] to what it accepts.
    ///
    /// # Errors
    ///
    /// As [`get_json`](Self::get_json), except that no body is parsed.
    pub async fn get_media(
        &self,
        destination: &str,
        path_and_query: &str,
        options: &CallOptions,
    ) -> Result<HttpResponse, FederationError> {
        self.request(
            &Call {
                method: Method::GET,
                destination,
                path: path_and_query,
                body: None,
                options,
                accept: MEDIA_ACCEPT,
            },
            read_success,
        )
        .await
    }

    /// `PUT`s `body` to `path` on `destination`, with the default limits.
    ///
    /// # Errors
    ///
    /// As [`get_json`](Self::get_json).
    pub async fn put_json(
        &self,
        destination: &str,
        path: &str,
        body: &Value,
    ) -> Result<Value, FederationError> {
        self.put_json_with(destination, path, body, &CallOptions::default())
            .await
    }

    /// `PUT`s `body` to `path` on `destination`, trying again when it is down.
    ///
    /// A failure that says the destination is down or unreachable (see
    /// [`FederationError::is_destination_failure`]) is retried after each of
    /// the client's retry delays. Other failures, a `4xx` answer included,
    /// end the call at once. The destination's health is updated once, from
    /// the final outcome, so a destination that comes back within the delays is
    /// never put into back-off.
    ///
    /// When the client's [`shutdown`](Self::shutdown) signal fires during a
    /// delay (or has fired before one), the call stops there and returns
    /// [`FederationError::Interrupted`] without touching the destination's
    /// health, so the next process sends to it at once. An attempt already
    /// under way is let finish; only the waits between attempts are cut short.
    ///
    /// # Errors
    ///
    /// As [`get_json`](Self::get_json), the last attempt's;
    /// [`FederationError::Interrupted`] when shutdown cut the retries short.
    pub async fn put_json_retrying(
        &self,
        destination: &str,
        path: &str,
        body: &Value,
    ) -> Result<Value, FederationError> {
        let options = CallOptions::default();
        let call = Call {
            method: Method::PUT,
            destination,
            path,
            body: Some(body),
            options: &options,
            accept: JSON_ACCEPT,
        };
        let mut outcome = self.attempt(&call, read_json).await;
        for delay in &self.send_retry_delays {
            let Err(err) = &outcome else { break };
            if !err.is_destination_failure() {
                break;
            }
            warn!(
                destination,
                path,
                kind = err.kind(),
                error = %err,
                retry_in_secs = delay.as_secs(),
                "federation request failed; trying again"
            );
            let interrupted = tokio::select! {
                biased;
                () = self.shutdown.wait() => true,
                () = tokio::time::sleep(*delay) => false,
            };
            if interrupted {
                warn!(
                    destination,
                    path,
                    "shutting down; federation retries stopped, the destination is not backed off"
                );
                return Err(FederationError::Interrupted);
            }
            outcome = self.attempt(&call, read_json).await;
        }
        self.settle(&call, outcome.as_ref().err()).await;
        outcome
    }

    /// `PUT`s `body` to `path` on `destination`, within `options`.
    ///
    /// # Errors
    ///
    /// As [`get_json`](Self::get_json).
    pub async fn put_json_with(
        &self,
        destination: &str,
        path: &str,
        body: &Value,
        options: &CallOptions,
    ) -> Result<Value, FederationError> {
        self.request(
            &Call {
                method: Method::PUT,
                destination,
                path,
                body: Some(body),
                options,
                accept: JSON_ACCEPT,
            },
            read_json,
        )
        .await
    }

    /// `POST`s `body` to `path` on `destination`, with the default limits.
    ///
    /// # Errors
    ///
    /// As [`get_json`](Self::get_json).
    pub async fn post_json(
        &self,
        destination: &str,
        path: &str,
        body: &Value,
    ) -> Result<Value, FederationError> {
        self.post_json_with(destination, path, body, &CallOptions::default())
            .await
    }

    /// `POST`s `body` to `path` on `destination`, within `options`.
    ///
    /// # Errors
    ///
    /// As [`get_json`](Self::get_json).
    pub async fn post_json_with(
        &self,
        destination: &str,
        path: &str,
        body: &Value,
        options: &CallOptions,
    ) -> Result<Value, FederationError> {
        self.request(
            &Call {
                method: Method::POST,
                destination,
                path,
                body: Some(body),
                options,
                accept: JSON_ACCEPT,
            },
            read_json,
        )
        .await
    }

    /// Whether `destination` is failing and should be left alone for now.
    ///
    /// Callers that queue work check it before sending; a direct call does
    /// not, and is sent regardless. A database failure counts as not
    /// backing off.
    pub async fn is_backing_off(&self, destination: &str) -> bool {
        let health = match matrix_destination::get(&self.pool, destination).await {
            Ok(health) => health,
            Err(err) => {
                warn!(destination, error = %err, "reading the health of a federation destination failed");
                return false;
            }
        };
        health.is_some_and(|row| row.is_backing_off(self.now_ms()))
    }

    /// How much longer `destination` is to be left alone, `None` when it is not backing off.
    ///
    /// Callers that queue work use it to schedule their next try. A database
    /// failure counts as not backing off.
    pub async fn backoff_remaining(&self, destination: &str) -> Option<Duration> {
        let health = match matrix_destination::get(&self.pool, destination).await {
            Ok(health) => health?,
            Err(err) => {
                warn!(destination, error = %err, "reading the health of a federation destination failed");
                return None;
            }
        };
        let remaining_ms = health
            .retry_last_ts
            .saturating_add(health.retry_interval_ms)
            .saturating_sub(self.now_ms());
        u64::try_from(remaining_ms)
            .ok()
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
    }

    /// This server's name, which origin-signs every request.
    #[must_use]
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Whether a request to `destination` can be sent at all.
    ///
    /// False when federation is off or `destination` is this server, so
    /// callers that queue work need not queue it.
    #[must_use]
    pub fn can_send_to(&self, destination: &str) -> bool {
        self.enabled && !destination.eq_ignore_ascii_case(&self.server_name)
    }

    /// Sends `call`, logging a failure once and updating the destination's health.
    ///
    /// `read` turns the answer into what the caller wants.
    async fn request<T>(
        &self,
        call: &Call<'_>,
        read: fn(HttpResponse) -> Result<T, FederationError>,
    ) -> Result<T, FederationError> {
        let outcome = self.attempt(call, read).await;
        self.settle(call, outcome.as_ref().err()).await;
        outcome
    }

    /// Logs the `failure` of `call`, if any, and updates the destination's health.
    async fn settle(&self, call: &Call<'_>, failure: Option<&FederationError>) {
        if let Some(err) = failure {
            warn!(
                destination = call.destination,
                path = call.path,
                kind = err.kind(),
                error = %err,
                "federation request failed"
            );
        }
        if failure.is_none_or(FederationError::is_live_answer) {
            self.note_success(call.destination).await;
        } else if failure.is_some_and(FederationError::is_destination_failure) {
            self.note_failure(call.destination).await;
        }
    }

    /// Resolves, signs and sends `call`, and reads the answer.
    async fn attempt<T>(
        &self,
        call: &Call<'_>,
        read: fn(HttpResponse) -> Result<T, FederationError>,
    ) -> Result<T, FederationError> {
        if !self.enabled {
            return Err(FederationError::Disabled);
        }
        if call.destination.eq_ignore_ascii_case(&self.server_name) {
            return Err(FederationError::OwnServer);
        }
        if !call.path.starts_with('/') {
            return Err(FederationError::InvalidRequest(
                "the path does not begin with /".to_owned(),
            ));
        }
        let target = self.resolver.resolve(call.destination).await?;
        let authorization = sign_request(
            &self.key,
            call.method.as_str(),
            call.path,
            call.destination,
            call.body,
        )
        .map_err(|err| FederationError::Signing(err.to_string()))?;
        let body = call
            .body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|err| FederationError::InvalidRequest(err.to_string()))?;
        let url = format!("{}{}", base_url(self.scheme, &target), call.path);
        let mut headers = vec![
            ("host", target.host_header.as_str()),
            ("authorization", authorization.as_str()),
            ("accept", call.accept),
        ];
        if body.is_some() {
            headers.push(("content-type", "application/json"));
        }
        let response = self
            .http
            .execute(RequestSpec {
                method: call.method.clone(),
                url: &url,
                headers: &headers,
                body,
                max_bytes: call.options.max_bytes,
                timeout: Some(call.options.timeout),
            })
            .await?;
        read(response)
    }

    /// Ends the back-off of `destination`.
    async fn note_success(&self, destination: &str) {
        if let Err(err) = matrix_destination::clear(&self.pool, destination).await {
            warn!(destination, error = %err, "clearing the health of a federation destination failed");
        }
    }

    /// Puts `destination` into back-off, or lengthens it once it has run out.
    async fn note_failure(&self, destination: &str) {
        let now = self.now_ms();
        let health = match matrix_destination::get(&self.pool, destination).await {
            Ok(health) => health,
            Err(err) => {
                warn!(destination, error = %err, "reading the health of a federation destination failed");
                return;
            }
        };
        if health.is_some_and(|row| row.is_backing_off(now)) {
            return;
        }
        let previous = health.map_or(0, |row| row.retry_interval_ms);
        let failure = Failure {
            at_ms: now,
            retry_interval_ms: next_interval(previous, random_jitter()),
        };
        if let Err(err) = matrix_destination::record_failure(&self.pool, destination, failure).await
        {
            warn!(destination, error = %err, "recording a federation destination failure failed");
        }
    }

    /// The current Unix time in milliseconds, by the client's clock.
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        self.epoch.now_ms(self.clock.as_ref())
    }
}

impl Epoch {
    /// The reading of `clock` now, paired with the wall time.
    fn at(clock: &dyn Clock) -> Self {
        Self {
            start: clock.now(),
            unix_ms: chrono::Utc::now().timestamp_millis(),
        }
    }

    /// The Unix time in milliseconds `clock` shows now.
    fn now_ms(&self, clock: &dyn Clock) -> i64 {
        let elapsed = clock.now().saturating_duration_since(self.start);
        let elapsed_ms = i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX);
        self.unix_ms.saturating_add(elapsed_ms)
    }
}

/// `scheme://host:port` of `target`, with an IPv6 literal bracketed.
fn base_url(scheme: &str, target: &Destination) -> String {
    let host = &target.host;
    if host.contains(':') {
        format!("{scheme}://[{host}]:{}", target.port)
    } else {
        format!("{scheme}://{host}:{}", target.port)
    }
}

/// The response of a success, or the error a failure status carries.
fn read_success(response: HttpResponse) -> Result<HttpResponse, FederationError> {
    if (200..300).contains(&response.status) {
        Ok(response)
    } else {
        Err(FederationError::from_response(
            response.status,
            &response.body,
        ))
    }
}

/// The JSON of a success, or the error a failure status carries.
fn read_json(response: HttpResponse) -> Result<Value, FederationError> {
    read_success(response)?
        .json::<Value>()
        .map_err(|err| FederationError::InvalidResponse(err.to_string()))
}

#[cfg(test)]
mod test_support {
    //! What other modules' tests need to hold a [`FederationClient`].

    use std::net::IpAddr;

    use futures::future::BoxFuture;

    use crate::matrix::federation::resolve::{Dns, SrvRecord};

    /// A DNS that knows no name.
    #[derive(Debug)]
    pub(super) struct NoDns;

    impl Dns for NoDns {
        fn srv<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, Vec<SrvRecord>> {
            Box::pin(async { Vec::new() })
        }

        fn ips<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
            Box::pin(async { Vec::new() })
        }
    }
}
