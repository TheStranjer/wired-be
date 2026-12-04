//! Sends queued PDUs and EDUs to other homeservers, as transactions.
//!
//! [`Sender::queue_pdu`] and [`Sender::queue_edu`] put rows in
//! `matrix_federation_outbox` and make sure a [`KIND_SEND`] job exists for
//! each destination: one live job per destination, so the destination's
//! transactions are sent one after another. [`handle_send`] runs the job. It
//! takes a permit of `MatrixState::federation_permits` (so at most
//! `MATRIX_FEDERATION_CONCURRENCY` destinations are being sent to at once,
//! across the process) and then, while rows remain:
//!
//! 1. stops if the destination is backing off (see the
//!    [client](super::client)), and has the job run again when the window
//!    ends;
//! 2. drops the EDUs older than [`EDU_MAX_AGE_MS`]: typing and presence go
//!    stale;
//! 3. takes the oldest [`MAX_PDUS`] PDUs and [`MAX_EDUS`] EDUs and sends them
//!    as `PUT /_matrix/federation/v1/send/{txnId}`, the transaction ID being
//!    `<ms>-<random>`;
//! 4. on an answer, deletes the rows it carried. A PDU the destination
//!    refused is logged (`destination`, `event_id`, `error`) and not retried;
//! 5. on a failure, leaves the rows. The client's back-off decides when the
//!    job runs next; a failure that is not the destination's fault (a `4xx`
//!    answer) is retried by the job queue's own back-off.
//!
//! The send of step 3 tries again within the job when the destination is
//! down or unreachable (a refused connection, a timeout, a `5xx`), pausing
//! [`SEND_RETRY_DELAYS`](super::client::backoff::SEND_RETRY_DELAYS) between
//! attempts, and only the last failure puts the destination into back-off. A
//! destination that restarts for seconds is therefore sent to again as soon
//! as it is up. The queued EDUs wait through all this, and expire after
//! [`EDU_MAX_AGE_MS`].
//!
//! Shutdown cuts those pauses short: the job worker waits for the jobs in
//! flight before the process exits, so a send waiting to try again would
//! hold the process for up to a minute and then back the destination off,
//! and the restarted server would honour that back-off. Instead, when the
//! client's shutdown signal fires (see
//! [`FederationClient::with_shutdown`]), the send stops between attempts
//! with [`Outcome::Interrupted`]: the rows stay, the destination's health is
//! not touched, and the job is due again at once, so [`resume_pending`]
//! sends to it as soon as the server is back. An attempt already under way
//! is let finish.
//!
//! A destination that backs off is also woken early: [`Sender::destination_is_up`]
//! ends its back-off and makes its job due when it sends this server an
//! authenticated request, and [`resume_pending`] schedules the destinations
//! that still hold rows when the server starts (see `wake`).
//!
//! A transaction whose answer is lost is sent again under a new ID: PDUs are
//! idempotent, and EDUs are ephemeral.
//!
//! A destination that has been failing for over an hour, or holds over 500
//! queued PDUs, is switched to catch-up mode ([`Sender::catch_up_if_behind`]): its PDU rows
//! are dropped, and once it answers again it is sent only the latest events
//! of each shared room, leaving it to fetch the gaps.
//!
//! Reference: Synapse `federation/sender/per_destination_queue.py` and
//! `transaction_manager.py`.

mod catch_up;
mod transaction;
mod wake;

pub use self::wake::{note_origin_is_up, resume_pending};

#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use rand::{RngCore as _, rngs::OsRng};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tracing::debug;

use super::client::{FederationClient, FederationError};
use crate::{
    error::{AppError, AppResult},
    jobs::{AttemptInfo, HandlerFuture, JobError, QUEUE_MATRIX_FEDERATION_OUT, parse_args, retry},
    models::{
        job::{NewJob, enqueue},
        matrix_destination, matrix_destination_room, matrix_federation_outbox as outbox,
    },
    state::AppState,
};

/// The job kind that sends a destination's queue, handled by [`handle_send`].
pub const KIND_SEND: &str = "matrix.federation_send";

/// The most PDUs one transaction carries.
pub const MAX_PDUS: i64 = 50;
/// The most EDUs one transaction carries.
pub const MAX_EDUS: i64 = 100;
/// How old a queued EDU may grow before it is dropped unsent: one hour.
pub const EDU_MAX_AGE_MS: i64 = 60 * 60 * 1000;
/// How long a destination may have been failing before it is switched to catch-up mode: one hour.
pub const CATCH_UP_AFTER_MS: i64 = 60 * 60 * 1000;
/// How many queued PDUs a destination may hold before it is switched to catch-up mode.
pub const CATCH_UP_QUEUE_LIMIT: i64 = 500;

/// The attempts of a send job.
///
/// Every attempt that finds the destination still down counts, and a
/// destination can be down for days at one attempt per back-off window, so
/// the budget is large. A job that spends it is discarded; the next thing
/// queued for the destination starts a new one.
const MAX_ATTEMPTS: i32 = 100;

/// The path of the transaction endpoint, up to the transaction ID.
const SEND_PATH: &str = "/_matrix/federation/v1/send/";

/// The arguments of a [`KIND_SEND`] job.
#[derive(Debug, Deserialize)]
struct SendArgs {
    /// The server name whose queue to send.
    destination: String,
}

/// How a run of the sender ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing is left to send.
    Drained,
    /// The destination is backing off; this long remains of the window.
    Backoff(Duration),
    /// A transaction failed and its rows were kept.
    Failed {
        /// How long the destination is left alone, if it is.
        retry_in: Option<Duration>,
        /// What went wrong.
        error: FederationError,
    },
    /// The destination can never be sent to; the failure.
    Refused(FederationError),
    /// Shutdown began while a transaction waited to be tried again.
    ///
    /// The rows are kept and the destination is not backed off for it, so
    /// the job is due again at once and the next process sends at startup.
    Interrupted,
}

impl Outcome {
    /// What the job queue should do after this outcome of sending to `destination`.
    ///
    /// # Errors
    ///
    /// [`JobError::RetryAfter`] when the destination's back-off says when to
    /// come back, [`JobError::Retry`] for a failure without one and
    /// [`JobError::Discard`] for a destination that is refused. An
    /// [`Interrupted`](Self::Interrupted) run is a [`JobError::RetryAfter`]
    /// of zero: the job is due at once. Like every retry it uses up one of
    /// the job's attempts; a job discarded at its budget is replaced at the
    /// next start, since [`Sender::resume`] schedules every destination that
    /// still holds rows.
    pub fn into_job_result(self, destination: &str) -> Result<(), JobError> {
        match self {
            Self::Drained => Ok(()),
            Self::Interrupted => Err(JobError::RetryAfter(
                Duration::ZERO,
                format!("sending to {destination} was interrupted by shutdown"),
            )),
            Self::Backoff(wait) => Err(JobError::RetryAfter(
                wait,
                format!("{destination} is backing off"),
            )),
            Self::Failed {
                retry_in: Some(wait),
                error,
            } => Err(JobError::RetryAfter(
                wait,
                format!("sending to {destination} failed: {error}"),
            )),
            Self::Failed {
                retry_in: None,
                error,
            } => Err(JobError::Retry(format!(
                "sending to {destination} failed: {error}"
            ))),
            Self::Refused(error) => Err(JobError::Discard(format!(
                "{destination} cannot be sent to: {error}"
            ))),
        }
    }
}

/// What queues and sends the outbound federation traffic.
#[derive(Clone, Copy, Debug)]
pub struct Sender<'a> {
    /// Where the queue and the jobs live.
    pool: &'a PgPool,
    /// Sends the transactions, and knows which destinations are backing off.
    client: &'a FederationClient,
    /// One permit per destination sent to at once.
    permits: &'a Semaphore,
}

impl<'a> Sender<'a> {
    /// A sender over `pool` and `client`, sending to at most `permits` destinations at once.
    #[must_use]
    pub const fn new(
        pool: &'a PgPool,
        client: &'a FederationClient,
        permits: &'a Semaphore,
    ) -> Self {
        Self {
            pool,
            client,
            permits,
        }
    }

    /// The sender of `state`'s Matrix components.
    ///
    /// # Errors
    ///
    /// [`AppError::Internal`] when Matrix is not loaded.
    pub fn of(state: &'a AppState) -> AppResult<Self> {
        let matrix = state
            .matrix
            .as_deref()
            .ok_or_else(|| AppError::Internal("the Matrix state is not loaded".to_owned()))?;
        Ok(Self::new(
            &state.db,
            &matrix.federation,
            &matrix.federation_permits,
        ))
    }

    /// Whether anything can be queued for `destination`: federation is on and it is not this server.
    #[must_use]
    pub fn can_send_to(&self, destination: &str) -> bool {
        self.client.can_send_to(destination)
    }

    /// Ends the back-off of `destination`, which just contacted this server, and wakes its job.
    ///
    /// Says whether it was backing off; when it was not, nothing changes. A
    /// destination in catch-up mode stays in it, and is woken to catch up.
    ///
    /// # Errors
    ///
    /// Any database failure.
    pub async fn destination_is_up(&self, destination: &str) -> AppResult<bool> {
        wake::destination_is_up(self, destination).await
    }

    /// Schedules a send job for each destination that has rows queued, and says how many.
    ///
    /// Releases the send jobs a stopped process left `executing` first. Call
    /// it before the job worker starts.
    ///
    /// # Errors
    ///
    /// Any database failure.
    pub async fn resume(&self) -> AppResult<usize> {
        wake::resume(self).await
    }

    /// Queues the event `event_id` for each of `destinations`, and a send job for each.
    ///
    /// A destination that cannot be sent to (this server, or any while
    /// federation is off) and a repeated one are skipped.
    ///
    /// # Errors
    ///
    /// Any database failure.
    pub async fn queue_pdu(&self, destinations: &[String], event_id: &str) -> AppResult<()> {
        let targets: Vec<String> = destinations
            .iter()
            .filter(|destination| self.client.can_send_to(destination))
            .map(String::as_str)
            .collect::<BTreeSet<&str>>()
            .into_iter()
            .map(str::to_owned)
            .collect();
        if targets.is_empty() {
            return Ok(());
        }
        let catching_up = matrix_destination::catching_up_among(self.pool, &targets).await?;
        let (skipped, queued): (Vec<String>, Vec<String>) = targets
            .iter()
            .cloned()
            .partition(|destination| catching_up.contains(destination));
        if !queued.is_empty() {
            outbox::insert_pdu(self.pool, &queued, event_id).await?;
        }
        matrix_destination_room::track_event_room(self.pool, &skipped, event_id).await?;
        for destination in &queued {
            let _switched = self.catch_up_if_behind(destination).await?;
        }
        for destination in &targets {
            self.schedule(destination).await?;
        }
        Ok(())
    }

    /// Queues `edu` (its `edu_type` and `content`) for `destination`, and a send job.
    ///
    /// Does nothing when `destination` cannot be sent to.
    ///
    /// # Errors
    ///
    /// Any database failure.
    pub async fn queue_edu(&self, destination: &str, edu: &Value) -> AppResult<()> {
        if !self.client.can_send_to(destination) {
            return Ok(());
        }
        outbox::insert_edu(self.pool, destination, edu).await?;
        self.schedule(destination).await
    }

    /// Makes sure a send job of `destination` is waiting, due when its back-off ends.
    ///
    /// A job already waiting is kept: it sends what was just queued too.
    async fn schedule(&self, destination: &str) -> AppResult<()> {
        let run_at: Option<DateTime<Utc>> = self
            .client
            .backoff_remaining(destination)
            .await
            .and_then(|wait| TimeDelta::from_std(wait).ok())
            .map(|wait| Utc::now() + wait);
        let key = send_key(destination);
        let job = NewJob {
            queue: QUEUE_MATRIX_FEDERATION_OUT,
            kind: KIND_SEND,
            args: json!({ "destination": destination }),
            run_at,
            max_attempts: Some(MAX_ATTEMPTS),
            unique_key: Some(&key),
        };
        enqueue(self.pool, job).await.map(drop)
    }

    /// Sends everything queued for `destination`, a transaction at a time.
    ///
    /// Holds one of the sender's permits throughout, so only so many
    /// destinations are sent to at once. Stops at the first failure, which
    /// leaves the rows queued, and at a shutdown that interrupts the retries
    /// ([`Outcome::Interrupted`]), which leaves the rows and the destination's
    /// health as they were.
    ///
    /// # Errors
    ///
    /// Any database failure, or a closed permit pool.
    pub async fn send_queued(&self, destination: &str) -> AppResult<Outcome> {
        let _permit = self.permits.acquire().await.map_err(|_closed| {
            AppError::Internal("the federation permits are closed".to_owned())
        })?;
        if self.catch_up_if_behind(destination).await?
            && let Some(outcome) = self.catch_up(destination).await?
        {
            return Ok(outcome);
        }
        loop {
            if let Some(outcome) = self.send_batch(destination).await? {
                return Ok(outcome);
            }
        }
    }

    /// Sends one transaction of `destination`'s queue.
    ///
    /// `None` when it was sent (or nothing sendable was in it) and the queue
    /// may hold more; the [`Outcome`] when the run is over.
    async fn send_batch(&self, destination: &str) -> AppResult<Option<Outcome>> {
        if let Some(wait) = self.client.backoff_remaining(destination).await {
            return Ok(Some(Outcome::Backoff(wait)));
        }
        let now_ms = self.client.now_ms();
        let cutoff = DateTime::from_timestamp_millis(now_ms.saturating_sub(EDU_MAX_AGE_MS))
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        let stale = outbox::delete_expired_edus(self.pool, destination, cutoff).await?;
        if stale > 0 {
            debug!(destination, stale, "dropped EDUs too old to send");
        }
        let rows = outbox::next_batch(self.pool, destination, MAX_PDUS, MAX_EDUS).await?;
        if rows.is_empty() {
            return Ok(Some(Outcome::Drained));
        }
        let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
        let txn = transaction::build(self.pool, self.client.server_name(), &rows, now_ms).await?;
        if txn.is_empty() {
            let _dropped = outbox::delete(self.pool, &ids).await?;
            return Ok(None);
        }
        let path = format!("{SEND_PATH}{}", transaction_id(now_ms));
        match self
            .client
            .put_json_retrying(destination, &path, &txn.body)
            .await
        {
            Ok(answer) => {
                transaction::log_pdu_errors(destination, &answer);
                matrix_destination_room::record_sent(self.pool, destination, &txn.event_ids)
                    .await?;
                let _sent = outbox::delete(self.pool, &ids).await?;
                Ok(None)
            }
            Err(FederationError::Interrupted) => Ok(Some(Outcome::Interrupted)),
            Err(error) => self.failed(destination, error).await.map(Some),
        }
    }

    /// The outcome of a transaction that `error` stopped.
    async fn failed(&self, destination: &str, error: FederationError) -> AppResult<Outcome> {
        if matches!(
            error,
            FederationError::OwnServer | FederationError::InvalidDestination(_)
        ) {
            let _dropped = outbox::delete_destination(self.pool, destination).await?;
            return Ok(Outcome::Refused(error));
        }
        if matches!(error, FederationError::Disabled) {
            return Ok(Outcome::Refused(error));
        }
        let retry_in = self.client.backoff_remaining(destination).await;
        let _catching_up = self.catch_up_if_behind(destination).await?;
        Ok(Outcome::Failed { retry_in, error })
    }
}

/// The unique key of `destination`'s send job.
fn send_key(destination: &str) -> String {
    format!("{KIND_SEND}:{destination}")
}

/// A transaction ID unique to a send: `<ms>-<random>`.
fn transaction_id(now_ms: i64) -> String {
    format!("{now_ms}-{:016x}", OsRng.next_u64())
}

/// The handler of [`KIND_SEND`]: sends the queue of the job's destination.
///
/// Rows left by a failure stay queued and the job runs again when the
/// destination's back-off ends. A job whose arguments are unusable, or
/// without Matrix loaded, is discarded.
pub fn handle_send(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        const JOB: &str = "matrix federation send";
        let args: SendArgs = parse_args(&args, JOB)?;
        let sender =
            Sender::of(&state).map_err(|err| JobError::Discard(format!("{JOB}: {err}")))?;
        let outcome = sender
            .send_queued(&args.destination)
            .await
            .map_err(|err| retry(JOB, &err))?;
        outcome.into_job_result(&args.destination)
    })
}
