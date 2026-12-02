//! Sending a local user's presence to the servers that share a room with them.
//!
//! [`Presence::on_presence_changed`] queues an `m.presence` EDU
//! `{push: [{user_id, presence, status_msg, last_active_ago, currently_active}]}`
//! for every server that has a user joined to one of the user's rooms, through
//! the federation [`Sender`].
//!
//! A change of state (`online`/`unavailable`/`offline`) or status message is
//! [`Urgency::Immediate`]: it is queued for every destination at once, as
//! Synapse does. Updates that change nothing else, such as keep-alives, are
//! [`Urgency::Coalesced`]: a user's presence goes to a destination at most once
//! per [`COALESCE_WINDOW`], counted from the last EDU sent. A coalesced update
//! inside the window is only noted (`matrix_presence_outbound.pending`);
//! [`Presence::flush_pending`], run by the presence sweep, queues the user's
//! state as it is by then once the window is over. An EDU still waiting in the
//! outbox when a newer state is queued is replaced by it.
//!
//! With presence off, or without federation, nothing is queued.

use std::{collections::BTreeSet, time::Duration};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::{Presence, content, delta};
use crate::{
    error::AppResult,
    matrix::federation::{edu::presence::EDU_TYPE, sender::Sender},
    models::{
        matrix_federation_outbox as outbox,
        matrix_presence::{self, MatrixPresence},
        matrix_presence_outbound as throttle, matrix_room_state,
    },
};

#[cfg(test)]
mod tests;

/// The shortest time between two presence EDUs of one user to one destination.
pub const COALESCE_WINDOW: Duration = Duration::from_secs(30);
/// How long a throttle row with nothing pending is kept after its last send.
const THROTTLE_KEEP: Duration = Duration::from_mins(60);

/// How soon a presence change must reach other servers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Urgency {
    /// The state or status message changed: send to every destination now.
    Immediate,
    /// Nothing but activity changed: send at most once per [`COALESCE_WINDOW`].
    Coalesced,
}

impl Urgency {
    /// How urgent a change is, given whether the state or status message changed.
    #[must_use]
    pub const fn of(visible_change: bool) -> Self {
        if visible_change {
            Self::Immediate
        } else {
            Self::Coalesced
        }
    }
}

/// The `m.presence` EDU announcing `row`, as of `now`.
fn edu(row: &MatrixPresence, now: DateTime<Utc>) -> Value {
    let mut entry = content(row, now);
    if let Some(fields) = entry.as_object_mut() {
        let _previous = fields.insert("user_id".to_owned(), json!(row.user_id));
    }
    json!({ "edu_type": EDU_TYPE, "content": { "push": [entry] } })
}

impl Presence<'_> {
    /// Queues `user`'s presence, as of `now`, for the servers that share a room with them.
    ///
    /// An [`Urgency::Immediate`] change goes to every destination at once. A
    /// [`Urgency::Coalesced`] one gives each destination at most one EDU per
    /// [`COALESCE_WINDOW`]; inside the window it waits for
    /// [`Presence::flush_pending`]. Does nothing when presence is off or this
    /// component has no sender.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn on_presence_changed(
        &self,
        user: &str,
        now: DateTime<Utc>,
        urgency: Urgency,
    ) -> AppResult<()> {
        let Some(sender) = self.sender else {
            return Ok(());
        };
        if !self.enabled() {
            return Ok(());
        }
        let window_start = now - delta(COALESCE_WINDOW);
        let mut announcement: Option<Value> = None;
        for destination in self.destinations_of(&sender, user).await? {
            let may_send = match urgency {
                Urgency::Immediate => {
                    throttle::record_send(self.db, user, &destination, now).await?;
                    true
                }
                Urgency::Coalesced => {
                    throttle::claim(self.db, user, &destination, now, window_start).await?
                }
            };
            if !may_send {
                continue;
            }
            if announcement.is_none() {
                announcement = matrix_presence::get(self.db, user)
                    .await?
                    .map(|row| edu(&row, now));
            }
            let Some(announced) = &announcement else {
                return Ok(());
            };
            self.queue(&sender, &destination, user, announced).await?;
        }
        Ok(())
    }

    /// Queues the presence that waited out its window, as of `now`; says how many EDUs.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn flush_pending(&self, now: DateTime<Utc>) -> AppResult<usize> {
        let Some(sender) = self.sender else {
            return Ok(0);
        };
        if !self.enabled() {
            return Ok(0);
        }
        let due = throttle::take_due(self.db, now, now - delta(COALESCE_WINDOW)).await?;
        let mut queued = 0_usize;
        for entry in &due {
            let Some(row) = matrix_presence::get(self.db, &entry.user_id).await? else {
                continue;
            };
            if sender.can_send_to(&entry.destination) {
                let announced = edu(&row, now);
                self.queue(&sender, &entry.destination, &entry.user_id, &announced)
                    .await?;
                queued = queued.saturating_add(1);
            }
        }
        let _pruned = throttle::prune(self.db, now - delta(THROTTLE_KEEP)).await?;
        Ok(queued)
    }

    /// The servers that have a user joined to a room `user` is joined to, sendable ones only.
    async fn destinations_of(&self, sender: &Sender<'_>, user: &str) -> AppResult<Vec<String>> {
        let mut servers = BTreeSet::new();
        for room in matrix_room_state::rooms_for_user(self.db, user, "join").await? {
            servers.extend(matrix_room_state::joined_servers(self.db, &room).await?);
        }
        Ok(servers
            .into_iter()
            .filter(|server| sender.can_send_to(server))
            .collect())
    }

    /// Queues `announcement` for `destination`, replacing the EDU about `user` still waiting.
    async fn queue(
        &self,
        sender: &Sender<'_>,
        destination: &str,
        user: &str,
        announcement: &Value,
    ) -> AppResult<()> {
        let _replaced = outbox::delete_presence_edus(self.db, destination, user).await?;
        sender.queue_edu(destination, announcement).await
    }
}
