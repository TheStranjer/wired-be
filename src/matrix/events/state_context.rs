//! The room state around a batch of events, for the `unsigned` fields it fills.
//!
//! [`StateContext::load`] answers, for a batch of stored events and in a
//! constant number of queries, two questions about each event from the state
//! groups of `matrix_event_state`:
//!
//! - which state event a state event replaced (its entry for the same type and
//!   state key in the state *before* it): `unsigned.prev_content`,
//!   `unsigned.prev_sender` and `unsigned.replaces_state`;
//! - the requesting user's membership at the event (MSC4115, spec v1.11):
//!   `unsigned.membership`, read from the state *after* the event for the
//!   user's own member event and from the state *before* it otherwise. A user
//!   with no member event in that state (they had not joined yet) is `leave`.
//!
//! An event with no recorded state, such as an outlier, gets neither.

use std::collections::{BTreeSet, HashMap};

use sqlx::PgConnection;

use crate::{
    error::AppResult,
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_state_group::{self, EntryLookup, StateAt},
    },
};

/// The event type of a membership event.
const MEMBER_TYPE: &str = "m.room.member";
/// The membership of a user with no member event in the room state.
const NO_MEMBERSHIP: &str = "leave";

/// What the state groups say about a batch of events.
#[derive(Debug, Default)]
pub struct StateContext {
    /// The replaced state event of each state event that replaced one, by event ID.
    previous: HashMap<String, MatrixEvent>,
    /// The requesting user's membership at each event whose state is recorded, by event ID.
    memberships: HashMap<String, String>,
}

impl StateContext {
    /// The state event `event_id` replaced, if it is a state event that replaced one.
    #[must_use]
    pub fn previous(&self, event_id: &str) -> Option<&MatrixEvent> {
        self.previous.get(event_id)
    }

    /// The requesting user's membership at `event_id`, if it can be told.
    #[must_use]
    pub fn membership(&self, event_id: &str) -> Option<&str> {
        self.memberships.get(event_id).map(String::as_str)
    }

    /// Reads the replaced events and, given `user_id`, the memberships of `events`.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as
    /// [`AppError::Database`](crate::error::AppError).
    pub async fn load(
        conn: &mut PgConnection,
        user_id: Option<&str>,
        events: &[MatrixEvent],
    ) -> AppResult<Self> {
        let previous = previous_events(&mut *conn, events).await?;
        let memberships = match user_id {
            Some(user) => memberships_of(&mut *conn, user, events).await?,
            None => HashMap::new(),
        };
        Ok(Self {
            previous,
            memberships,
        })
    }
}

/// The state event each state event of `events` replaced, by the ID of the replacing event.
async fn previous_events(
    conn: &mut PgConnection,
    events: &[MatrixEvent],
) -> AppResult<HashMap<String, MatrixEvent>> {
    let lookups: Vec<EntryLookup<'_>> = events
        .iter()
        .filter_map(|event| {
            event.state_key.as_deref().map(|state_key| EntryLookup {
                event_id: &event.event_id,
                kind: &event.kind,
                state_key,
            })
        })
        .collect();
    let replaced = matrix_state_group::entries_at(&mut *conn, &lookups, StateAt::Before).await?;
    let ids: Vec<String> = replaced
        .values()
        .flatten()
        .cloned()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let stored: HashMap<String, MatrixEvent> = matrix_event::get_many(&mut *conn, &ids)
        .await?
        .into_iter()
        .map(|event| (event.event_id.clone(), event))
        .collect();
    Ok(replaced
        .into_iter()
        .filter_map(|(event_id, replaced_id)| {
            let found = stored.get(replaced_id.as_deref()?)?.clone();
            Some((event_id, found))
        })
        .collect())
}

/// Whether `event` is the member event of `user_id`, whose membership it sets.
fn is_own_member_event(event: &MatrixEvent, user_id: &str) -> bool {
    event.kind == MEMBER_TYPE && event.state_key.as_deref() == Some(user_id)
}

/// The lookup of `user_id`'s member event in the state around `event`.
fn member_lookup<'a>(event: &'a MatrixEvent, user_id: &'a str) -> EntryLookup<'a> {
    EntryLookup {
        event_id: &event.event_id,
        kind: MEMBER_TYPE,
        state_key: user_id,
    }
}

/// `user_id`'s membership at each event of `events` whose state is recorded.
async fn memberships_of(
    conn: &mut PgConnection,
    user_id: &str,
    events: &[MatrixEvent],
) -> AppResult<HashMap<String, String>> {
    let own: Vec<EntryLookup<'_>> = events
        .iter()
        .filter(|event| is_own_member_event(event, user_id))
        .map(|event| member_lookup(event, user_id))
        .collect();
    let others: Vec<EntryLookup<'_>> = events
        .iter()
        .filter(|event| !is_own_member_event(event, user_id))
        .map(|event| member_lookup(event, user_id))
        .collect();
    let mut member_event_of =
        matrix_state_group::entries_at(&mut *conn, &own, StateAt::After).await?;
    member_event_of
        .extend(matrix_state_group::entries_at(&mut *conn, &others, StateAt::Before).await?);
    let ids: Vec<String> = member_event_of
        .values()
        .flatten()
        .cloned()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let stored: HashMap<String, MatrixEvent> = if ids.is_empty() {
        HashMap::new()
    } else {
        matrix_event::get_many(&mut *conn, &ids)
            .await?
            .into_iter()
            .map(|event| (event.event_id.clone(), event))
            .collect()
    };
    Ok(member_event_of
        .into_iter()
        .filter_map(|(event_id, member_id)| {
            let membership = match member_id {
                None => NO_MEMBERSHIP.to_owned(),
                Some(id) => stored
                    .get(&id)?
                    .json
                    .pointer("/content/membership")?
                    .as_str()?
                    .to_owned(),
            };
            Some((event_id, membership))
        })
        .collect())
}
