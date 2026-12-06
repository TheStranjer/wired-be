//! The backoff the search lookups of [`super`] keep against hosts that do
//! not answer.
//!
//! A lookup that ends with *no answer* ([`is_no_answer`]: a connect error, a
//! DNS or TLS failure, a timeout or a 5xx) counts a failure against its host
//! ([`record_lookup_failure`]); one that ends any other way, an answer below
//! 500 (a 404 for an unknown user included) being a sign of life, clears the
//! host's backoff ([`record_lookup_success`]). The outcome is recorded by the
//! lookup itself, so a lookup that outlives its budget and finishes in the
//! background still counts.
//!
//! While a host is backed off, [`Guard::run`] answers `None` at once without
//! touching the network, and starts one background probe of the same lookup
//! when none is running ([`claim_lookup_probe`]). The probe is the user's
//! manual retry: its outcome updates the backoff like any other lookup's.

use std::{fmt::Display, future::Future, time::Duration};

use chrono::Utc;
use tracing::{debug, warn};

use crate::{
    federation::{
        dispatch::FederationError,
        fetch_actor::FetchError,
        webfinger_client::{WebfingerError, split_acct},
    },
    http_client::HttpError,
    models::instance::{
        claim_lookup_probe, lookup_backed_off_until, record_lookup_failure, record_lookup_success,
    },
    state::AppState,
    util::budget::run_detached,
};

/// How [`HttpError::Connect`] renders in an error message that only carries
/// text.
const CONNECT_MARKER: &str = "HTTP request failed:";

/// How [`HttpError::Status`] renders in an error message that only carries
/// text; the status code follows.
const STATUS_MARKER: &str = "HTTP peer answered ";

/// Whether `err` means the peer never answered: a timeout, a transport
/// failure or a 5xx.
///
/// Every other transport outcome is no verdict on the host: a local refusal
/// ([`HttpError::Blocked`], [`HttpError::InvalidUrl`]) never reached it, and
/// an oversized body was an answer.
const fn http_is_no_answer(err: &HttpError) -> bool {
    match err {
        HttpError::Timeout | HttpError::Connect(_) => true,
        HttpError::Status(code) => *code >= 500,
        HttpError::InvalidUrl | HttpError::TooLarge | HttpError::Blocked(_) => false,
    }
}

/// Whether a failed actor or handle lookup got no answer from the host.
///
/// Only [`FetchError::Http`] and the `WebFinger` step's own transport
/// failure can be one; a 404, a 410, a document that does not parse and an
/// actor that does not name the account were all answers.
pub(super) const fn is_no_answer(err: &FetchError) -> bool {
    match err {
        FetchError::Http(http) | FetchError::Webfinger(WebfingerError::Http(http)) => {
            http_is_no_answer(http)
        }
        FetchError::Gone
        | FetchError::NotFound
        | FetchError::Invalid(_)
        | FetchError::AcctMismatch
        | FetchError::Webfinger(
            WebfingerError::InvalidAcct
            | WebfingerError::NoActorLink
            | WebfingerError::DomainMismatch
            | WebfingerError::Malformed,
        ) => false,
    }
}

/// Whether a failed status lookup got no answer from the host.
///
/// The resolver folds its transport failures into
/// [`FederationError::Transient`] text, so this reads the rendering of
/// [`HttpError`] back; a [`FederationError::Permanent`] is a refusal of an
/// answer the host gave.
pub(super) fn is_no_answer_federation(err: &FederationError) -> bool {
    match err {
        FederationError::Transient(detail) => detail_is_no_answer(detail),
        FederationError::Permanent(_) => false,
    }
}

/// [`is_no_answer_federation`] on the error text alone.
fn detail_is_no_answer(detail: &str) -> bool {
    if detail.contains(&HttpError::Timeout.to_string()) || detail.contains(CONNECT_MARKER) {
        return true;
    }
    detail.split_once(STATUS_MARKER).is_some_and(|(_, rest)| {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u16>().is_ok_and(|code| code >= 500)
    })
}

/// The host of `acct`'s domain, without a port: the spelling the `instances`
/// rows hold. `None` for a handle that is no handle.
pub(super) fn handle_host(acct: &str) -> Option<String> {
    let (_, domain) = split_acct(acct)?;
    let host = domain
        .rsplit_once(':')
        .map_or(domain.as_str(), |(host, _)| host);
    Some(host.to_owned())
}

/// Runs `lookup` and records what it told about `host`.
///
/// A [`Result`] that is an error `classify` calls no answer counts a
/// failure; anything else, an `Ok` included, is a sign of life. A database
/// failure while recording is logged and never changes the lookup's outcome.
async fn recorded<T, E, F>(
    state: AppState,
    host: String,
    classify: fn(&E) -> bool,
    lookup: F,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    let outcome = lookup.await;
    let failed = outcome.as_ref().err().is_some_and(classify);
    let written = if failed {
        record_lookup_failure(&state.db, &host, Utc::now()).await
    } else {
        record_lookup_success(&state.db, &host).await
    };
    if let Err(err) = written {
        warn!(%err, %host, failed, "could not record a lookup outcome");
    }
    outcome
}

/// One search lookup against one host, behind the host's backoff.
#[derive(Debug)]
pub(super) struct Guard<'a> {
    /// The state the lookup and its bookkeeping run on.
    state: &'a AppState,
    /// The host the lookup talks to; `None` runs it unguarded.
    host: Option<String>,
    /// What the lookup is, for the logs.
    what: String,
    /// How long a caller waits for the lookup.
    budget: Duration,
}

impl<'a> Guard<'a> {
    /// A guard for the lookup `what` against `host`, waited on for `budget`.
    pub(super) fn new(
        state: &'a AppState,
        host: Option<&str>,
        what: &str,
        budget: Duration,
    ) -> Self {
        Self {
            state,
            host: host.map(str::to_ascii_lowercase),
            what: what.to_owned(),
            budget,
        }
    }

    /// Runs `lookup` within the budget, or answers `None` at once when the
    /// host is backed off.
    ///
    /// A backed-off host is not contacted for the caller: a probe of the same
    /// lookup is started in the background unless one is already running,
    /// and its outcome (like that of any lookup `run` starts, whether or not
    /// the budget outlives it) updates the backoff. A lookup with no host is
    /// not guarded. A database that cannot answer the backoff question
    /// reads as not backed off.
    pub(super) async fn run<T, E, F>(
        self,
        classify: fn(&E) -> bool,
        lookup: F,
    ) -> Option<Result<T, E>>
    where
        T: Send + 'static,
        E: Display + Send + 'static,
        F: Future<Output = Result<T, E>> + Send + 'static,
    {
        let Some(host) = self.host else {
            return run_detached(&self.what, self.budget, lookup).await;
        };
        let now = Utc::now();
        let backed_off = lookup_backed_off_until(&self.state.db, &host, now)
            .await
            .unwrap_or_else(|err| {
                warn!(%err, %host, "could not read a host's lookup backoff");
                None
            });
        let owned = self.state.clone();
        let Some(until) = backed_off else {
            let lookup = recorded(owned, host, classify, lookup);
            return run_detached(&self.what, self.budget, lookup).await;
        };
        debug!(%host, %until, "host backed off until {until}");
        let claimed = claim_lookup_probe(&self.state.db, &host, now)
            .await
            .unwrap_or_else(|err| {
                warn!(%err, %host, "could not claim a lookup probe");
                false
            });
        if claimed {
            let what = format!("{} (probe)", self.what);
            let probe = recorded(owned, host.clone(), classify, lookup);
            let started = run_detached(&what, Duration::ZERO, probe).await;
            debug!(%host, finished = started.is_some(), "a probe of a backed-off host started");
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{Router, extract::State, http::StatusCode};
    use chrono::{DateTime, Duration as Span};
    use sqlx::PgPool;
    use tokio::task::JoinHandle;
    use url::Url;

    use super::*;
    use crate::{
        api::search::{
            fetch::{fetch_actor_url, fetch_handle, fetch_status_url, lookup_handle},
            test_support::{hits, mock_peer, slow_mock_peer, test_state},
        },
        test_server::refused,
    };

    /// The budget a test waits for a lookup: far longer than any local one.
    const BUDGET: Duration = Duration::from_secs(30);
    /// The handle every handle test looks up; the mock answers for any
    /// domain, so its host is the one the backoff is keyed by.
    const ACCT: &str = "alice@mock.example";
    /// The host of [`ACCT`].
    const HOST: &str = "mock.example";

    /// `(failures, retry_at, probing_since)` of `host`.
    async fn ledger(
        pool: &PgPool,
        host: &str,
    ) -> (i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        sqlx::query_as::<_, (i32, Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
            "SELECT lookup_failures, lookup_retry_at, lookup_probing_since \
             FROM instances WHERE host = $1",
        )
        .bind(host)
        .fetch_one(pool)
        .await
        .expect("the host has a row")
    }

    /// Backs `host` off now: one failure, retry in a minute.
    async fn back_off(pool: &PgPool, host: &str) {
        record_lookup_failure(pool, host, Utc::now())
            .await
            .expect("the failure records");
    }

    /// A peer whose every answer is `status`, with the number of requests it
    /// has seen.
    async fn status_peer(status: StatusCode) -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
        let listener = crate::test_server::bind().await;
        let base = crate::test_server::origin(&listener);
        let seen = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .fallback(move |State(counter): State<Arc<AtomicUsize>>| async move {
                let _before = counter.fetch_add(1, Ordering::SeqCst);
                status
            })
            .with_state(Arc::clone(&seen));
        let server = crate::test_server::spawn(listener, app);
        (base, seen, server)
    }

    #[test]
    fn only_a_missing_answer_is_no_answer() {
        for (err, want) in [
            (FetchError::Http(HttpError::Timeout), true),
            (
                FetchError::Http(HttpError::Connect("refused".to_owned())),
                true,
            ),
            (FetchError::Http(HttpError::Status(500)), true),
            (FetchError::Http(HttpError::Status(503)), true),
            (FetchError::Http(HttpError::Status(499)), false),
            (FetchError::Http(HttpError::Status(404)), false),
            (FetchError::Http(HttpError::TooLarge), false),
            (FetchError::Http(HttpError::InvalidUrl), false),
            (
                FetchError::Http(HttpError::Blocked("private".to_owned())),
                false,
            ),
            (FetchError::Gone, false),
            (FetchError::NotFound, false),
            (FetchError::Invalid("bad".to_owned()), false),
            (FetchError::AcctMismatch, false),
            (
                FetchError::Webfinger(WebfingerError::Http(HttpError::Timeout)),
                true,
            ),
            (
                FetchError::Webfinger(WebfingerError::Http(HttpError::Connect("tls".to_owned()))),
                true,
            ),
            (
                FetchError::Webfinger(WebfingerError::Http(HttpError::Status(502))),
                true,
            ),
            (
                FetchError::Webfinger(WebfingerError::Http(HttpError::Status(404))),
                false,
            ),
            (FetchError::Webfinger(WebfingerError::InvalidAcct), false),
            (FetchError::Webfinger(WebfingerError::NoActorLink), false),
            (FetchError::Webfinger(WebfingerError::DomainMismatch), false),
            (FetchError::Webfinger(WebfingerError::Malformed), false),
        ] {
            assert_eq!(is_no_answer(&err), want, "{err}");
        }
    }

    #[test]
    fn a_status_lookup_is_no_answer_by_the_text_of_its_transport_error() {
        for (err, want) in [
            (
                FederationError::transient("object fetch failed", &HttpError::Timeout),
                true,
            ),
            (
                FederationError::Transient(format!(
                    "actor fetch failed: {}",
                    HttpError::Connect("dns".to_owned())
                )),
                true,
            ),
            (
                FederationError::Transient(format!("x: {}", HttpError::Status(500))),
                true,
            ),
            (
                FederationError::Transient(format!("x: {}", HttpError::Status(503))),
                true,
            ),
            (
                FederationError::Transient(format!("x: {}", HttpError::Status(403))),
                false,
            ),
            (
                FederationError::Transient(format!("x: {}", HttpError::Status(404))),
                false,
            ),
            (
                FederationError::Transient(format!("x: {}", HttpError::TooLarge)),
                false,
            ),
            (
                FederationError::Transient(format!("x: {}", HttpError::Blocked("lo".to_owned()))),
                false,
            ),
            (
                FederationError::Transient("the status uri read failed: pool".to_owned()),
                false,
            ),
            (
                FederationError::Permanent(HttpError::Timeout.to_string()),
                false,
            ),
            (
                FederationError::Permanent("attributedTo host differs".to_owned()),
                false,
            ),
        ] {
            assert_eq!(is_no_answer_federation(&err), want, "{err}");
        }
    }

    #[test]
    fn a_handle_names_its_host_without_the_port() {
        for (acct, want) in [
            ("alice@remote.example", Some("remote.example")),
            ("@alice@Remote.Example", Some("remote.example")),
            ("acct:alice@remote.example:8080", Some("remote.example")),
            ("alice@127.0.0.1:4000", Some("127.0.0.1")),
            ("alice", None),
            ("", None),
        ] {
            assert_eq!(handle_host(acct).as_deref(), want, "`{acct}`");
        }
    }

    #[tokio::test]
    async fn a_dead_host_is_backed_off_after_its_first_failed_lookup() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = test_state(&pool);
        let dead = refused();

        let found = fetch_handle(&state, Some(&dead.origin()), ACCT, BUDGET).await;
        assert!(found.is_none(), "nothing answered");
        let (failures, retry, probing) = ledger(&pool, HOST).await;
        assert_eq!(failures, 1, "the refused connection counted");
        assert!(
            retry.is_some_and(|at| at > Utc::now()),
            "the host is backed off"
        );
        assert!(probing.is_none(), "and no probe runs");
    }

    #[tokio::test]
    async fn a_backed_off_host_answers_at_once_without_contacting_the_peer() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = test_state(&pool);
        let (mock, server) = mock_peer().await;
        back_off(&pool, HOST).await;
        assert!(
            claim_lookup_probe(&pool, HOST, Utc::now()).await.unwrap(),
            "a probe is already running"
        );
        let held = ledger(&pool, HOST).await.2;
        assert!(held.is_some(), "the claim is stamped");

        let found = fetch_handle(&state, Some(&mock.base), ACCT, BUDGET).await;
        assert!(found.is_none(), "the backed-off host resolves nothing");
        assert_eq!(hits(&mock.webfinger_hits), 0, "WebFinger was not asked");
        assert_eq!(hits(&mock.actor_hits), 0, "the actor was not asked");
        assert_eq!(
            ledger(&pool, HOST).await.2,
            held,
            "the running probe's claim was left alone"
        );
        server.abort();
    }

    #[tokio::test]
    async fn two_quick_searches_claim_one_probe() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = test_state(&pool);
        let (mock, server) = slow_mock_peer(Duration::from_secs(60)).await;
        back_off(&pool, HOST).await;
        assert!(ledger(&pool, HOST).await.2.is_none(), "no probe yet");

        let first = fetch_handle(&state, Some(&mock.base), ACCT, BUDGET).await;
        assert!(first.is_none(), "the first search answers at once");
        let claimed = ledger(&pool, HOST).await.2;
        assert!(claimed.is_some(), "the first search started the probe");

        let second = fetch_handle(&state, Some(&mock.base), ACCT, BUDGET).await;
        assert!(second.is_none(), "so does the second");
        assert_eq!(
            ledger(&pool, HOST).await.2,
            claimed,
            "the second search claimed nothing: the one probe is still the first's"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_url_lookup_of_a_backed_off_host_answers_at_once() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = test_state(&pool);
        let (mock, server) = mock_peer().await;
        let url = Url::parse(&format!("{}/users/alice", mock.base)).expect("the mock URL");
        let host = url.host_str().expect("a host").to_owned();
        back_off(&pool, &host).await;
        assert!(
            claim_lookup_probe(&pool, &host, Utc::now()).await.unwrap(),
            "a probe is already running"
        );

        assert!(
            fetch_actor_url(&state, &url, BUDGET).await.is_none(),
            "no actor read from a backed-off host"
        );
        assert!(
            fetch_status_url(&state, &url, BUDGET).await.is_none(),
            "no status read from a backed-off host"
        );
        assert_eq!(hits(&mock.actor_hits), 0, "the peer was never contacted");
        server.abort();
    }

    #[tokio::test]
    async fn a_probe_that_gets_an_answer_clears_the_backoff() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = test_state(&pool);
        let (mock, server) = mock_peer().await;
        back_off(&pool, HOST).await;
        assert!(
            claim_lookup_probe(&pool, HOST, Utc::now()).await.unwrap(),
            "a probe is running"
        );

        let lookup = lookup_handle(&state, Some(&mock.base), ACCT);
        let probe = Box::pin(recorded(
            state.clone(),
            HOST.to_owned(),
            is_no_answer,
            lookup,
        ))
        .await;
        assert!(probe.is_ok(), "the mock answered: {probe:?}");
        assert_eq!(ledger(&pool, HOST).await, (0, None, None), "all clear");
        assert!(
            lookup_backed_off_until(&pool, HOST, Utc::now())
                .await
                .unwrap()
                .is_none(),
            "no longer backed off"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_probe_that_times_out_deepens_the_backoff() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = test_state(&pool);
        back_off(&pool, HOST).await;
        assert!(
            claim_lookup_probe(&pool, HOST, Utc::now()).await.unwrap(),
            "a probe is running"
        );

        let lookup = async { Err::<(), _>(FetchError::Http(HttpError::Timeout)) };
        let probe = Box::pin(recorded(
            state.clone(),
            HOST.to_owned(),
            is_no_answer,
            lookup,
        ))
        .await;
        assert!(probe.is_err(), "the probe failed");
        let (failures, retry, probing) = ledger(&pool, HOST).await;
        assert_eq!(failures, 2, "the second failure counted");
        assert!(
            retry.is_some_and(|at| at > Utc::now() + Span::seconds(100)),
            "the wait doubled to two minutes"
        );
        assert!(probing.is_none(), "and the probe's claim was released");
    }

    #[tokio::test]
    async fn a_404_is_a_sign_of_life_and_a_503_is_not() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = test_state(&pool);

        let (gone_base, gone_seen, gone_server) = status_peer(StatusCode::NOT_FOUND).await;
        back_off(&pool, HOST).await;
        assert!(
            claim_lookup_probe(&pool, HOST, Utc::now()).await.unwrap(),
            "a probe is running, so the search starts none"
        );
        let missing = fetch_handle(&state, Some(&gone_base), ACCT, BUDGET).await;
        assert!(missing.is_none(), "a backed-off host resolves nothing");
        assert_eq!(
            gone_seen.load(Ordering::SeqCst),
            0,
            "the backed-off host was not asked"
        );
        let lookup = lookup_handle(&state, Some(&gone_base), ACCT);
        let probe = Box::pin(recorded(
            state.clone(),
            HOST.to_owned(),
            is_no_answer,
            lookup,
        ))
        .await;
        assert!(probe.is_err(), "the 404 is still a failed lookup");
        assert!(
            gone_seen.load(Ordering::SeqCst) > 0,
            "the probe asked the peer"
        );
        assert_eq!(
            ledger(&pool, HOST).await,
            (0, None, None),
            "but a 404 is an answer, so the backoff is gone"
        );
        gone_server.abort();

        let (sick_base, sick_seen, sick_server) =
            status_peer(StatusCode::SERVICE_UNAVAILABLE).await;
        let sick = fetch_handle(&state, Some(&sick_base), ACCT, BUDGET).await;
        assert!(sick.is_none(), "a 503 resolves nothing");
        assert!(
            sick_seen.load(Ordering::SeqCst) > 0,
            "the healthy host was asked"
        );
        assert_eq!(
            ledger(&pool, HOST).await.0,
            1,
            "and the 503 counted as a failure"
        );
        sick_server.abort();
    }

    #[tokio::test]
    async fn a_lookup_with_no_host_is_not_guarded() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let state = test_state(&pool);

        let guard = Guard::new(&state, None, "an unguarded lookup", BUDGET);
        let answered = guard
            .run(is_no_answer, async {
                Err::<u8, _>(FetchError::Http(HttpError::Timeout))
            })
            .await;
        assert!(
            matches!(answered, Some(Err(FetchError::Http(HttpError::Timeout)))),
            "the lookup ran and its error came back"
        );
        let rows = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM instances")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "nothing was recorded");
    }

    #[test]
    fn the_text_markers_match_the_transport_error_rendering() {
        assert!(
            HttpError::Connect(String::new())
                .to_string()
                .starts_with(CONNECT_MARKER),
            "the connect marker"
        );
        assert!(
            HttpError::Status(500)
                .to_string()
                .starts_with(STATUS_MARKER),
            "the status marker"
        );
    }
}
