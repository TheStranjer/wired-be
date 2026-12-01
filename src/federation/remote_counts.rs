//! A remote account's own follower, following and post counts.
//!
//! Mastodon and Pleroma show the numbers the account's home server reports:
//! the `totalItems` of the actor's `followers`, `following` and `outbox`
//! collections. [`refresh`] reads those three numbers and stores them in the
//! `remote_*_count` columns of `users`, apart from the counters that keep
//! meaning "what this instance has seen" (the anti-link-spam policy weighs
//! those, and `follows` keeps them in step). Only the top of each collection
//! is fetched; a collection is never paged.
//!
//! A count that cannot be read is stored as NULL rather than zero: the
//! collection is absent, the origin refuses it (401, 403, 404, 410), it names
//! no `totalItems`, or the one it names is not a non-negative integer that
//! fits an `i32`. A transport failure or a server error leaves every stored
//! count as it was and fails the refresh, so the job retries.
//!
//! [`refresh`] runs in two places. The `actors.refresh_counts` job
//! ([`KIND_REFRESH`], handled by [`handle`]) runs it in the background, one
//! queued job per account ([`unique_key`]). The single-account reads
//! `GET /api/v1/accounts/{id}` and `GET /api/v1/accounts/lookup` run it
//! inline through [`refreshed_for_read`] when the stored counts are older
//! than [`COUNTS_FRESH_FOR`], and wait at most [`INLINE_REFRESH_WAIT`] for it;
//! past that wait, or on an error, they answer with what is stored and queue
//! the job so the refresh finishes without them.
//!
//! Two more places queue the job. The daily `actors.refresh_counts_sweep`
//! job ([`KIND_SWEEP`], see [`sweep`]) queues it for every followed or
//! following remote account whose counts are stale, and
//! [`upsert_remote_user`](crate::federation::remote_actor::upsert_remote_user)
//! queues it ([`enqueue_refresh_on`]) when it stores an actor for the first time.
//!
//! A host marked unreachable (see [`crate::models::instance`]) is not asked.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::{debug, warn};
use url::Url;
use uuid::Uuid;

use crate::{
    error::{AppError, AppResult},
    federation::fetch_actor::{
        FetchError, Signer, containment::ensure_same_host, fetch_document, fetch_signer,
    },
    http_client::HttpError,
    jobs::{AttemptInfo, HandlerFuture, QUEUE_BACKGROUND, enqueue_keyed, parse_args, retry},
    models::{
        activitypub_actor, instance,
        job::NewJob,
        user::{self, RemoteCounts, User},
    },
    state::AppState,
    util::url::{http_host, parse_http_url, same_origin},
};

/// The [`JobRegistry`](crate::jobs::JobRegistry) key of the count refresh
/// job: args `{"user_id": "<uuid>"}`.
pub const KIND_REFRESH: &str = "actors.refresh_counts";

/// How long stored remote counts stay fresh for a single-account read.
///
/// 24 hours: an older count is refreshed before the read answers.
pub const COUNTS_FRESH_FOR: TimeDelta = TimeDelta::hours(24);

/// How long a single-account read waits for an inline refresh.
///
/// Three seconds: past that it answers with the stored counts and leaves
/// the refresh to the queue.
pub const INLINE_REFRESH_WAIT: Duration = Duration::from_secs(3);

/// Cap on one fetched collection document: 1 MiB. Only `totalItems` is read,
/// so anything larger is an attack or a mistake.
const MAX_COLLECTION_BYTES: usize = 1024 * 1024;

/// The job name in the discard and retry text of this job.
const JOB: &str = "remote counts refresh";

/// The `{user_id}` arguments of the refresh job.
#[derive(Debug, Deserialize)]
struct RefreshArgs {
    /// The remote account whose counts are read.
    user_id: Uuid,
}

/// The dedupe key of the refresh job of the account `user_id`.
///
/// At most one live job per account, however many requests ask for it.
#[must_use]
pub fn unique_key(user_id: Uuid) -> String {
    format!("refresh_counts:{user_id}")
}

/// Whether `user` is a remote account whose stored counts need a refresh at `now`.
///
/// That is: they are missing or older than [`COUNTS_FRESH_FOR`]. A local
/// account never needs one, and neither does a deactivated one, which no
/// refresh would read.
#[must_use]
pub fn needs_refresh(user: &User, now: DateTime<Utc>) -> bool {
    !user.local.get()
        && user.is_active.get()
        && user
            .remote_counts_fetched_at
            .is_none_or(|fetched| now - fetched > COUNTS_FRESH_FOR)
}

/// Reads the three counts of the remote account `user_id` from its own server and stores them.
///
/// A local or deactivated account, an account that is not stored, one with
/// no `ActivityPub` row, and one whose host is marked unreachable are left
/// alone: nothing is fetched and nothing is written. Otherwise each of the
/// actor's `followers`, `following` and `outbox` collections that is present
/// is fetched with the instance actor's HTTP signature (unless `SIGN_FETCHES`
/// is off) and its top-level `totalItems` read; the three counts and the read
/// time are then written in one statement. A count the origin does not give
/// is NULL, as the module docs say.
///
/// # Errors
///
/// [`AppError::BadGateway`] when a collection could not be reached or its
/// server answered with an error (nothing is written then),
/// [`AppError::Internal`] when the signing identity cannot be loaded, and
/// any database failure as [`AppError::Database`].
pub async fn refresh(state: &AppState, user_id: Uuid) -> AppResult<()> {
    let Some(user) = user::get_by_id(&state.db, user_id).await? else {
        return Ok(());
    };
    if user.local.get() || !user.is_active.get() || host_unreachable(state, &user).await? {
        return Ok(());
    }
    let Some(actor) = activitypub_actor::get(&state.db, user.id).await? else {
        return Ok(());
    };
    let Some(origin) = parse_http_url(&user.ap_id) else {
        return Ok(());
    };
    let signer = fetch_signer(state)
        .await
        .map_err(|err| AppError::Internal(format!("no fetch signer: {err}")))?;
    let reader = Reader {
        state,
        origin,
        signer,
    };
    let (followers, following, statuses) = tokio::try_join!(
        reader.total_items(actor.followers_url.as_deref()),
        reader.total_items(actor.following_url.as_deref()),
        reader.total_items(actor.outbox.as_deref()),
    )?;
    let counts = RemoteCounts {
        followers,
        following,
        statuses,
    };
    user::set_remote_counts(&state.db, user.id, counts).await?;
    debug!(actor = %user.ap_id, ?counts, "remote counts stored");
    Ok(())
}

/// Whether the host of `user`'s actor id is marked unreachable.
async fn host_unreachable(state: &AppState, user: &User) -> AppResult<bool> {
    let Some(host) = http_host(&user.ap_id) else {
        return Ok(false);
    };
    instance::is_host_unreachable(&state.db, &host, unreachable_grace(state)).await
}

/// How long a host stays marked before it counts as unreachable, from the configuration.
fn unreachable_grace(state: &AppState) -> TimeDelta {
    TimeDelta::try_seconds(i64::try_from(state.config.unreachable_grace_secs).unwrap_or(i64::MAX))
        .unwrap_or(TimeDelta::MAX)
}

/// What reading a collection needs: the state, the actor's origin and the signer.
///
/// A collection on another origin is not the actor's to speak for.
struct Reader<'a> {
    /// The shared state: its HTTP client does the fetch.
    state: &'a AppState,
    /// The actor id, parsed.
    origin: Url,
    /// The identity that signs each `GET`, `None` while `SIGN_FETCHES` is off.
    signer: Option<Signer>,
}

impl Reader<'_> {
    /// The `totalItems` of the collection at `collection`.
    ///
    /// `Ok(None)` for a collection that is absent, on another origin,
    /// refused, unreadable or without a usable `totalItems`.
    ///
    /// # Errors
    ///
    /// [`AppError::BadGateway`] for a transport failure or a server error.
    async fn total_items(&self, collection: Option<&str>) -> AppResult<Option<i32>> {
        let Some(url) = collection else {
            return Ok(None);
        };
        if !parse_http_url(url).is_some_and(|target| same_origin(&self.origin, &target)) {
            debug!(%url, actor = %self.origin, "a collection on another origin is not read");
            return Ok(None);
        }
        let fetched = fetch_document(
            &self.state.http_client,
            url,
            self.signer.as_ref(),
            MAX_COLLECTION_BYTES,
        )
        .await
        .and_then(|(document, served)| ensure_same_host(url, &served).map(|()| document));
        match fetched {
            Ok(document) => Ok(count_of(&document)),
            Err(err) => unanswered(&err, url),
        }
    }
}

/// The count a collection document states: its top-level `totalItems`.
///
/// `None` unless that is a non-negative integer that fits an `i32`.
fn count_of(document: &Value) -> Option<i32> {
    document
        .get("totalItems")
        .and_then(Value::as_u64)
        .and_then(|total| i32::try_from(total).ok())
}

/// What a failed collection `GET` of `url` means for its count.
///
/// `Ok(None)` when the origin will not or cannot give one, an error when it
/// might yet.
fn unanswered(err: &FetchError, url: &str) -> AppResult<Option<i32>> {
    let transient = match err {
        FetchError::Gone
        | FetchError::NotFound
        | FetchError::Invalid(_)
        | FetchError::AcctMismatch
        | FetchError::Webfinger(_) => false,
        FetchError::Http(http) => match http {
            HttpError::InvalidUrl
            | HttpError::TooLarge
            | HttpError::Blocked(_)
            | HttpError::Status(401 | 403 | 404 | 410) => false,
            HttpError::Timeout | HttpError::Connect(_) | HttpError::Status(_) => true,
        },
    };
    if transient {
        return Err(AppError::BadGateway(format!(
            "could not read the collection `{url}`: {err}"
        )));
    }
    debug!(%url, %err, "a collection that gives no count");
    Ok(None)
}

/// Queues the count refresh of the account `user_id` on [`QUEUE_BACKGROUND`].
///
/// The [`KIND_REFRESH`] job is keyed [`unique_key`], so a burst of requests
/// queues it once.
///
/// A failed enqueue is logged, not returned: the count is a rendering
/// nicety, not something the request depends on.
pub async fn enqueue_refresh(state: &AppState, user_id: Uuid) {
    enqueue_refresh_on(&state.db, user_id).await;
}

/// [`enqueue_refresh`] for a caller that holds a pool and no [`AppState`].
///
/// Federation code that stores an actor, and the daily sweep, queue the
/// refresh this way.
pub async fn enqueue_refresh_on(pool: &PgPool, user_id: Uuid) {
    let key = unique_key(user_id);
    let request = NewJob {
        queue: QUEUE_BACKGROUND,
        kind: KIND_REFRESH,
        args: json!({ "user_id": user_id }),
        run_at: None,
        max_attempts: None,
        unique_key: Some(&key),
    };
    drop(enqueue_keyed(pool, request, "remote counts refresh").await);
}

/// The account `found` as a single-account read should render it.
///
/// Its remote counts are brought up to date when they are stale.
///
/// A fresh, local or deactivated account is returned as it is. A stale
/// remote one is refreshed inline, waiting at most [`INLINE_REFRESH_WAIT`],
/// and reloaded. When the refresh runs out of time or fails, `found` comes
/// back with what it stores and a [`KIND_REFRESH`] job is queued so the
/// refresh finishes in the background.
pub async fn refreshed_for_read(state: &AppState, found: User) -> User {
    if !needs_refresh(&found, Utc::now()) {
        return found;
    }
    match tokio::time::timeout(INLINE_REFRESH_WAIT, refresh(state, found.id)).await {
        Ok(Ok(())) => match user::get_by_id(&state.db, found.id).await {
            Ok(Some(reloaded)) => reloaded,
            Ok(None) => found,
            Err(err) => {
                warn!(%err, user = %found.id, "could not reload an account after its counts refresh");
                found
            }
        },
        Ok(Err(err)) => {
            warn!(%err, actor = %found.ap_id, "remote counts refresh failed; queueing it");
            enqueue_refresh(state, found.id).await;
            found
        }
        Err(_elapsed) => {
            debug!(actor = %found.ap_id, "remote counts refresh took too long; queueing it");
            enqueue_refresh(state, found.id).await;
            found
        }
    }
}

/// The [`HandlerFn`](crate::jobs::HandlerFn) bound to [`KIND_REFRESH`].
///
/// Runs [`refresh`] for the account the arguments name. A failed refresh is
/// retried under the queue's usual policy; one for an account that is gone,
/// local or deactivated completes at once.
///
/// # Errors
///
/// [`JobError::Discard`](crate::jobs::JobError::Discard) for arguments that
/// name no user id; [`JobError::Retry`](crate::jobs::JobError::Retry) when
/// the refresh fails.
pub fn handle(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        let user_id = parse_args::<RefreshArgs>(&args, JOB)?.user_id;
        refresh(&state, user_id)
            .await
            .map_err(|err| retry(JOB, &err))
    })
}

mod daily;

pub use daily::{KIND_SWEEP, handle_sweep, sweep};

#[cfg(test)]
mod tests;
