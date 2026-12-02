//! Pushes an application service's queue, one transaction at a time.
//!
//! Everything queued for a service waits in `matrix_appservice_outbox` and one
//! [`KIND_SEND`] job per service, on `matrix_federation_out`, sends it as
//! `PUT {url}/_matrix/app/v1/transactions/{txnId}` with the `hs_token`, at
//! most [`MAX_EVENTS`] events, [`MAX_EPHEMERAL`] ephemeral items,
//! [`MAX_TO_DEVICE`] to-device messages and [`MAX_DEVICE_LISTS`] device-list
//! changes each. A 2xx answer deletes the transaction's rows. Anything else
//! keeps them, and the job sends the same rows under the same ID after
//! [`retry_delay`], for as long as it takes: nothing is ever dropped. What the
//! `e2ee` module adds for encryption is described there; its key counts are
//! read afresh for each attempt.
//!
//! The ephemeral list goes under `ephemeral` for a registration with
//! `receive_ephemeral` and under `de.sorunome.msc2409.ephemeral` for one with
//! `de.sorunome.msc2409.push_ephemeral`, as Synapse sends it.
//!
//! [`resume_pending`] at startup and the minutely [`handle_sweep`] schedule
//! every service that has rows and no job: one queued just as its job ended,
//! or left by a stopped process.
//!
//! Reference: Synapse `appservice/scheduler.py` and `appservice/api.py`.

use std::{collections::HashMap, time::Duration};

use chrono::Utc;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tracing::warn;

use super::{
    AppService,
    e2ee::{Contents, TO_DEVICE_KEY, add_extensions},
    request::{self, Call},
};
use crate::{
    error::{AppError, AppResult},
    jobs::{
        AttemptInfo, HandlerFuture, JobError, JobErrorExt as _, QUEUE_MATRIX_BACKGROUND,
        QUEUE_MATRIX_FEDERATION_OUT, parse_args, scheduler::PeriodicJob,
    },
    matrix::events::render::render_unviewed,
    models::{
        job::{NewJob, enqueue},
        matrix_appservice_outbox::{
            self as outbox, AppServiceRow, Caps, KIND_DEVICE_LIST, KIND_EPHEMERAL, KIND_EVENT,
            KIND_TO_DEVICE,
        },
        matrix_event, matrix_federation_job as send_job,
    },
    state::AppState,
};

/// The job kind that sends a service's queue, handled by [`handle_send`].
pub const KIND_SEND: &str = "matrix.appservice_send";
/// The job kind that schedules the services with rows waiting, handled by [`handle_sweep`].
pub const KIND_SWEEP: &str = "matrix.appservice_sweep";
/// The most room events one transaction carries.
pub const MAX_EVENTS: i64 = 100;
/// The most ephemeral items one transaction carries.
pub const MAX_EPHEMERAL: i64 = 100;
/// The most to-device messages one transaction carries.
pub const MAX_TO_DEVICE: i64 = 100;
/// The most queued device-list changes one transaction carries.
pub const MAX_DEVICE_LISTS: i64 = 500;

/// The path of the transaction endpoint, up to the transaction ID.
const SEND_PATH: &str = "/_matrix/app/v1/transactions/";
/// The time allowed for one transaction.
const SEND_TIMEOUT: Duration = Duration::from_mins(1);
/// The key of the ephemeral list for `receive_ephemeral`.
const EPHEMERAL_KEY: &str = "ephemeral";
/// The key of the ephemeral list for `de.sorunome.msc2409.push_ephemeral`.
const UNSTABLE_EPHEMERAL_KEY: &str = "de.sorunome.msc2409.ephemeral";

/// The arguments of a [`KIND_SEND`] job.
#[derive(Debug, Deserialize)]
struct SendArgs {
    /// The ID of the application service whose queue to send.
    appservice: String,
}

/// How a run of the sender ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing is left to send, or the service takes no pushes.
    Drained,
    /// A transaction failed and was kept.
    Failed {
        /// How long to wait before sending it again.
        retry_in: Duration,
        /// What went wrong.
        error: String,
    },
}

/// The wait after `failures` failures in a row: 2^n seconds, n at most 9.
#[must_use]
pub fn retry_delay(failures: i32) -> Duration {
    let exponent = u32::try_from(failures.min(outbox::MAX_FAILURES)).unwrap_or(0);
    Duration::from_secs(2_u64.saturating_pow(exponent))
}

/// Makes sure a send job of the service `id` is waiting.
///
/// A job already waiting is kept, back-off and all: it sends what was just
/// queued too.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
pub async fn schedule(pool: &PgPool, id: &str) -> AppResult<()> {
    let key = format!("{KIND_SEND}:{id}");
    let job = NewJob {
        queue: QUEUE_MATRIX_FEDERATION_OUT,
        kind: KIND_SEND,
        args: json!({ "appservice": id }),
        run_at: None,
        // The queue is retried until the service takes it.
        max_attempts: Some(i32::MAX),
        unique_key: Some(&key),
    };
    enqueue(pool, job).await.map(drop)
}

/// The client forms of the events `rows` name, by event ID.
async fn rendered(state: &AppState, rows: &[AppServiceRow]) -> AppResult<HashMap<String, Value>> {
    let ids: Vec<String> = rows
        .iter()
        .filter(|row| row.kind == KIND_EVENT)
        .filter_map(|row| row.payload.as_str().map(str::to_owned))
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let stored = matrix_event::get_many(&state.db, &ids).await?;
    let mut conn = state.db.acquire().await?;
    let views = render_unviewed(&mut conn, &stored, Utc::now().timestamp_millis()).await?;
    Ok(stored
        .into_iter()
        .map(|event| event.event_id)
        .zip(views)
        .collect())
}

/// The body of the transaction of `rows` for `service`.
///
/// An event that is no longer stored adds nothing.
async fn body(state: &AppState, service: &AppService, rows: &[AppServiceRow]) -> AppResult<Value> {
    let mut views = rendered(state, rows).await?;
    let mut events = Vec::new();
    let mut ephemeral = Vec::new();
    let mut to_device = Vec::new();
    let mut device_lists = Vec::new();
    for row in rows {
        match row.kind.as_str() {
            KIND_EPHEMERAL => ephemeral.push(row.payload.clone()),
            KIND_TO_DEVICE => to_device.push(row.payload.clone()),
            KIND_DEVICE_LIST => device_lists.push(row.payload.clone()),
            _ => match row.payload.as_str() {
                Some(event_id) => events.extend(views.remove(event_id)),
                None => events.push(row.payload.clone()),
            },
        }
    }
    let mut body = Map::new();
    let keys = [
        (service.receive_ephemeral, EPHEMERAL_KEY),
        (service.push_ephemeral, UNSTABLE_EPHEMERAL_KEY),
    ];
    body.extend(
        keys.into_iter()
            .filter(|(asked, _)| asked.get())
            .map(|(_, key)| (key.to_owned(), Value::Array(ephemeral.clone()))),
    );
    // Queued messages are sent even if the registration since lost its flag:
    // accepting the transaction removes them from their inboxes.
    let asked = service.receive_ephemeral.get() || service.push_ephemeral.get();
    if asked || !to_device.is_empty() {
        body.extend([(TO_DEVICE_KEY.to_owned(), Value::Array(to_device.clone()))]);
    }
    if service.msc3202.get() {
        let contents = Contents {
            events: &events,
            ephemeral: &ephemeral,
            to_device: &to_device,
            device_lists: &device_lists,
        };
        add_extensions(state, service, contents, &mut body).await?;
    }
    body.extend([("events".to_owned(), Value::Array(events))]);
    Ok(Value::Object(body))
}

/// Sends `body` to `service` as the transaction `txn_id`; what went wrong if it was not taken.
async fn put(
    state: &AppState,
    service: &AppService,
    txn_id: i64,
    body: &Value,
) -> Result<(), String> {
    let Some(url) = &service.url else {
        return Err("the service has no url".to_owned());
    };
    let target = format!("{}{SEND_PATH}{txn_id}", url.as_str().trim_end_matches('/'));
    let call = Call {
        method: &Method::PUT,
        url: &target,
        body: Some(body),
        timeout: SEND_TIMEOUT,
    };
    let response = request::send(state, service, call)
        .await
        .map_err(|err| err.to_string())?;
    if (200..300).contains(&response.status) {
        Ok(())
    } else {
        Err(format!("the service answered {}", response.status))
    }
}

/// Sends everything queued for the service `id`, a transaction at a time.
///
/// Stops at the first failure, which leaves the transaction queued. A service
/// that is not registered, or has no `url`, is sent nothing.
///
/// # Errors
///
/// [`AppError::Internal`] when Matrix is not loaded; any database failure.
pub async fn send_queued(state: &AppState, id: &str) -> AppResult<Outcome> {
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| AppError::Internal("the Matrix state is not loaded".to_owned()))?;
    let Some(service) = matrix
        .app_services
        .by_id(id)
        .filter(|service| service.url.is_some())
    else {
        return Ok(Outcome::Drained);
    };
    let caps = Caps {
        events: MAX_EVENTS,
        ephemeral: MAX_EPHEMERAL,
        to_device: MAX_TO_DEVICE,
        device_lists: MAX_DEVICE_LISTS,
    };
    while let Some(transaction) = outbox::next_transaction(&state.db, id, caps).await? {
        let body = body(state, service, &transaction.rows).await?;
        if let Err(error) = put(state, service, transaction.txn_id, &body).await {
            let failures = outbox::record_failure(&state.db, id).await?;
            return Ok(Outcome::Failed {
                retry_in: retry_delay(failures),
                error,
            });
        }
        outbox::complete(&state.db, id, transaction.txn_id).await?;
    }
    Ok(Outcome::Drained)
}

/// The handler of [`KIND_SEND`]: sends the queue of the job's service.
pub fn handle_send(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        const JOB: &str = "matrix application service send";
        let args: SendArgs = parse_args(&args, JOB)?;
        match send_queued(&state, &args.appservice).await {
            Ok(Outcome::Drained) => Ok(()),
            Ok(Outcome::Failed { retry_in, error }) => Err(JobError::RetryAfter(
                retry_in,
                format!("pushing to {} failed: {error}", args.appservice),
            )),
            // Not the queue's growing back-off: the attempts are unbounded.
            Err(error) => Err(JobError::RetryAfter(
                retry_delay(outbox::MAX_FAILURES),
                format!("{JOB} failed: {error}"),
            )),
        }
    })
}

/// Schedules a send job for each registered service that has rows queued.
async fn schedule_waiting(state: &AppState) -> AppResult<()> {
    let Some(matrix) = state.matrix.as_deref() else {
        return Ok(());
    };
    if matrix.app_services.services().is_empty() {
        return Ok(());
    }
    for id in outbox::waiting_services(&state.db).await? {
        if matrix
            .app_services
            .by_id(&id)
            .is_some_and(|s| s.url.is_some())
        {
            schedule(&state.db, &id).await?;
        }
    }
    Ok(())
}

/// Releases the send jobs a stopped process left running and schedules the waiting queues.
///
/// Call it before the job worker starts. A failure is logged and does not stop
/// the server: the sweep tries again.
pub async fn resume_pending(state: &AppState) {
    let resumed = async {
        let _released = send_job::release_executing(&state.db, KIND_SEND).await?;
        schedule_waiting(state).await
    };
    if let Err(error) = resumed.await {
        warn!(%error, "resuming the application service send jobs failed");
    }
}

/// The sweep's [`PeriodicJob`] entry: [`KIND_SWEEP`] on `matrix_background` every minute.
#[must_use]
pub const fn sweep_job() -> PeriodicJob {
    PeriodicJob {
        kind: KIND_SWEEP,
        queue: QUEUE_MATRIX_BACKGROUND,
        every: Duration::from_mins(1),
    }
}

/// The handler of [`KIND_SWEEP`]: schedules the services with rows waiting.
pub fn handle_sweep(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        schedule_waiting(&state)
            .await
            .job_retry("matrix application service sweep failed")
    })
}
