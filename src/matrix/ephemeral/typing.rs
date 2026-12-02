//! Typing notifications: who is typing in which room, until when.
//!
//! Typing state is short-lived and never stored as room events. It lives in
//! `matrix_typing` (see [`crate::models::matrix_typing`]), shared by every app
//! process, and reaches clients through `/sync` as an `m.typing` ephemeral
//! event. The table's `stream_id` is the typing stream position
//! (`StreamToken.typing`): every change of a room's typers takes a new one.
//!
//! - [`start_typing`] and [`stop_typing`] write the state; the client route in
//!   [`crate::matrix::client::ephemeral`] calls them and wakes the room's
//!   waiting `/sync` requests through the
//!   [`MatrixNotifier`].
//! - [`typing_since`] is what `/sync` reads: the `m.typing` event of each
//!   room that changed after a position, listing the users still typing.
//! - Expired rows are filtered when they are read, so a timeout takes effect
//!   at once. [`sweep`] (job kind [`KIND_SWEEP`], every minute on
//!   `matrix_background`) turns the timeouts it finds into changes `/sync`
//!   can report, wakes those rooms and deletes old records.
//! - [`on_typing_changed`] is the hook that sends a local user's typing to
//!   the other servers in the room.
//!
//! Every function that depends on the time takes it as an argument, so a test
//! sets the clock instead of waiting.
//!
//! Reference: Synapse's `synapse/handlers/typing.py`.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::{info, warn};

use crate::{
    jobs::{
        AttemptInfo, HandlerFuture, JobErrorExt as _, QUEUE_MATRIX_BACKGROUND,
        scheduler::PeriodicJob,
    },
    matrix::{
        appservice::ephemeral::typing_changed,
        federation::edu::typing::send as send_typing,
        sync::notifier::{MatrixNotifier, Wakeup},
    },
    models::matrix_typing::{self, TypingRow},
    state::AppState,
};

/// The longest a client may mark a user typing: 30 seconds.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(30);
/// The shortest typing timeout; a smaller one is raised to it.
pub const MIN_TIMEOUT: Duration = Duration::from_secs(1);
/// The timeout used when the request names none.
pub const DEFAULT_TIMEOUT: Duration = MAX_TIMEOUT;
/// How long [`sweep`] keeps the record of a change before deleting it.
///
/// A client that has been away longer than this misses that a user stopped
/// typing, which its own typing indicator expires anyway.
pub const TOMBSTONE_RETENTION: Duration = Duration::from_hours(1);
/// The job kind of the typing sweep, handled by [`handle_sweep`].
pub const KIND_SWEEP: &str = "matrix.typing_sweep";

/// The `m.typing` events of the rooms that changed, and the position they are current to.
pub type TypingUpdate = (Vec<(String, Value)>, u64);

/// The `m.typing` event for a room whose typers are `user_ids`.
fn typing_event(user_ids: &[String]) -> Value {
    json!({ "type": "m.typing", "content": { "user_ids": user_ids } })
}

/// One `m.typing` event per room of `rows`, in room order.
///
/// A room whose users all stopped still gets an event, with no users, so the
/// client learns the room went quiet. `rows` must be ordered by room, and by
/// the order of the changes within a room.
fn events_of(rows: Vec<TypingRow>) -> Vec<(String, Value)> {
    let mut rooms: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        let typers = rooms.entry(row.room_id).or_default();
        if row.active {
            typers.push(row.user_id);
        }
    }
    rooms
        .into_iter()
        .map(|(room_id, typers)| (room_id, typing_event(&typers)))
        .collect()
}

/// The `m.typing` events `/sync` owes for `rooms` since position `since`.
///
/// An event is returned for each room with a typing change after `since`. It
/// lists the users typing in that room at `now`, none included. The position
/// returned is the one to resume from; it never goes below `since`.
///
/// # Errors
///
/// The database error if a query fails.
pub async fn typing_since(
    db: &PgPool,
    rooms: &[String],
    since: u64,
    now: DateTime<Utc>,
) -> Result<TypingUpdate, sqlx::Error> {
    // The position is read first: a change that lands after it is then
    // reported again by the next sync, never skipped.
    let position = u64::try_from(matrix_typing::position(db).await?).unwrap_or(0);
    let since_id = i64::try_from(since).unwrap_or(i64::MAX);
    let rows = matrix_typing::rows_in_changed_rooms(db, rooms, since_id, now).await?;
    Ok((events_of(rows), position.max(since)))
}

/// When a typing state set at `now` with `timeout` runs out.
///
/// The timeout is raised to [`MIN_TIMEOUT`] and capped at [`MAX_TIMEOUT`].
#[must_use]
pub fn expiry(now: DateTime<Utc>, timeout: Duration) -> DateTime<Utc> {
    let bounded = timeout.clamp(MIN_TIMEOUT, MAX_TIMEOUT);
    let delta = TimeDelta::from_std(bounded).unwrap_or_default();
    now.checked_add_signed(delta).unwrap_or(now)
}

/// Marks `user_id` typing in `room_id` for `timeout` from `now`.
///
/// Returns whether the room's typers changed; `false` when the user already
/// was typing and only their timer moved.
///
/// # Errors
///
/// The database error if the statement fails.
pub async fn start_typing(
    db: &PgPool,
    room_id: &str,
    user_id: &str,
    timeout: Duration,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    matrix_typing::start(db, room_id, user_id, expiry(now, timeout), now).await
}

/// Marks `user_id` as no longer typing in `room_id` at `now`.
///
/// Returns whether the room's typers changed; `false` when the user was not
/// typing.
///
/// # Errors
///
/// The database error if the statement fails.
pub async fn stop_typing(
    db: &PgPool,
    room_id: &str,
    user_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    matrix_typing::stop(db, room_id, user_id, now).await
}

/// Wakes the `/sync` requests that watch `rooms`.
pub fn wake_rooms(notifier: &MatrixNotifier, rooms: Vec<String>) {
    notifier.notify(Wakeup {
        users: Vec::new(),
        rooms,
    });
}

/// Called when the local user `user_id` started or stopped typing in `room_id`.
///
/// Sends an `m.typing` EDU to the room's other servers (see
/// [`federation::edu::typing`](crate::matrix::federation::edu::typing)). A
/// failure is logged, never returned: typing is best effort and must not fail
/// the client's request. It is called for a client's refresh of a running
/// timer too, as the EDU has no timeout and the other servers expire it.
pub async fn on_typing_changed(state: &AppState, room_id: &str, user_id: &str, typing: bool) {
    if let Err(error) = send_typing(state, room_id, user_id, typing).await {
        warn!(room_id, user_id, %error, "could not queue a typing EDU");
    }
}

/// What one pass of [`sweep`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Swept {
    /// The rooms whose typers changed because a timeout ran out.
    pub rooms: Vec<String>,
    /// How many old change records were deleted.
    pub pruned: u64,
}

/// One pass of the sweep, as of `now`.
///
/// It deletes the change records older than [`TOMBSTONE_RETENTION`], then
/// turns every timeout that ran out into a change with a new position, so
/// `/sync` can report that those users stopped typing.
///
/// # Errors
///
/// The database error if a statement fails.
pub async fn sweep(db: &PgPool, now: DateTime<Utc>) -> Result<Swept, sqlx::Error> {
    let retention = TimeDelta::from_std(TOMBSTONE_RETENTION).unwrap_or_default();
    let cutoff = now.checked_sub_signed(retention).unwrap_or(now);
    let pruned = matrix_typing::prune(db, cutoff).await?;
    let expired = matrix_typing::expire(db, now).await?;
    let rooms: BTreeSet<String> = expired.into_iter().collect();
    Ok(Swept {
        rooms: rooms.into_iter().collect(),
        pruned,
    })
}

/// The sweep's [`PeriodicJob`] entry: [`KIND_SWEEP`] on `matrix_background`
/// every minute.
///
/// [`periodic_jobs`](crate::jobs::scheduler::periodic_jobs) lists it.
#[must_use]
pub const fn sweep_job() -> PeriodicJob {
    PeriodicJob {
        kind: KIND_SWEEP,
        queue: QUEUE_MATRIX_BACKGROUND,
        every: Duration::from_mins(1),
    }
}

/// Tells the application services and the sleeping syncs that typists of `rooms` timed out.
async fn announce_expired(state: &AppState, rooms: Vec<String>) {
    for room_id in &rooms {
        typing_changed(state, room_id).await;
    }
    if let Some(matrix) = state.matrix.as_deref()
        && !rooms.is_empty()
    {
        wake_rooms(&matrix.notifier, rooms);
    }
}

/// The job handler of [`KIND_SWEEP`]: runs [`sweep`] and wakes the rooms it changed.
///
/// A failed pass is retried; the next minute's pass runs regardless, and
/// readers never see an expired row either way.
pub fn handle_sweep(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        let swept = sweep(&state.db, Utc::now())
            .await
            .job_retry("matrix typing sweep failed")?;
        info!(
            rooms = swept.rooms.len(),
            pruned = swept.pruned,
            "matrix typing sweep"
        );
        announce_expired(&state, swept.rooms).await;
        Ok(())
    })
}

#[cfg(test)]
mod tests;
