//! The `state` of a `/messages` answer under lazy loading of members.
//!
//! With `lazy_load_members`, the room's member events are not sent whole;
//! the answer carries only the `m.room.member` events of the senders of its
//! `chunk`, read from the room state at the first event of the chunk. The
//! server does not track what a device already has: unless the filter sets
//! `include_redundant_members`, a member event that is itself in the chunk is
//! left out, as it is already in the response.

use std::collections::BTreeSet;

use ruma::events::StateEventType;
use serde_json::Value;

use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser, client::rooms::members::client_event, error::MatrixError,
        filter::EventFilter, room_version::SupportedRoomVersion, state::StateMap,
    },
    models::{
        matrix_event,
        matrix_state_group::{self, StateAt},
    },
    state::AppState,
};

/// What building the lazily loaded members reads from.
pub(super) struct Lazy<'a> {
    /// The application state.
    pub(super) state: &'a AppState,
    /// The caller.
    pub(super) caller: &'a MatrixUser,
    /// The version of the room.
    pub(super) version: SupportedRoomVersion,
    /// The filter of the timeline, which says whether to load lazily.
    pub(super) filter: &'a EventFilter,
}

/// The string at `key` of a client event.
fn text<'a>(event: &'a Value, key: &str) -> Option<&'a str> {
    event.get(key).and_then(Value::as_str)
}

impl Lazy<'_> {
    /// The member events to send with `chunk`; `None` when the filter does not ask for them.
    pub(super) async fn members_for(
        &self,
        chunk: &[Value],
    ) -> Result<Option<Vec<Value>>, MatrixError> {
        if !self.filter.lazy_load_members {
            return Ok(None);
        }
        let ids = self.member_ids(chunk).await?;
        let stored = matrix_event::get_many(&self.state.db, &ids).await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut members = Vec::with_capacity(stored.len());
        for event in &stored {
            members.push(client_event(self.state, self.caller, event, self.version, now_ms).await?);
        }
        Ok(Some(members))
    }

    /// The room state after the event `event_id`; empty when none is recorded.
    async fn state_after(&self, event_id: &str) -> Result<StateMap, MatrixError> {
        let mut conn = self.state.db.acquire().await.map_err(AppError::from)?;
        let found =
            matrix_state_group::state_for_event(&mut conn, event_id, StateAt::After).await?;
        Ok(found.unwrap_or_default())
    }

    /// The IDs of the member events of the senders in `chunk`.
    async fn member_ids(&self, chunk: &[Value]) -> Result<Vec<String>, MatrixError> {
        let Some(first) = chunk.first().and_then(|event| text(event, "event_id")) else {
            return Ok(Vec::new());
        };
        let room_state = self.state_after(first).await?;
        let senders: BTreeSet<&str> = chunk.iter().filter_map(|e| text(e, "sender")).collect();
        let in_chunk: BTreeSet<&str> = chunk.iter().filter_map(|e| text(e, "event_id")).collect();
        Ok(senders
            .into_iter()
            .filter_map(|sender| room_state.get(&(StateEventType::RoomMember, sender.to_owned())))
            .map(ToString::to_string)
            .filter(|id| self.filter.include_redundant_members || !in_chunk.contains(id.as_str()))
            .collect())
    }
}
