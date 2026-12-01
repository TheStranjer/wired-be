//! The profile fan-out: a new join event in every room the user is joined to.

use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::warn;
use uuid::Uuid;

use super::{full_id, queue};
use crate::{
    error::AppResult,
    jobs::{AttemptInfo, HandlerFuture, JobError, parse_args, retry},
    matrix::{
        client::profile::{LocalProfile, local_profile},
        events::{
            builder::{BuildRequest, build_event},
            check::Verdict,
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
    },
    models::{matrix_account, matrix_room_state, user::User},
    state::AppState,
};

/// The job kind of one fan-out run, handled by [`handle_profile_fanout`].
pub const KIND_PROFILE_FANOUT: &str = "matrix.profile_fanout";

/// How many rooms one run of the fan-out sends to before it hands the rest to a new run.
pub const ROOMS_PER_RUN: usize = 20;

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// The job's name in log and failure text.
const JOB: &str = "matrix profile fanout";

/// The arguments of a [`KIND_PROFILE_FANOUT`] job.
#[derive(Debug, Deserialize)]
pub(super) struct FanoutArgs {
    /// The account whose profile to send.
    pub(super) user_id: Uuid,
    /// The last room an earlier run finished; this run starts after it.
    #[serde(default)]
    pub(super) after: Option<String>,
}

/// What a run did for one room.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RoomOutcome {
    /// A new join event was stored.
    Sent,
    /// The member event already carried the profile, or the user is not joined.
    Unchanged,
    /// The room's rules refused the event, for this reason.
    Refused(String),
}

/// The arguments of the first run for `user`.
pub(super) fn first_args(user: &User) -> Value {
    json!({ "user_id": user.id, "after": null })
}

/// The handler of [`KIND_PROFILE_FANOUT`]: sends the profile to one batch of rooms.
///
/// A room that refuses the event is logged and skipped. Any other failure
/// retries the job once its batch and the hand-off are done; the retry skips
/// the rooms that already carry the profile.
pub fn handle_profile_fanout(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        let args: FanoutArgs = parse_args(&args, JOB)?;
        fan_out(&state, &args, ROOMS_PER_RUN).await
    })
}

/// The rooms of `joined` after `after`, in byte order, at most `limit` of them, and whether more follow.
fn next_batch(mut joined: Vec<String>, after: Option<&str>, limit: usize) -> (Vec<String>, bool) {
    joined.sort();
    joined.retain(|room| after.is_none_or(|last| room.as_str() > last));
    let more = joined.len() > limit;
    joined.truncate(limit);
    (joined, more)
}

/// The content of the join event that carries `profile`.
fn member_content(profile: &LocalProfile) -> Value {
    let mut content = json!({ "membership": "join", "displayname": profile.displayname });
    if let (Some(avatar), Some(fields)) = (&profile.avatar_url, content.as_object_mut()) {
        let _previous = fields.insert("avatar_url".to_owned(), Value::from(avatar.as_str()));
    }
    content
}

/// Sends `profile` as the member event of `user_id` in `room_id`, unless the room already has it.
///
/// # Errors
///
/// Any failure to build or store the event.
pub(super) async fn refresh_member(
    state: &AppState,
    room_id: &str,
    user_id: &str,
    profile: &LocalProfile,
) -> AppResult<RoomOutcome> {
    let current = matrix_room_state::membership_of(&state.db, room_id, user_id).await?;
    let needs_update = current.is_some_and(|row| {
        row.membership == "join"
            && !(row.display_name.as_deref() == Some(profile.displayname.as_str())
                && row.avatar_url == profile.avatar_url)
    });
    if !needs_update {
        return Ok(RoomOutcome::Unchanged);
    }
    let content = member_content(profile);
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
    Ok(match outcome {
        PersistOutcome::Persisted {
            verdict: Verdict::Rejected { reason } | Verdict::SoftFailed { reason },
            ..
        } => RoomOutcome::Refused(reason),
        PersistOutcome::Persisted {
            verdict: Verdict::Accepted,
            ..
        } => RoomOutcome::Sent,
        PersistOutcome::AlreadyKnown => RoomOutcome::Unchanged,
    })
}

/// Runs one batch of the fan-out for `args.user_id`, `limit` rooms at most.
///
/// # Errors
///
/// [`JobError::Retry`] when any room failed for a reason other than a
/// refusal, or when the next run could not be queued.
pub(super) async fn fan_out(
    state: &AppState,
    args: &FanoutArgs,
    limit: usize,
) -> Result<(), JobError> {
    let account = matrix_account::get(&state.db, args.user_id)
        .await
        .map_err(|err| retry(JOB, &err))?;
    let Some(account) = account.filter(|found| found.deactivated_at.is_none() && !found.erased)
    else {
        return Ok(());
    };
    let user_id = full_id(state, &account).map_err(|err| JobError::Discard(err.to_string()))?;
    let profile = match local_profile(state, &user_id).await {
        Ok(found) => found,
        Err(err) if err.status == StatusCode::NOT_FOUND => return Ok(()),
        Err(err) => return Err(retry(JOB, &err.error)),
    };
    let joined = matrix_room_state::rooms_for_user(&state.db, &user_id, "join")
        .await
        .map_err(|err| retry(JOB, &err))?;
    let (batch, more) = next_batch(joined, args.after.as_deref(), limit);
    let failure = send_batch(state, &user_id, &profile, &batch).await;
    if let Some(last) = batch.last().filter(|_| more) {
        let next = json!({ "user_id": args.user_id, "after": last });
        queue(state, KIND_PROFILE_FANOUT, next)
            .await
            .map_err(|err| retry(JOB, &err))?;
    }
    failure.map_or(Ok(()), |reason| Err(retry(JOB, &reason)))
}

/// Sends the profile to each room of `batch`, and reports the first failure that is not a refusal.
async fn send_batch(
    state: &AppState,
    user_id: &str,
    profile: &LocalProfile,
    batch: &[String],
) -> Option<String> {
    let mut failure = None;
    for room_id in batch {
        match refresh_member(state, room_id, user_id, profile).await {
            Ok(RoomOutcome::Refused(reason)) => {
                warn!(room_id, user_id, %reason, "a room refused the profile update");
            }
            Ok(RoomOutcome::Sent | RoomOutcome::Unchanged) => {}
            Err(err) => {
                warn!(room_id, user_id, %err, "could not send the profile update");
                let _first: &mut String =
                    failure.get_or_insert_with(|| format!("{room_id}: {err}"));
            }
        }
    }
    failure
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ids` as owned room IDs.
    fn rooms(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn batches_are_sorted_cut_and_resumed_after_the_cursor() {
        let all = rooms(&["!c:x", "!a:x", "!d:x", "!b:x"]);

        let (first, more) = next_batch(all.clone(), None, 2);
        let (second, more_after) = next_batch(all.clone(), Some("!b:x"), 2);
        let (rest, none_left) = next_batch(all, Some("!c:x"), 2);

        assert_eq!(first, rooms(&["!a:x", "!b:x"]), "the first two");
        assert!(more, "two more follow");
        assert_eq!(second, rooms(&["!c:x", "!d:x"]), "after the cursor");
        assert!(!more_after, "exactly the limit left is not more");
        assert_eq!(rest, rooms(&["!d:x"]), "the tail");
        assert!(!none_left, "nothing follows the tail");
    }

    #[test]
    fn member_content_carries_the_profile() {
        let with_avatar = LocalProfile {
            displayname: "Alice".to_owned(),
            avatar_url: Some("mxc://a.test/x".to_owned()),
        };
        let without = LocalProfile {
            displayname: "Bob".to_owned(),
            avatar_url: None,
        };

        assert_eq!(
            member_content(&with_avatar),
            json!({"membership": "join", "displayname": "Alice", "avatar_url": "mxc://a.test/x"}),
            "name and avatar"
        );
        assert_eq!(
            member_content(&without),
            json!({"membership": "join", "displayname": "Bob"}),
            "no avatar, no key"
        );
    }
}
