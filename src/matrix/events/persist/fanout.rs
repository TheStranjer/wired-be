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
//! destination. The room's server ACL does not matter here: it restricts what
//! this server accepts from a denied server, not what it sends to one that is
//! still joined, so such a server gets the room's events (the ACL event
//! included), as in Synapse.
//!
//! Only a live event is sent: an outlier, a backfilled, rejected or
//! soft-failed event is not. Neither is an event another server sent us,
//! with one exception: a membership event that came through `send_join` or
//! `send_leave` is sent on behalf of its origin
//! ([`Dispatch::OnBehalfOfSender`]), to every server above except the
//! sender's own, as Synapse's `send_on_behalf_of` does. And our own join made
//! through a remote server ([`Dispatch::Withheld`]) is not sent: the resident
//! server sends it. Nothing is queued while federation is off. A failure
//! costs a log line; the event is stored either way.

use std::collections::BTreeSet;

use tracing::{info, warn};

use super::{Dispatch, Job, MEMBER, is_local};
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

/// The servers an event is never sent to.
#[derive(Clone, Copy, Debug)]
struct Excluded<'a> {
    /// This server.
    own: &'a str,
    /// The server the event is sent on behalf of, which already has it.
    on_behalf_of: Option<&'a str>,
}

/// The servers to send an event to.
///
/// `joined` are the servers with joined members after the event and `target`
/// is the state key of a membership event. `servers.on_behalf_of` is the
/// server that sent the event to us through `send_join` or `send_leave`, if
/// it did. The result is sorted, without duplicates and without
/// `servers.own` or `servers.on_behalf_of`, a server's name being compared
/// without regard to case.
fn destinations(joined: &[String], target: Option<&str>, servers: Excluded<'_>) -> Vec<String> {
    let mut all: BTreeSet<&str> = joined.iter().map(String::as_str).collect();
    if let Some(server) = target.and_then(server_of) {
        let _new: bool = all.insert(server);
    }
    all.into_iter()
        .filter(|server| !server.eq_ignore_ascii_case(servers.own))
        .filter(|server| {
            servers
                .on_behalf_of
                .is_none_or(|origin| !server.eq_ignore_ascii_case(origin))
        })
        .map(str::to_owned)
        .collect()
}

/// Whether the event must be sent out at all.
fn should_send(job: &Job<'_>) -> bool {
    job.live()
        && job.state.config.matrix.federation.get()
        && match job.opts.dispatch {
            Dispatch::Local => is_local(
                job.fields.sender,
                job.matrix.signing_key.server_name.as_str(),
            ),
            Dispatch::OnBehalfOfSender => true,
            Dispatch::Withheld => false,
        }
}

/// The destinations of the job's event, read after its commit.
async fn destinations_of(job: &Job<'_>) -> AppResult<Vec<String>> {
    let mut joined = matrix_room_state::joined_servers(&job.state.db, &job.pdu.room_id).await?;
    joined.extend(matrix_partial_state::servers(&job.state.db, &job.pdu.room_id).await?);
    let target = (job.fields.kind == MEMBER)
        .then_some(job.fields.state_key)
        .flatten();
    let excluded = Excluded {
        own: job.matrix.signing_key.server_name.as_str(),
        on_behalf_of: match job.opts.dispatch {
            Dispatch::OnBehalfOfSender => server_of(job.fields.sender),
            Dispatch::Local | Dispatch::Withheld => None,
        },
    };
    Ok(destinations(&joined, target, excluded))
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
    // Other servers act on this event at once, a restricted join most of all.
    job.state.job_wake.notify_one();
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

    /// Only our own server excluded.
    const fn own(server: &str) -> Excluded<'_> {
        Excluded {
            own: server,
            on_behalf_of: None,
        }
    }

    /// Owned server names from literals.
    fn names(servers: &[&str]) -> Vec<String> {
        servers.iter().map(|server| (*server).to_owned()).collect()
    }

    #[test]
    fn the_joined_servers_minus_our_own_are_the_destinations() {
        let joined = names(&["a.test", "me.test", "b.test"]);
        assert_eq!(
            destinations(&joined, None, own("me.test")),
            names(&["a.test", "b.test"])
        );
    }

    #[test]
    fn the_target_of_a_membership_event_is_added_once() {
        let joined = names(&["a.test"]);
        assert_eq!(
            destinations(&joined, Some("@kicked:b.test"), own("me.test")),
            names(&["a.test", "b.test"]),
            "a target's server is added"
        );
        assert_eq!(
            destinations(&joined, Some("@bob:a.test"), own("me.test")),
            names(&["a.test"]),
            "a target's server already there is not repeated"
        );
    }

    #[test]
    fn our_own_server_is_never_a_destination() {
        let joined = names(&["ME.test"]);
        assert_eq!(
            destinations(&joined, Some("@bob:me.test"), own("me.test")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_target_without_a_server_adds_nothing() {
        assert_eq!(
            destinations(&[], Some("bob"), own("me.test")),
            Vec::<String>::new()
        );
        assert_eq!(
            destinations(&[], Some("@bob:"), own("me.test")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn the_server_sent_on_behalf_of_is_not_a_destination() {
        let joined = names(&["a.test", "b.test"]);
        let excluded = Excluded {
            own: "me.test",
            on_behalf_of: Some("a.test"),
        };
        assert_eq!(
            destinations(&joined, None, excluded),
            names(&["b.test"]),
            "the origin of a join is left out"
        );
        assert_eq!(
            destinations(&joined, Some("@ann:A.test"), excluded),
            names(&["b.test"]),
            "so is the origin of a leave, which its target adds, whatever its case"
        );
    }

    #[test]
    fn without_an_origin_the_joined_servers_are_all_destinations() {
        let joined = names(&["a.test", "b.test"]);
        assert_eq!(
            destinations(&joined, Some("@ann:a.test"), own("me.test")),
            names(&["a.test", "b.test"])
        );
    }
}
