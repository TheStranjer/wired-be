//! Matrix client filters: the JSON a client uploads or inlines to shape `/sync` and `/messages`.
//!
//! A filter chooses event types, senders and rooms, caps how many events come
//! back, asks for lazy loading of members and trims events to some fields. It
//! reaches the server as the id of an uploaded filter (`matrix_filters`, see
//! [`matrix_filter`]) or as inline JSON; [`Filter::parse`] takes either.
//!
//! The shapes follow the spec's `Filter`, `RoomFilter`, `RoomEventFilter` and
//! `EventFilter` definitions and Synapse's `api/filtering.py`:
//!
//! - [`EventFilter`] is the filter of one list of events. [`EventFilter::matches`]
//!   applies `types` and `not_types` (where `*` matches any run of characters),
//!   `senders`, `not_senders`, `rooms`, `not_rooms` and `contains_url`;
//!   [`EventFilter::limit`] is the page size, 10 unless given and at most 100.
//! - [`RoomFilter`] holds the room-level `rooms`, `not_rooms` and
//!   `include_leave`, and one [`EventFilter`] each for the timeline, state,
//!   ephemeral and account-data lists of a room.
//! - [`Filter::project_event`] applies `event_fields`, dotted paths whose
//!   dots and backslashes may be escaped with a backslash.
//!
//! A filter is validated when it is read: JSON of the wrong shape is
//! `M_BAD_JSON`. Fields the spec does not know are ignored, as Synapse does.
//! An upload is also checked by [`ids::validate`]: the room and sender lists
//! must hold room and user IDs (`M_INVALID_PARAM`).

mod fields;
mod glob;
pub mod ids;
#[cfg(test)]
mod tests;

use serde::Deserialize;
use serde_json::Value;
use sqlx::{Executor, Postgres};
use uuid::Uuid;

use super::error::MatrixError;
use crate::models::matrix_filter;

/// The page size of an event list whose filter names no `limit`.
pub const DEFAULT_LIMIT: usize = 10;

/// The largest page size a filter can ask for; a bigger `limit` is clamped to it.
pub const MAX_LIMIT: usize = 100;

/// The first character of an inline filter, which tells it apart from an id.
const INLINE_START: char = '{';

/// The shape the events of a response take (`event_format`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventFormat {
    /// The format clients read; the default.
    #[default]
    Client,
    /// The format servers exchange.
    Federation,
}

/// The filter of one list of events.
///
/// It is the spec's `EventFilter` and `RoomEventFilter` in one type, so every
/// list uses the same rules; a list that has no use for a field ignores it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct EventFilter {
    /// The most events to return; see [`EventFilter::limit`].
    pub limit: Option<i64>,
    /// The event types to include, `*` standing for any run of characters; `None` for all.
    pub types: Option<Vec<String>>,
    /// The event types to exclude, with the same wildcard; they win over `types`.
    pub not_types: Vec<String>,
    /// The senders to include; `None` for all.
    pub senders: Option<Vec<String>>,
    /// The senders to exclude; they win over `senders`.
    pub not_senders: Vec<String>,
    /// The rooms to include; `None` for all.
    pub rooms: Option<Vec<String>>,
    /// The rooms to exclude; they win over `rooms`.
    pub not_rooms: Vec<String>,
    /// `Some(true)` keeps only events whose content has a `url`, `Some(false)` only those without.
    pub contains_url: Option<bool>,
    /// Whether the state sent with a timeline is only the members that matter to it.
    pub lazy_load_members: bool,
    /// Whether lazily loaded members are sent again although the client has them.
    pub include_redundant_members: bool,
    /// Whether `/sync` counts unread notifications per thread, besides the room's main timeline.
    ///
    /// Only the room timeline filter's value is read.
    pub unread_thread_notifications: ThreadCounts,
}

/// Whether `/sync` counts unread notifications per thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "bool")]
pub enum ThreadCounts {
    /// One count for the whole room.
    #[default]
    Off,
    /// The main timeline and each thread are counted apart.
    On,
}

impl ThreadCounts {
    /// Whether threads are counted apart.
    #[must_use]
    pub const fn is_on(self) -> bool {
        matches!(self, Self::On)
    }
}

impl From<bool> for ThreadCounts {
    fn from(on: bool) -> Self {
        if on { Self::On } else { Self::Off }
    }
}

/// The filter of the rooms of a response and of each list of events in them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RoomFilter {
    /// The rooms to include; `None` for all.
    pub rooms: Option<Vec<String>>,
    /// The rooms to exclude; they win over `rooms`.
    pub not_rooms: Vec<String>,
    /// Whether rooms the user has left are part of the response.
    pub include_leave: bool,
    /// The filter of each room's ephemeral events.
    pub ephemeral: EventFilter,
    /// The filter of each room's state events.
    pub state: EventFilter,
    /// The filter of each room's timeline.
    pub timeline: EventFilter,
    /// The filter of each room's account data.
    pub account_data: EventFilter,
}

/// A whole client filter: the spec's `Filter`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Filter {
    /// The event fields to keep, as dotted paths; `None` keeps them all.
    pub event_fields: Option<Vec<String>>,
    /// The shape of the returned events.
    pub event_format: EventFormat,
    /// The filter of presence events.
    pub presence: EventFilter,
    /// The filter of the user's global account data.
    pub account_data: EventFilter,
    /// The filter of rooms and the events in them.
    pub room: RoomFilter,
}

impl EventFilter {
    /// Whether `event`, a client-format event, passes the filter.
    ///
    /// The `sender` is the event's `sender`, or the `content.user_id` of an
    /// event (presence) that has none; an event without a `room_id` or `type`
    /// has an empty one. A value on a `not_` list is refused; a list that is
    /// set must hold the value.
    #[must_use]
    pub fn matches(&self, event: &Value) -> bool {
        let kind = str_field(event, "type");
        let room = str_field(event, "room_id");
        passes(kind, self.types.as_deref(), &self.not_types, glob::matches)
            && passes(
                sender_of(event),
                self.senders.as_deref(),
                &self.not_senders,
                literal,
            )
            && passes(room, self.rooms.as_deref(), &self.not_rooms, literal)
            && self
                .contains_url
                .is_none_or(|wanted| has_url(event) == wanted)
    }

    /// The events of `events` that pass the filter, in their order.
    ///
    /// The `limit` is not applied: it keeps the newest events of a page, which
    /// only the caller knows how to find.
    #[must_use]
    pub fn filter_events(&self, events: Vec<Value>) -> Vec<Value> {
        events
            .into_iter()
            .filter(|event| self.matches(event))
            .collect()
    }

    /// The page size: the `limit` if given, else [`DEFAULT_LIMIT`], and at most [`MAX_LIMIT`].
    ///
    /// A negative `limit` is 0.
    #[must_use]
    pub fn limit(&self) -> usize {
        self.limit.map_or(DEFAULT_LIMIT, |wanted| {
            usize::try_from(wanted).map_or(0, |count| count.min(MAX_LIMIT))
        })
    }
}

impl RoomFilter {
    /// Whether the room `room_id` is part of the response at all.
    #[must_use]
    pub fn matches_room(&self, room_id: &str) -> bool {
        passes(room_id, self.rooms.as_deref(), &self.not_rooms, literal)
    }
}

impl Filter {
    /// Reads and validates a filter from its JSON.
    ///
    /// # Errors
    ///
    /// `M_BAD_JSON` when `value` is not an object or a field has the wrong
    /// type (a `limit` that is not an integer, `types` that is not a list of
    /// strings, an `event_format` other than `client` and `federation`).
    pub fn from_value(value: &Value) -> Result<Self, MatrixError> {
        if !value.is_object() {
            return Err(MatrixError::bad_json("A filter must be a JSON object"));
        }
        Self::deserialize(value)
            .map_err(|err| MatrixError::bad_json(&format!("Invalid filter: {err}")))
    }

    /// Resolves the `filter` parameter of a request: an uploaded filter's id or inline JSON.
    ///
    /// A parameter starting with `{` is JSON; anything else is the id of one of
    /// `user_id`'s uploaded filters.
    ///
    /// # Errors
    ///
    /// `M_NOT_JSON` for inline text that is not JSON, `M_BAD_JSON` for a filter
    /// of the wrong shape, `M_INVALID_PARAM` for an id that is not a number,
    /// `M_NOT_FOUND` for an id `user_id` has not uploaded, and a 500
    /// `M_UNKNOWN` on a database failure.
    pub async fn parse<'e, E>(executor: E, user_id: Uuid, param: &str) -> Result<Self, MatrixError>
    where
        E: Executor<'e, Database = Postgres>,
    {
        if param.starts_with(INLINE_START) {
            let value = serde_json::from_str::<Value>(param)
                .map_err(|_err| MatrixError::not_json("Invalid filter JSON"))?;
            return Self::from_value(&value);
        }
        let filter_id = parse_filter_id(param)?;
        let stored = matrix_filter::get(executor, user_id, filter_id)
            .await?
            .ok_or_else(|| MatrixError::not_found("No such filter"))?;
        Self::from_value(&stored)
    }

    /// `event` trimmed to the filter's `event_fields`, or as it is when there are none.
    #[must_use]
    pub fn project_event(&self, event: Value) -> Value {
        match self.event_fields.as_deref() {
            Some(paths) if !paths.is_empty() => fields::project(&event, paths),
            _ => event,
        }
    }
}

/// The numeric filter id `param` spells.
///
/// # Errors
///
/// `M_INVALID_PARAM` when `param` is not an integer.
pub fn parse_filter_id(param: &str) -> Result<i64, MatrixError> {
    param
        .parse::<i64>()
        .map_err(|_err| MatrixError::invalid_param("Invalid filter ID"))
}

/// Whether `value` passes an include list and an exclude list.
///
/// `eq` says whether a list entry matches the value. An entry on `deny`
/// refuses the value; a set `allow` must have an entry that matches it.
fn passes(
    value: &str,
    allow: Option<&[String]>,
    deny: &[String],
    eq: fn(&str, &str) -> bool,
) -> bool {
    !deny.iter().any(|entry| eq(entry, value))
        && allow.is_none_or(|entries| entries.iter().any(|entry| eq(entry, value)))
}

/// Whether the list entry `entry` is exactly `value`.
fn literal(entry: &str, value: &str) -> bool {
    entry == value
}

/// The string at `key` of `event`, or an empty one.
fn str_field<'a>(event: &'a Value, key: &str) -> &'a str {
    event.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The sender of `event`: its `sender`, else the `content.user_id` presence events carry.
fn sender_of(event: &Value) -> &str {
    event
        .get("sender")
        .and_then(Value::as_str)
        .or_else(|| event.pointer("/content/user_id").and_then(Value::as_str))
        .unwrap_or_default()
}

/// Whether the content of `event` has a string `url`.
fn has_url(event: &Value) -> bool {
    event.pointer("/content/url").is_some_and(Value::is_string)
}
