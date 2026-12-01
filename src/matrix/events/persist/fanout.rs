//! The last step of the persist pipeline: send a local event to the room's other servers.
//!
//! After a locally sent event is committed, [`fan_out`] queues it for every
//! other server in the room through
//! [`Sender::queue_pdu`](crate::matrix::federation::sender::Sender::queue_pdu):
//! the servers with joined members after the event, plus the servers a
//! partial-state join named as being in the room (they are forgotten when the
//! resync completes the state), plus, for a membership
//! event, the server of its target, so that the servers of invitees and of
//! users who were kicked or banned learn about it. This server is never a
//! destination. A server the room's server ACL denies is skipped too.
//!
//! Only a live event is sent: an outlier, a backfilled, rejected or
//! soft-failed event is not. Neither is an event another server sent us, and
//! nothing is queued while federation is off. A failure costs a log line; the
//! event is stored either way.

use std::collections::BTreeSet;

use tracing::{info, warn};

use super::{Job, MEMBER, is_local};
use crate::{
    error::AppResult,
    matrix::federation::sender::Sender,
    models::{matrix_partial_state, matrix_room_state},
};

/// The server part of a user ID, or `None` when it has none.
fn server_of(user_id: &str) -> Option<&str> {
    user_id
        .split_once(':')
        .map(|(_, server)| server)
        .filter(|server| !server.is_empty())
}

/// The servers to send an event to.
///
/// `joined` are the servers with joined members after the event and `target`
/// is the state key of a membership event. The result is sorted, without
/// duplicates and without `own`, a server's name being compared without
/// regard to case.
fn destinations(joined: &[String], target: Option<&str>, own: &str) -> Vec<String> {
    let mut all: BTreeSet<&str> = joined.iter().map(String::as_str).collect();
    if let Some(server) = target.and_then(server_of) {
        let _new: bool = all.insert(server);
    }
    all.into_iter()
        .filter(|server| !server.eq_ignore_ascii_case(own))
        .map(str::to_owned)
        .collect()
}

/// Whether the event must be sent out at all.
fn should_send(job: &Job<'_>) -> bool {
    job.live()
        && job.state.config.matrix.federation.get()
        && is_local(
            job.fields.sender,
            job.matrix.signing_key.server_name.as_str(),
        )
}

/// The destinations of the job's event, read after its commit.
async fn destinations_of(job: &Job<'_>) -> AppResult<Vec<String>> {
    let mut joined = matrix_room_state::joined_servers(&job.state.db, &job.pdu.room_id).await?;
    joined.extend(matrix_partial_state::servers(&job.state.db, &job.pdu.room_id).await?);
    let target = (job.fields.kind == MEMBER)
        .then_some(job.fields.state_key)
        .flatten();
    let wanted = destinations(&joined, target, job.matrix.signing_key.server_name.as_str());
    Ok(job
        .matrix
        .acls
        .filter_allowed(&job.state.db, &job.pdu.room_id, wanted)
        .await)
}

/// Queues the committed event for the room's other servers.
async fn queue(job: &Job<'_>) -> AppResult<()> {
    let destinations = destinations_of(job).await?;
    if destinations.is_empty() {
        return Ok(());
    }
    Sender::of(job.state)?
        .queue_pdu(&destinations, &job.pdu.event_id)
        .await?;
    info!(
        room_id = %job.pdu.room_id,
        event_id = %job.pdu.event_id,
        destinations = ?destinations,
        "queued a local matrix event for the room's servers"
    );
    Ok(())
}

/// Sends a committed local event to the room's other servers.
///
/// See the module docs for which events are sent and to whom. A failure is
/// logged and never undoes the event.
pub(super) async fn fan_out(job: &Job<'_>) {
    if !should_send(job) {
        return;
    }
    if let Err(error) = queue(job).await {
        warn!(
            %error,
            room_id = %job.pdu.room_id,
            event_id = %job.pdu.event_id,
            "could not queue a local matrix event for the room's servers"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Owned server names from literals.
    fn names(servers: &[&str]) -> Vec<String> {
        servers.iter().map(|server| (*server).to_owned()).collect()
    }

    #[test]
    fn the_joined_servers_minus_our_own_are_the_destinations() {
        let joined = names(&["a.test", "me.test", "b.test"]);
        assert_eq!(
            destinations(&joined, None, "me.test"),
            names(&["a.test", "b.test"])
        );
    }

    #[test]
    fn the_target_of_a_membership_event_is_added_once() {
        let joined = names(&["a.test"]);
        assert_eq!(
            destinations(&joined, Some("@kicked:b.test"), "me.test"),
            names(&["a.test", "b.test"]),
            "a target's server is added"
        );
        assert_eq!(
            destinations(&joined, Some("@bob:a.test"), "me.test"),
            names(&["a.test"]),
            "a target's server already there is not repeated"
        );
    }

    #[test]
    fn our_own_server_is_never_a_destination() {
        let joined = names(&["ME.test"]);
        assert_eq!(
            destinations(&joined, Some("@bob:me.test"), "me.test"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_target_without_a_server_adds_nothing() {
        assert_eq!(
            destinations(&[], Some("bob"), "me.test"),
            Vec::<String>::new()
        );
        assert_eq!(
            destinations(&[], Some("@bob:"), "me.test"),
            Vec::<String>::new()
        );
    }
}
