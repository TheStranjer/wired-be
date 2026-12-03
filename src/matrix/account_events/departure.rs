//! The departure job: an account that is deactivated or deleted leaves Matrix.
//!
//! Every step finds its work done on a second run, so the job is safe to run
//! twice, as the `users.delete` job's retry of the `Deleted` hook requires.

use serde::Deserialize;
use serde_json::{Value, json};
use tracing::warn;
use uuid::Uuid;

use crate::{
    error::{AppError, AppResult},
    jobs::{AttemptInfo, HandlerFuture, parse_args, retry},
    matrix::{
        e2ee::{device_list::notify_device_list_change, devices::delete_device_fully},
        events::{
            builder::{BuildRequest, build_event, local_room_version},
            check::Verdict,
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        federation::leaves::reject::reject_remote_invite,
    },
    models::{
        matrix_account, matrix_device, matrix_invite_room_state, matrix_profile, matrix_room_state,
        oauth_token, user::User,
    },
    state::AppState,
};

/// The job kind of a departure, handled by [`handle_depart`].
pub const KIND_DEPART: &str = "matrix.depart";

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// The job's name in failure text.
const JOB: &str = "matrix departure";

/// The memberships a departure ends: joined rooms, invites and knocks.
const LEFT_MEMBERSHIPS: [&str; 3] = ["join", "invite", "knock"];

/// The arguments of a [`KIND_DEPART`] job.
///
/// The Matrix user ID travels with the job because a deletion may finish
/// removing the account before the job runs.
#[derive(Debug, Deserialize)]
pub(super) struct DepartArgs {
    /// The account that leaves.
    pub(super) user_id: Uuid,
    /// The account's Matrix user ID.
    pub(super) matrix_user_id: String,
    /// Whether the account is erased too: a deletion rather than a deactivation.
    #[serde(default)]
    pub(super) erase: bool,
}

/// The arguments of a departure of `user`, whose Matrix user ID is `matrix_user_id`.
pub(super) fn args(user: &User, matrix_user_id: &str, erase: bool) -> Value {
    json!({ "user_id": user.id, "matrix_user_id": matrix_user_id, "erase": erase })
}

/// The handler of [`KIND_DEPART`]: marks the account deactivated, then leaves its rooms and deletes its devices.
///
/// A failure retries the whole job, which skips what is already done.
pub fn handle_depart(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        let args: DepartArgs = parse_args(&args, JOB)?;
        depart(&state, &args).await.map_err(|err| retry(JOB, &err))
    })
}

/// Runs the departure described by `args`.
///
/// The account is marked first, so a failure further on leaves it deactivated
/// and the retry finishes the rest. Rooms and devices are both attempted even
/// when one of them fails; the first failure is returned.
///
/// # Errors
///
/// A database failure, or the first room or device that could not be dealt with.
pub(super) async fn depart(state: &AppState, args: &DepartArgs) -> AppResult<()> {
    matrix_account::deactivate(&state.db, args.user_id, args.erase)
        .await
        .map(drop)?;
    if args.erase {
        matrix_profile::clear(&state.db, args.user_id)
            .await
            .map(drop)?;
    }
    let rooms = leave_rooms(state, &args.matrix_user_id).await;
    let devices = delete_devices(state, args.user_id, &args.matrix_user_id).await;
    rooms.and(devices)
}

/// Leaves every room `user_id` is joined to, invited to or knocking on.
///
/// A room that fails is logged and the others go on; the first failure is returned.
async fn leave_rooms(state: &AppState, user_id: &str) -> AppResult<()> {
    let mut failure = None;
    for membership in LEFT_MEMBERSHIPS {
        let rooms = matrix_room_state::rooms_for_user(&state.db, user_id, membership).await?;
        for room_id in &rooms {
            if let Err(err) = leave_room(state, room_id, user_id).await {
                warn!(room_id, user_id, %err, "could not leave a room");
                let _first: &mut AppError = failure.get_or_insert(err);
            }
        }
    }
    failure.map_or(Ok(()), Err)
}

/// Leaves one room, or rejects the invite to it.
///
/// A room this server holds gets a leave event; an invite to a room it does
/// not hold is rejected through the inviting server.
async fn leave_room(state: &AppState, room_id: &str, user_id: &str) -> AppResult<()> {
    if local_room_version(&state.db, room_id).await?.is_some() {
        send_leave(state, room_id, user_id).await?;
        matrix_invite_room_state::delete(&state.db, room_id, user_id)
            .await
            .map(drop)?;
    } else if let Some(invite) = matrix_invite_room_state::get(&state.db, room_id, user_id).await? {
        reject_remote_invite(state, &invite, None).await?;
    }
    Ok(())
}

/// Sends the plain leave event of `user_id` in `room_id`.
///
/// The content has no `displayname` or `avatar_url`: the profile of a
/// departed account is not repeated in later member events. A room whose
/// rules refuse the leave is logged and left as it is: a retry would be
/// refused again.
async fn send_leave(state: &AppState, room_id: &str, user_id: &str) -> AppResult<()> {
    let content = json!({ "membership": "leave" });
    let pdu = build_event(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id,
            sender: user_id,
            event_type: MEMBER,
            state_key: Some(user_id),
            content: &content,
            redacts: None,
        },
    )
    .await?;
    let outcome = persist_event(state, pdu.version, &pdu, PersistOptions::default()).await?;
    if let PersistOutcome::Persisted {
        verdict: Verdict::Rejected { reason } | Verdict::SoftFailed { reason },
        ..
    } = outcome
    {
        warn!(room_id, user_id, %reason, "a room refused the leave of a departed account");
    }
    Ok(())
}

/// Deletes every device of `owner` with its keys and token, in one transaction.
///
/// Wakes the syncs of whoever shares a room with the account when a device went.
async fn delete_devices(state: &AppState, owner: Uuid, user_id: &str) -> AppResult<()> {
    let mut tx = state.db.begin().await?;
    let devices = matrix_device::list_for_user(&mut *tx, owner).await?;
    let mut removed = false;
    for device in &devices {
        removed |= delete_device_fully(&mut tx, owner, user_id, &device.device_id).await?;
    }
    oauth_token::delete_matrix_for_user(&mut *tx, owner)
        .await
        .map(drop)?;
    tx.commit().await?;
    if removed {
        notify_device_list_change(state, user_id).await;
    }
    Ok(())
}
