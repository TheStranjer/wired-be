//! Waking send jobs early: a destination that is up again, and a server that has started.
//!
//! A destination that is backing off has its [`KIND_SEND`] job waiting for
//! the end of the window. Two things make that wait pointless:
//!
//! - the destination sends this server an authenticated request, which shows
//!   it is up ([`Sender::destination_is_up`]): its back-off ends and its job
//!   is due now. Synapse does the same (`notify_remote_server_up`);
//! - the server starts with rows still queued ([`resume_pending`]): every
//!   destination with a row gets a job, and a job a stopped process left
//!   `executing` is released. Synapse does the same
//!   (`_wake_destinations_needing_catchup`).
//!
//! The wake is as good as the back-off it respects: a destination that is
//! still backing off at startup keeps its window. A send that shutdown
//! interrupted between its retries records no back-off
//! ([`Outcome::Interrupted`](super::Outcome::Interrupted)), so a destination
//! that was down when the process stopped is sent to as soon as it starts.

use tracing::{info, warn};

use super::{KIND_SEND, Sender, send_key};
use crate::{
    error::AppResult,
    models::{matrix_destination, matrix_federation_job as send_job, matrix_federation_outbox},
    state::AppState,
};

/// Ends the back-off of `destination`, which just contacted this server, and wakes its job.
///
/// Says whether it was backing off; when it was not, nothing changes. A
/// destination in catch-up mode stays in it, and is woken to catch up.
/// This is [`Sender::destination_is_up`].
///
/// # Errors
///
/// Any database failure.
pub(super) async fn destination_is_up(sender: &Sender<'_>, destination: &str) -> AppResult<bool> {
    if !sender.client.is_backing_off(destination).await {
        return Ok(false);
    }
    matrix_destination::clear(sender.pool, destination).await?;
    let woken = send_job::wake(sender.pool, &send_key(destination)).await?;
    sender.schedule(destination).await?;
    info!(
        destination,
        woken, "federation destination contacted us; back-off ended"
    );
    Ok(true)
}

/// Schedules a send job for each destination that has rows queued, and says how many.
///
/// Jobs of [`KIND_SEND`] that a stopped process left `executing` are
/// released first, since each holds its destination's key. A destination that
/// cannot be sent to is skipped, and one that is backing off gets a job due
/// when the window ends. This is [`Sender::resume`].
///
/// # Errors
///
/// Any database failure.
pub(super) async fn resume(sender: &Sender<'_>) -> AppResult<usize> {
    let released = send_job::release_executing(sender.pool, KIND_SEND).await?;
    let waiting = matrix_federation_outbox::destinations(sender.pool).await?;
    let targets: Vec<&String> = waiting
        .iter()
        .filter(|destination| sender.can_send_to(destination))
        .collect();
    for destination in &targets {
        sender.schedule(destination).await?;
    }
    info!(
        destinations = targets.len(),
        released, "federation send jobs resumed"
    );
    Ok(targets.len())
}

/// Schedules the send jobs of the destinations with rows queued, when the server starts.
///
/// Does nothing without the Matrix state. A failure is logged and does not stop
/// the server: the next thing queued for a destination schedules it anyway.
pub async fn resume_pending(state: &AppState) {
    let Ok(sender) = Sender::of(state) else {
        return;
    };
    if let Err(err) = sender.resume().await {
        warn!(error = %err, "resuming the federation send jobs failed");
    }
}

/// Wakes `origin`, which sent this server an authenticated request, if it was backing off.
///
/// See [`Sender::destination_is_up`]. A failure is logged and ignored: the request is answered all the same.
pub async fn note_origin_is_up(state: &AppState, origin: &str) {
    let Ok(sender) = Sender::of(state) else {
        return;
    };
    if let Err(err) = sender.destination_is_up(origin).await {
        warn!(origin, error = %err, "waking a federation destination failed");
    }
}
