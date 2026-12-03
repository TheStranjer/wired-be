//! Rooms joined with partial state: the resync that completes them.
//!
//! A remote join asks for the state without the members
//! (`omit_members=true`, see [`remote_join`](super::remote_join)). When the
//! resident server leaves them out (`members_omitted`), the room is stored
//! with `partial_state` set and the join returns at once; the room's
//! `servers_in_room` are kept in `matrix_partial_state_servers`. A job of kind
//! [`KIND_RESYNC`] on `matrix_background` then completes the state:
//!
//! 1. `state_ids` at the join event is asked of a server in the room;
//! 2. the events of it (and of its auth chain) this server lacks are fetched,
//!    verified, and persisted as outliers, each after its own auth events;
//! 3. the room's state at the join, and what was built on it since, gets the
//!    members it lacked, and so does the room's current state and its
//!    membership table, in one transaction under the room's persist lock;
//! 4. the flag is cleared, the servers forgotten, and the events other
//!    servers pushed meanwhile that the rules refused for want of members
//!    (held in `matrix_partial_state_pending`) go through the receiving
//!    pipeline again.
//!
//! The transaction of step 3 also records the completion as a position of the
//! rooms stream, so `/sync` sends the room whole to clients that have only
//! the partial state, and the room's local members are woken after it.
//!
//! One resync runs per room at a time and a bounded number overall: it takes
//! the room's claim and a permit of [`Backfills`](super::backfill::Backfills),
//! which is sized by `MATRIX_STATE_RES_CONCURRENCY`. A failure retries the job
//! with backoff; what was fetched is stored, so a retry fetches the rest.
//!
//! While the state is partial, sending in the room works, `/sync` shows the
//! members known so far, federation fan-out goes to the room's servers (the joined ones
//! and those the join named), and `/members` and `/joined_members` wait up to
//! [`MEMBERS_WAIT`] for the resync ([`wait_for_resync`]). A local join of a
//! restricted room waits for the replay of the held-back events too
//! ([`wait_for_replay`]), and inbound `make_join`/`send_join` are answered 404
//! (see [`joins`](super::joins)).
//!
//! Spec: Server-Server API, `send_join` (`omit_members`, `members_omitted`,
//! `servers_in_room`). Reference: Synapse `FederationHandler`
//! (`_sync_partial_state_room`).

mod fetch;
mod pending;
mod rebuild;

use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;
use tracing::{info, warn};

use crate::{
    error::{AppError, AppResult},
    jobs::{
        AttemptInfo, HandlerFuture, JobError, JobErrorExt as _, QUEUE_MATRIX_BACKGROUND, parse_args,
    },
    matrix::{
        room_version::SupportedRoomVersion, state_handle::MatrixState, sync::notifier::Wakeup,
        telemetry::elapsed_ms,
    },
    models::{
        job::{NewJob, enqueue},
        matrix_partial_state, matrix_room_state,
    },
    state::AppState,
};

/// The job kind of a resync, handled by [`handle_resync`].
pub const KIND_RESYNC: &str = "matrix.partial_state_resync";

/// How many attempts a resync gets: each waits longer than the one before.
const MAX_ATTEMPTS: i32 = 12;

/// How long `/members` and `/joined_members` wait for a resync before they answer with what is known.
pub const MEMBERS_WAIT: Duration = Duration::from_secs(30);

/// How long a waiter sleeps before it looks at the flag again, in case it missed a wakeup.
const RECHECK: Duration = Duration::from_millis(250);

/// The job's name in log and failure text.
const JOB: &str = "matrix partial-state resync";

/// What a resync did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resynced {
    /// The room's state was complete already; nothing was done.
    NotPartial,
    /// The state is complete now.
    Completed {
        /// How many events were fetched from other servers.
        fetched: usize,
        /// How many held-back events went through the receiving pipeline again.
        reprocessed: usize,
    },
}

/// The arguments of a [`KIND_RESYNC`] job.
#[derive(Debug, Deserialize)]
struct ResyncArgs {
    /// The room to complete.
    room_id: String,
    /// The join event whose state is fetched.
    event_id: String,
}

/// What a resync of one room works with.
struct Room<'a> {
    /// The application state.
    state: &'a AppState,
    /// The Matrix components.
    matrix: &'a MatrixState,
    /// The room.
    id: &'a str,
    /// The room's version.
    version: SupportedRoomVersion,
    /// The servers to ask, in order, without this one.
    servers: Vec<String>,
}

/// Queues the resync of `room_id`, whose local join is the event `join_event_id`.
///
/// A resync already queued or running for the room is kept, and no second
/// one is queued.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
pub async fn queue_resync(state: &AppState, room_id: &str, join_event_id: &str) -> AppResult<()> {
    let unique_key = format!("{KIND_RESYNC}:{room_id}");
    let job = NewJob {
        queue: QUEUE_MATRIX_BACKGROUND,
        kind: KIND_RESYNC,
        args: json!({ "room_id": room_id, "event_id": join_event_id }),
        run_at: None,
        max_attempts: Some(MAX_ATTEMPTS),
        unique_key: Some(&unique_key),
    };
    enqueue(&state.db, job).await.map(drop)
}

/// The handler of [`KIND_RESYNC`]: completes the state of one room.
///
/// A failure retries the job with backoff until its attempts are spent.
pub fn handle_resync(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        let args: ResyncArgs = parse_args(&args, JOB)?;
        match resync_room(&state, &args.room_id, &args.event_id).await {
            Ok(_done) => Ok(()),
            Err(AppError::Internal(reason)) if reason == NOT_ENABLED => {
                Err(JobError::Discard(format!("{JOB} failed: {reason}")))
            }
            Err(error) => Err::<(), AppError>(error).job_retry(JOB),
        }
    })
}

/// What a resync says when Matrix is not running.
const NOT_ENABLED: &str = "Matrix is not enabled";

/// The servers of the room to ask: those the join named, then the joined ones, without this one.
async fn servers_of(
    state: &AppState,
    matrix: &MatrixState,
    room_id: &str,
) -> AppResult<Vec<String>> {
    let own = matrix.signing_key.server_name.as_str();
    let mut servers = matrix_partial_state::servers(&state.db, room_id).await?;
    for joined in matrix_room_state::joined_servers(&state.db, room_id).await? {
        if !servers.contains(&joined) {
            servers.push(joined);
        }
    }
    servers.retain(|server| !server.eq_ignore_ascii_case(own));
    Ok(servers)
}

/// The version of `room_id`.
async fn version_of(state: &AppState, room_id: &str) -> AppResult<SupportedRoomVersion> {
    let text = matrix_room_state::room_version(&state.db, room_id)
        .await?
        .ok_or_else(|| AppError::Internal(format!("room {room_id} is not stored")))?;
    SupportedRoomVersion::parse(&text)
        .map_err(|err| AppError::Internal(format!("room {room_id} has an unusable version: {err}")))
}

/// Completes the state of `room_id`, whose join is the event `join_event_id`.
///
/// Waits for the room's other resyncs and backfills first, so one room is
/// worked on at a time. A room whose state is complete already is left as it
/// is. See the module docs for the steps.
///
/// # Errors
///
/// [`AppError::Internal`] when no server gave the state, when an event of it
/// could not be fetched or the join has no recorded state; any database
/// failure arrives as [`AppError::Database`].
pub async fn resync_room(
    state: &AppState,
    room_id: &str,
    join_event_id: &str,
) -> AppResult<Resynced> {
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| AppError::Internal(NOT_ENABLED.to_owned()))?;
    let _claim = loop {
        if let Some(claim) = matrix.backfills.try_claim(room_id) {
            break claim;
        }
        matrix.backfills.wait_idle(room_id).await;
    };
    let Some(_permit) = matrix.backfills.permit().await else {
        return Err(AppError::Internal(
            "the resync limiter is closed".to_owned(),
        ));
    };
    if !matrix_partial_state::is_partial(&state.db, room_id).await? {
        return Ok(Resynced::NotPartial);
    }
    let started = Instant::now();
    let room = Room {
        state,
        matrix,
        id: room_id,
        version: version_of(state, room_id).await?,
        servers: servers_of(state, matrix, room_id).await?,
    };
    let fetched = rebuild::complete(&room, join_event_id).await?;
    let reprocessed = pending::reprocess(&room).await?;
    info!(
        room_id,
        servers = room.servers.len(),
        fetched,
        reprocessed,
        elapsed_ms = elapsed_ms(started),
        "completed the state of a partial-state room"
    );
    Ok(Resynced::Completed {
        fetched,
        reprocessed,
    })
}

/// Waits until the state of `room_id` is complete, but at most `limit`.
///
/// Returns `true` when the state is complete (at once for a room that never
/// was partial), and `false` after `limit` with a warning in the log; the
/// caller then answers with what it knows. `user_id` is the local user
/// who asks: a wakeup of the room or of them ends a sleep early.
pub async fn wait_for_resync(
    state: &AppState,
    user_id: &str,
    room_id: &str,
    limit: Duration,
) -> bool {
    wait_until_settled(state, user_id, room_id, limit, false).await
}

/// Waits until the state of `room_id` is complete and its held-back events are replayed, but at most `limit`.
///
/// As [`wait_for_resync`], and the events other servers pushed meanwhile
/// (power levels, say) have gone through the receiving pipeline again, so
/// the room's current state is what the other servers see.
pub async fn wait_for_replay(
    state: &AppState,
    user_id: &str,
    room_id: &str,
    limit: Duration,
) -> bool {
    wait_until_settled(state, user_id, room_id, limit, true).await
}

/// Whether the room's state is complete and, when `replayed`, no held-back event is left.
async fn is_settled(state: &AppState, room_id: &str, replayed: bool) -> AppResult<bool> {
    if matrix_partial_state::is_partial(&state.db, room_id).await? {
        return Ok(false);
    }
    if !replayed {
        return Ok(true);
    }
    let held = matrix_partial_state::pending(&state.db, room_id).await?;
    Ok(held.is_empty())
}

/// The wait of [`wait_for_resync`] and [`wait_for_replay`].
async fn wait_until_settled(
    state: &AppState,
    user_id: &str,
    room_id: &str,
    limit: Duration,
    replayed: bool,
) -> bool {
    let waiting = async {
        loop {
            match is_settled(state, room_id, replayed).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => {
                    warn!(room_id, %error, "could not read whether the room's state is partial");
                    return;
                }
            }
            if let Some(matrix) = state.matrix.as_deref() {
                let rooms = [room_id.to_owned()];
                let _reason = matrix
                    .notifier
                    .wait_for_change(user_id, &rooms, RECHECK)
                    .await;
            } else {
                tokio::time::sleep(RECHECK).await;
            }
        }
    };
    let complete = timeout(limit, waiting).await.is_ok();
    if !complete {
        warn!(
            room_id,
            waited_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX),
            "the room's state is still partial; answering with the members known so far"
        );
    }
    complete
}

/// Wakes the local members of `room_id` and whoever waits for the room.
async fn announce(room: &Room<'_>) {
    let own = room.matrix.signing_key.server_name.as_str();
    let users = match matrix_room_state::members(&room.state.db, room.id, "join").await {
        Ok(joined) => joined
            .into_iter()
            .map(|member| member.user_id)
            .filter(|user| user.split_once(':').is_some_and(|(_, host)| host == own))
            .collect(),
        Err(error) => {
            warn!(room_id = room.id, %error, "could not list who to wake");
            Vec::new()
        }
    };
    room.matrix.notifier.notify(Wakeup {
        users,
        rooms: vec![room.id.to_owned()],
    });
}
