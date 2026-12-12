//! The remote reads one resolving search spends its lookup on: the
//! handle's round trip through [`lookup_handle`] behind [`fetch_handle`],
//! the URL arm's actor and status reads ([`fetch_actor_url`],
//! [`fetch_status_url`]) and their readers ([`web_url`],
//! [`local_permalink_id`]).
//!
//! Each remote read runs through [`run_detached`] under the request's
//! budget (the [`RESOLVE_BUDGET`] in production). A lookup that outlives the
//! budget is not cancelled: the request answers as if nothing had resolved,
//! and the lookup keeps running in its own task, so the mirror it stores is
//! there for the user's next search. The lookup therefore owns its inputs.
//!
//! Each lookup also runs behind its host's backoff (the `backoff` child
//! module). A lookup that ends with *no answer* (a connect error, a DNS or
//! TLS failure, a timeout or a 5xx) counts a failure against the host the
//! query names (the handle's domain, or the URL's host); after failure *n*
//! the host is backed off until `now + 60 s x 2^(n-1)`, with no ceiling. Any
//! answer below 500, a 404 for an unknown user included, is a sign of life
//! and clears it. While a host is backed off a search answers `None` at once
//! without contacting it, logs `host backed off until …` at `debug`, and
//! starts one background probe of the same lookup when none is running; the
//! probe is the user's manual retry, and its outcome updates the backoff.
//! The outcome is recorded by the lookup itself, so one the budget cut off
//! still counts when it ends.
//!
//! [`RESOLVE_BUDGET`]: super::RESOLVE_BUDGET

mod backoff;

use std::time::Duration;

use tracing::debug;
use url::Url;
use uuid::Uuid;

use crate::{
    config::Config,
    federation::{
        fetch_actor::{
            FetchError, get_or_fetch_by_acct, get_or_fetch_by_ap_id,
            get_or_fetch_by_fingered_ap_id, is_local_ap_id,
        },
        fetch_object::resolve_status,
        webfinger_client::resolve_acct_with_base,
    },
    jobs::connected_refresh,
    models::{
        status::{self, Status as StatusRow},
        user::User,
    },
    state::AppState,
    util::{id::parse_id, url::parse_http_url},
};

use self::backoff::{Guard, handle_host, is_no_answer, is_no_answer_federation};
use super::{STATUSES_SEGMENT, USERS_SEGMENT};

/// The handle lookup of a resolving search: [`get_or_fetch_by_acct`] —
/// `WebFinger`, then the actor dereference, then the vouch check — within
/// `budget`, every failure (and every clock that runs out) answering `None`
/// with a `debug` line, because the ticket's unresolved arm is an empty list,
/// not an error. A lookup the budget cuts off keeps running and stores the
/// account it finds.
///
/// The lookup is boxed for the same reason [`crate::jobs`] boxes its handler
/// futures: a federation dereference is kilobytes of state machine.
pub(super) async fn fetch_handle(
    state: &AppState,
    webfinger_base: Option<&str>,
    acct: &str,
    budget: Duration,
) -> Option<User> {
    let owned_state = state.clone();
    let base = webfinger_base.map(str::to_owned);
    let owned_acct = acct.to_owned();
    let lookup =
        Box::pin(async move { lookup_handle(&owned_state, base.as_deref(), &owned_acct).await });
    let guard = Guard::new(
        state,
        handle_host(acct).as_deref(),
        &format!("search lookup of {acct}"),
        budget,
    );
    match guard.run(is_no_answer, lookup).await {
        Some(Ok(found)) => Some(found),
        Some(Err(err)) => {
            debug!(%err, %acct, "a search could not resolve the handle");
            None
        }
        None => None,
    }
}

/// The one handle lookup behind [`fetch_handle`]. The production arm is
/// [`get_or_fetch_by_acct`] entire; the `Some(base)` arm runs the same
/// `WebFinger`-then-actor round trip against a mock peer at `base` and
/// skips only the vouch check `get_or_fetch_by_acct` closes it with — a mock
/// answering on loopback can never name the dotted domain of a handle
/// `WebFinger` accepts, so the check would reject every mock success. The
/// same seam [`crate::services::mentions::resolve_mentions_with_base`]
/// keeps, for the same reason.
async fn lookup_handle(
    state: &AppState,
    webfinger_base: Option<&str>,
    acct: &str,
) -> Result<User, FetchError> {
    match webfinger_base {
        None => get_or_fetch_by_acct(state, acct).await,
        Some(base) => {
            let ap_id = resolve_acct_with_base(&state.http_client, acct, Some(base))
                .await?
                .actor;
            get_or_fetch_by_fingered_ap_id(state, &ap_id).await
        }
    }
}

/// The actor reading of a URL query: [`get_or_fetch_by_ap_id`] within
/// `budget`. It answers a stored actor or a local one from the database — an
/// unknown id on this instance's own origin is refused without any network at
/// all — and mirrors a remote one it has never seen, even when `budget` runs
/// out first and the answer is `None`.
pub(super) async fn fetch_actor_url(state: &AppState, url: &Url, budget: Duration) -> Option<User> {
    let owned_state = state.clone();
    let owned_url = url.clone();
    let lookup =
        Box::pin(async move { get_or_fetch_by_ap_id(&owned_state, owned_url.as_str()).await });
    let guard = Guard::new(
        state,
        url.host_str(),
        &format!("search actor lookup of {url}"),
        budget,
    );
    match guard.run(is_no_answer, lookup).await {
        Some(Ok(found)) => Some(found),
        Some(Err(err)) => {
            debug!(%err, "a search read a URL as an actor id and found no account");
            None
        }
        None => None,
    }
}

/// The status reading of a URL query: this instance's own perma-link is a
/// database read, and [`resolve_status`] does the rest — it answers a stored
/// row (its `/objects/{uuid}` shape and its `/notice/{uuid}` alias alike)
/// and nothing at all for an unknown local id, so the only local form left
/// out is the perma-link the resolver stores no uri under. The remote
/// reading runs within `budget` and, like [`fetch_actor_url`], carries on in
/// the background when the budget runs out.
pub(super) async fn fetch_status_url(
    state: &AppState,
    url: &Url,
    budget: Duration,
) -> Option<StatusRow> {
    if let Some(id) = local_permalink_id(&state.config, url) {
        let found = status::get_by_id(&state.db, id).await.ok().flatten();
        debug!(
            %id,
            stored = found.is_some(),
            "a local status perma-link resolved from the database"
        );
        return found;
    }
    let owned_state = state.clone();
    let owned_url = url.clone();
    let lookup = Box::pin(async move { resolve_status(&owned_state, owned_url.as_str()).await });
    let guard = Guard::new(
        state,
        url.host_str(),
        &format!("search status lookup of {url}"),
        budget,
    );
    match guard.run(is_no_answer_federation, lookup).await {
        Some(Ok(found)) => {
            if let Some(row) = &found {
                keep_found(state, row.id).await;
                connected_refresh::enqueue_refresh_one(&state.db, row).await;
            }
            found
        }
        Some(Err(err)) => {
            debug!(%err, "a search read a URL as a status and found no post");
            None
        }
        None => None,
    }
}

/// Clears the discovery-only flag of the post a search looked up by URL.
///
/// A failed write is logged and swallowed: the search still answers the post.
async fn keep_found(state: &AppState, id: Uuid) {
    if let Err(err) = status::clear_discovery_only(&state.db, id).await {
        debug!(%err, status = %id, "the discovery flag clear failed");
    }
}

/// The query as a URL federation can act on: `http` or `https` only —
/// anything else (a word, a handle, an `ftp:` or `mailto:` address) names no
/// remote document, and is [`None`].
pub(super) fn web_url(query: &str) -> Option<Url> {
    parse_http_url(query)
}

/// The id a local status perma-link names: `{BASE_URL}/users/{nickname}/
/// statuses/{id}` on this instance's own origin, with `id` a stored-shaped
/// id ([`parse_id`]). The nickname segment is the client's slug and decides
/// nothing — the id is the row. Every other URL is [`None`], including a
/// local URL of another shape, which the resolver's own local arms settle.
fn local_permalink_id(config: &Config, url: &Url) -> Option<Uuid> {
    if !is_local_ap_id(config, url.as_str()) {
        return None;
    }
    let mut segments = url.path().trim_start_matches('/').split('/');
    if segments.next() != Some(USERS_SEGMENT) {
        return None;
    }
    if segments.next().is_none_or(str::is_empty) {
        return None;
    }
    if segments.next() != Some(STATUSES_SEGMENT) {
        return None;
    }
    let id = segments.next().filter(|id| !id.is_empty())?;
    if segments.next().is_some() {
        return None;
    }
    parse_id(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TEST_BASE_URL;

    /// A search answers even when the flag cannot be written.
    #[tokio::test]
    async fn a_failed_clear_is_swallowed() {
        let state = crate::test_support::broken_state().await;

        keep_found(&state, Uuid::now_v7()).await;
    }

    #[test]
    fn only_an_http_url_is_read_as_an_address() {
        for query in [
            "https://remote.example/users/zoe",
            "http://127.0.0.1:8080/a",
        ] {
            let url = web_url(query).expect("the address parses as a web URL");
            assert!(matches!(url.scheme(), "http" | "https"), "{query} is web");
        }
        for query in [
            "alice@remote.example",
            "@alice",
            "ftp://remote.example/pub",
            "mailto:alice@remote.example",
            "//remote.example/users/zoe",
            "",
        ] {
            assert!(web_url(query).is_none(), "`{query}` names no document");
        }
    }

    #[test]
    fn a_local_permalink_is_read_by_id_and_nothing_else() {
        let config = Config::for_tests();
        let id = Uuid::now_v7();
        for (path, want) in [
            (format!("/users/bob/statuses/{id}"), Some(id)),
            (format!("/users/bob/statuses/{}", id.simple()), Some(id)),
            (format!("/users/bob/statuses/{id}/replies"), None),
            ("/users/bob/statuses/nope".to_owned(), None),
            (format!("/users//statuses/{id}"), None),
            ("/users/bob/statuses".to_owned(), None),
            ("/users/bob".to_owned(), None),
            (format!("/notice/{id}"), None),
            (format!("/objects/{id}"), None),
        ] {
            let url = Url::parse(&format!("{TEST_BASE_URL}{path}")).expect("the fixture URL");
            assert_eq!(
                local_permalink_id(&config, &url),
                want,
                "`{path}` is no perma-link of ours"
            );
        }
        let elsewhere = Url::parse(&format!("http://127.0.0.1:9999/users/bob/statuses/{id}"))
            .expect("the foreign URL");
        assert_eq!(
            local_permalink_id(&config, &elsewhere),
            None,
            "another origin's perma-link is not ours to read from the database"
        );
    }
}
