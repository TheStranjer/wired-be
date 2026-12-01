//! Stored PDUs in the shapes the client-server API returns.
//!
//! Federation and storage carry the whole PDU (`auth_events`, `prev_events`,
//! `hashes`, `signatures`, `depth`, `origin`); clients get the "`ClientEvent`"
//! instead: the event's own fields plus an `unsigned` object this server
//! computes per request. [`to_client_event`] is that form, [`to_sync_event`]
//! is the same without `room_id` (what `/sync` nests under a room), and
//! [`to_stripped_state`] is the four-field form invites carry.
//!
//! A redacted event (the caller supplies the redaction event) shows the
//! content the room version's redaction algorithm keeps, and the redaction in
//! `unsigned.redacted_because`, and no bundled aggregations. Time is injected through
//! [`SerializeContext::now_ms`], never read from the clock here.

use ruma::CanonicalJsonObject;
use serde_json::{Map, Value, json};

use crate::matrix::{room_version::SupportedRoomVersion, signing};

/// A stored event other than the one being serialized: its ID and its PDU.
#[derive(Clone, Copy, Debug)]
pub struct EventRef<'a> {
    /// The event's ID (a PDU does not carry it in rooms of version 3 and later).
    pub event_id: &'a str,
    /// The whole PDU, as stored in `matrix_events.json`.
    pub pdu: &'a CanonicalJsonObject,
}

/// The transaction a locally sent event was created by.
#[derive(Clone, Copy, Debug)]
pub struct StoredTransaction<'a> {
    /// The device that sent the event.
    pub device_id: &'a str,
    /// The client's transaction ID for the send.
    pub txn_id: &'a str,
}

/// Everything besides the PDU that shapes one serialized event.
#[derive(Clone, Copy, Debug)]
pub struct SerializeContext<'a> {
    /// The ID of the event being serialized.
    pub event_id: &'a str,
    /// The room the event belongs to.
    ///
    /// Always used for `room_id`: a v12 `m.room.create` PDU has none.
    pub room_id: &'a str,
    /// The room's version, which fixes the redaction algorithm.
    pub room_version: SupportedRoomVersion,
    /// The current time, in milliseconds since the epoch, for `unsigned.age`.
    pub now_ms: i64,
    /// The device making the request, if the request is authenticated.
    pub requesting_device: Option<&'a str>,
    /// The transaction the event was sent in, as stored; `None` for events
    /// not sent through this server's client API.
    pub transaction: Option<StoredTransaction<'a>>,
    /// For a state event, the state event it replaces.
    ///
    /// Its content becomes `unsigned.prev_content` (redacted when the event
    /// is), its sender `unsigned.prev_sender` and its ID `unsigned.replaces_state`.
    pub previous_state: Option<EventRef<'a>>,
    /// The requesting user's membership in the room at the event, for `unsigned.membership`.
    pub membership: Option<&'a str>,
    /// The redaction applied to the event; the caller supplies it whenever the
    /// event's `redacted_by` is set.
    pub redaction: Option<EventRef<'a>>,
    /// The event's bundled aggregations, the `m.relations` object.
    ///
    /// Becomes `unsigned["m.relations"]`; never shown for a redacted event.
    pub bundled_aggregations: Option<&'a Value>,
}

/// The PDU's value at `key`, as `serde_json`.
fn field(pdu: &CanonicalJsonObject, key: &str) -> Option<Value> {
    pdu.get(key)
        .and_then(|value| serde_json::to_value(value).ok())
}

/// The `content` of `pdu`: the version's redacted content when `redacted`.
fn content_of(pdu: &CanonicalJsonObject, version: SupportedRoomVersion, redacted: bool) -> Value {
    let empty = || json!({});
    if !redacted {
        return field(pdu, "content").unwrap_or_else(empty);
    }
    signing::redact(pdu, &version.room_version_id())
        .ok()
        .and_then(|kept| field(&kept, "content"))
        .unwrap_or_else(empty)
}

/// Milliseconds since the event was sent, never negative.
fn age_of(pdu: &CanonicalJsonObject, now_ms: i64) -> i64 {
    let sent = field(pdu, "origin_server_ts")
        .and_then(|ts| Value::as_i64(&ts))
        .unwrap_or(now_ms);
    now_ms.saturating_sub(sent).max(0)
}

/// The `unsigned` object of an event.
fn unsigned_of(pdu: &CanonicalJsonObject, ctx: SerializeContext<'_>, is_state: bool) -> Value {
    let mut unsigned = Map::new();
    put(&mut unsigned, "age", json!(age_of(pdu, ctx.now_ms)));
    let by_requester = ctx
        .transaction
        .filter(|txn| ctx.requesting_device == Some(txn.device_id));
    if let Some(txn) = by_requester {
        put(&mut unsigned, "transaction_id", json!(txn.txn_id));
    }
    if let Some(membership) = ctx.membership {
        put(&mut unsigned, "membership", json!(membership));
    }
    if let Some(previous) = ctx.previous_state.filter(|_| is_state) {
        put_previous(&mut unsigned, previous, ctx);
    }
    if let Some(redaction) = ctx.redaction {
        let nested = SerializeContext {
            event_id: redaction.event_id,
            transaction: None,
            previous_state: None,
            membership: None,
            redaction: None,
            bundled_aggregations: None,
            ..ctx
        };
        put(
            &mut unsigned,
            "redacted_because",
            to_client_event(redaction.pdu, nested),
        );
    } else if let Some(bundle) = ctx.bundled_aggregations {
        put(&mut unsigned, "m.relations", bundle.clone());
    }
    Value::Object(unsigned)
}

/// Sets `prev_content`, `prev_sender` and `replaces_state` from the replaced event.
///
/// The replaced content is redacted when the event itself is, so a redaction
/// never reveals what the event replaced.
fn put_previous(
    unsigned: &mut Map<String, Value>,
    previous: EventRef<'_>,
    ctx: SerializeContext<'_>,
) {
    let content = content_of(previous.pdu, ctx.room_version, ctx.redaction.is_some());
    put(unsigned, "prev_content", content);
    if let Some(sender) = field(previous.pdu, "sender") {
        put(unsigned, "prev_sender", sender);
    }
    put(unsigned, "replaces_state", json!(previous.event_id));
}

/// Sets `key` of `map` to `value`.
fn put(map: &mut Map<String, Value>, key: &str, value: Value) {
    drop(map.insert(key.to_owned(), value));
}

/// The event without `room_id`: the sync form, which the client form extends.
fn sync_map(pdu: &CanonicalJsonObject, ctx: SerializeContext<'_>) -> Map<String, Value> {
    let state_key = field(pdu, "state_key").filter(Value::is_string);
    let mut event = Map::new();
    put(&mut event, "event_id", json!(ctx.event_id));
    put(
        &mut event,
        "type",
        field(pdu, "type").unwrap_or(Value::Null),
    );
    let content = content_of(pdu, ctx.room_version, ctx.redaction.is_some());
    put(&mut event, "content", content);
    put(
        &mut event,
        "sender",
        field(pdu, "sender").unwrap_or(Value::Null),
    );
    let sent_at = field(pdu, "origin_server_ts").unwrap_or(Value::Null);
    put(&mut event, "origin_server_ts", sent_at);
    let is_state = state_key.is_some();
    if let Some(key) = state_key {
        put(&mut event, "state_key", key);
    }
    put(&mut event, "unsigned", unsigned_of(pdu, ctx, is_state));
    event
}

/// The client-server API's `ClientEvent` for a stored PDU.
///
/// Carries `event_id`, `type`, `content`, `sender`, `origin_server_ts`,
/// `room_id`, `state_key` (state events only) and `unsigned`; the federation
/// fields are dropped. See [`SerializeContext`] for what `unsigned` holds.
#[must_use]
pub fn to_client_event(pdu: &CanonicalJsonObject, ctx: SerializeContext<'_>) -> Value {
    let mut event = sync_map(pdu, ctx);
    put(&mut event, "room_id", json!(ctx.room_id));
    Value::Object(event)
}

/// The event as `/sync` returns it: [`to_client_event`] without `room_id`.
#[must_use]
pub fn to_sync_event(pdu: &CanonicalJsonObject, ctx: SerializeContext<'_>) -> Value {
    Value::Object(sync_map(pdu, ctx))
}

/// The stripped state of an invite: `type`, `state_key`, `sender` and `content`.
///
/// A missing state key becomes the empty string, the key of a room-wide state event.
#[must_use]
pub fn to_stripped_state(pdu: &CanonicalJsonObject) -> Value {
    json!({
        "type": field(pdu, "type").unwrap_or(Value::Null),
        "state_key": field(pdu, "state_key").filter(Value::is_string).unwrap_or_else(|| json!("")),
        "sender": field(pdu, "sender").unwrap_or(Value::Null),
        "content": field(pdu, "content").unwrap_or_else(|| json!({})),
    })
}

#[cfg(test)]
mod tests;
